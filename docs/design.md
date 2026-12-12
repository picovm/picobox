# Design

This document says what Picobox is, how it differs from other sandboxes,
and the ideas that make it work. Each part of the system has a document
of its own, listed under "The parts" below. The README shows how to use
Picobox, and "What it is for", below, says what it is for.

## The problem

Agents run their commands in sandboxes. Personal-assistant agents, the
main motivation, run in VMs with a shell, files, and a browser. Agent
benchmarks and RL, the second, run in containers: a SWE-bench task is a
Docker image, a repository, and a test command. That work needs three
things that containers don't give:

- **The same result every time.** Test outcomes depend on scheduling,
  clocks, and random seeds, so an episode's reward is noisy, and a failure
  seen once may never come back.
- **A record of what happened** that can be rerun and checked, offline,
  long after the network that answered is gone.
- **Branching.** An assistant taking back a step, best-of-N, tree search, and RL
  rollouts want to copy an environment between two steps and try
  different actions from the same state, cheaply and many times.

And it has to run the images and harnesses as they are: SWE-bench's
images, mini-swe-agent's `docker run -d` and `docker exec`.

## What Picobox is

`pbox run` runs an OCI image in a picoVM: a micro-VM with no devices,
whose kernel and VMM are made for each other. The kernel is a small
Linux-compatible one, written for Picobox. The VMM's whole interface to
the guest is seven hypercalls, each a write to one I/O port that carries
bytes on numbered channels. Each call is synchronous, and a halt ends
the run.

Inside, a run is deterministic: one vCPU, threads that switch only at
system calls, virtual time, and randomness from a fixed state.
Everything the run takes in from outside (stdin, the network, the host's
time) comes in the responses to those calls. So a journal of the
responses, its events, replays the run exactly.

What `pbox run` starts is an environment: the VM and the host process
that runs it. A live environment (`-d`) serves commands until it is
stopped; one started without `-d` ends with its program. The journal
belongs to the environment. A live environment can be branched: the
whole VM is copied, copy-on-write, in milliseconds.

Three interfaces cross the boundaries, each named for what it is:

- **the hypercalls**: the guest kernel to the VMM, the machine's
  boundary (`picobox-abi`'s `Hypercall`, [vmm.md](vmm.md)): DIAL to POLL on
  numbered channels, those from boot (CONTROL, STDOUT, STDERR, CONSOLE) as
  plain as the dialed ones, as Linux's system calls are a program's;
- **the VM API**: a client to an environment's server, on its API
  socket, for branch, snapshot, checkpoint, stop, and exec
  (`picobox_host::env`, [environments.md](environments.md));
- **the exec protocol**: the server to Picobox's init, on CONTROL, for what
  runs (`picobox-init`, [environments.md](environments.md)).

The VM API and the exec protocol share one message format (a type
byte, a u32 length, the payload), and an exec's messages go through the
server to init as they are. The kernel's console, on CONSOLE, is output alone.

## The one cut: self-contained in-memory state

Most of what Picobox does follows from one decision: **all of an
environment's state is guest RAM and one vCPU's registers, and
everything else crosses seven hypercalls.** Processes, files, sockets'
guest side, the clock: all live in guest memory, in our kernel's data
structures. So:

- **Determinism** needs only that the kernel be deterministic and that
  what comes in through the hypercalls be recorded: there is nothing else.
  `tests/features/images.rs`'s `two_runs_are_the_same` checks it on a Python
  program printing what differs between two runs under Linux (clocks,
  randomness, hash seeds, addresses, temporary names, directory order,
  threads' interleaving, children's exit order); every test's run is
  also replayed from its journal and compared.
- **A journal** is what came in (the calls' responses: stdin, the network,
  the host's time) and the exit: a run's complete record, small, written
  at no cost per syscall.
- **A branch** is a copy of guest RAM (the host's copy-on-write `fork(2)`)
  and of the registers: processes, open files, and the clock come along
  without being named.
- **The security boundary** is those hypercalls: the VMM responds to the seven
  and the halt that ends a run, and no other exit, reads each request only as abi's `decode`
  makes it a `Hypercall` (refusing any the kernel never makes), bounds
  every number the guest gives before it addresses host memory, and
  makes only internet sockets (every address a request names is an
  internet one, which the host's sockets route as they are; a listen
  names only its port, which the host binds at the environment's
  address): a guest can reach nothing else (what it reaches through
  them: "Limits").

And because the kernel is Picobox's own, virtual time makes runs faster, not
only repeatable: a `sleep` or a test's timeout returns at once when
nothing else is runnable, where a container waits it out.

## How it differs

| | Containers (runc, crun) | gVisor | Firecracker, Kata | rr, Hermit, DetTrace | Picobox |
|---|---|---|---|---|---|
| Kernel the program sees | the host's Linux | the Sentry (Go), in user space | a full Linux guest | the host's Linux, intercepted | Picobox's own, in a VM |
| Boundary | the host kernel's syscalls | Sentry + seccomp | a VMM with virtio devices | none (a debugger, a test tool) | seven hypercalls (I/O port writes), synchronous requests, and a halt to end |
| Deterministic | no | no | no | yes (by intercepting, at a cost) | yes, by construction |
| Record and replay | no | no | no | rr: yes, for debugging | yes: inputs only, offline |
| Branch a live environment | no (CRIU checkpoints) | checkpoint/restore | restore from a snapshot | no | yes, in milliseconds |
| Start (`busybox true`) | a runtime's setup | a sandbox's, and its Go runtime's | a Linux boot | — | milliseconds: no boot to speak of |
| Overhead on real work | none (pip) | some (pip) | little | DetTrace: several times, on builds (ptrace) | none (pip) |

(From each system's papers and documentation, and pbox's own runs.)

The closest systems each give up something we keep:

- **gVisor** (and the sandboxes built on it: Modal, Prime Intellect) also
  reimplements Linux for isolation, but on real threads and real time: it
  is not deterministic and can't replay or branch per step. We run a
  smaller kernel, on one vCPU, for a narrower class of programs.
- **Firecracker and Kata** boot a real Linux, so they run anything, but
  that Linux is as nondeterministic as the host's, and a snapshot is a
  restore, not a cheap branch.
- **rr, Hermit, DetTrace** make Linux programs deterministic or
  replayable by intercepting syscalls from outside (ptrace), slowly, and
  are no sandbox. **Antithesis** makes a whole Linux VM deterministic in a
  modified hypervisor: the same aim, with Linux inside and a much larger
  hypervisor.

The bet: agent workloads use a measurable slice of Linux (shells, Python,
pip, git, compilers, test runners), so a kernel that implements that slice,
and nothing else, can be small enough to make determinism, replay, and
branching simple, while running unmodified images.

## The ideas

### Clean-slate kernel–VMM co-design: a kernel we own, behind a deviceless boundary

The guest kernel implements Linux's syscalls as programs need them, and
returns `ENOSYS` (logged once) for the rest; which it implements is
decided by real images (`tests/commands/commands.json`, `tests/apps/apps.json`, SWE-bench). It is not the
security boundary: it trusts the program (its pointers are used
unchecked, a bad one's fault absorbed for EFAULT: [kernel.md](kernel.md)), and runs
in the same VM. The boundary is the VMM: the guest can send bytes
(output, its console, a dialed channel's), dial and hang up connections, receive
what came in (stdin, the network), and exit, and
nothing else (the host takes free memory back by the kernel's counts,
with the guest stopped);
any other VM exit ends the VM. There are no devices, no
host mounts, no shared directories: the image is the only host data the
guest reads. A program that took over our kernel could break its own
determinism, not the host. Programs still run in user mode (ring 3), for
Linux's behavior rather than for safety: a touch of a guard page
(`PROT_NONE`, its entry not present) or a wild write into the
kernel faults, and the program gets `SIGSEGV` as on Linux, where in ring
0 it would corrupt the kernel; and a fault switches to the kernel's
stack, sparing the 128 bytes below the program's stack pointer that
x86-64 code may use. In ring 0 a guard page would still fault, its
entry being not present, and a stack per exception (IST) could spare
the red zone, for some 15 lines and a few cycles a syscall; but a wild
write into the kernel would need protection keys, which this hardware
lacks.

Owning the kernel is what makes the rest simple: the scheduler,
the clock, the random source, the file system, and the address-space
layout are ours, so each can be made deterministic by choice, not by
interception.

### Determinism by construction

- **One vCPU, switching only at syscalls.** A thread runs until it
  blocks or exits; the next runnable one goes, round robin. Data races
  resolve the same way every run, and so does the order threads print.
- **No hidden sources.** `rdtsc` traps and reads virtual time; CPUID
  describes a fixed x86-64-v3 CPU, not the host's, so programs that pick
  code by it (glibc, numpy) pick the same on any host; it has no
  `RDRAND` or `RDSEED` (which trap on Intel); `getrandom`,
  `/dev/urandom`, and `AT_RANDOM` give the same bytes every run; there is
  no address randomization; inode numbers, directory order, and page
  frames are allocated in a fixed order. So a secret made inside a guest
  (a key, a token, a password) is predictable to whoever knows the
  image and the run's inputs; secrets a guest needs come in from the host.
  A page fault that replaces a present entry flushes it from the TLB,
  though the fault dropped it already: the CPU may cache the old
  translation again meanwhile, and the retried access would fault once
  more on some runs and not others.
- **Inputs are explicit.** Everything nondeterministic enters through
  the VMM, in the calls' responses: stdin, the network's bytes and
  readiness, and the host's time. Only one call waits (POLL), for time
  to pass or for a host channel; one that waited out its timeout with
  nothing ready brought nothing, so its response carries no host time
  and its event holds only its channel count ([journals.md](journals.md)): the journal holds what the
  outside decided. A read of stdin with nothing read ahead
  asks the host for the next input (a RECV on CONTROL); with none yet
  (-EAGAIN), the thread waits as a host socket's reader does, other
  threads running, and the idle wait's POLL awaits CONTROL among the
  sockets. Nothing preempts the guest, so it takes an input
  only at a kernel entry: where input arrives is a journaled response at
  a call, exact on replay with no count of work. The guest is a function of
  the image, the command, and those inputs.

What this costs: one core per environment, and cooperative scheduling:
a thread switches only at a syscall (one that blocks or yields, or, while another
can run, once 10 ms of virtual time has passed, of any threads, since the
scheduler last looked at the host); one that spins without syscalls runs until it stops
([processes.md](processes.md)).

### Nothing in flight: every response is a quiescent point

Every exchange between guest and host is a call the guest makes on the
hypercall and waits on, stopped, until the host answers; the host never
writes into a running guest, and there are no devices, queues, or
interrupts. A VM stops only after a response: those are its quiescent
points, as a context switch is RCU's quiescent state, a cancellation
point POSIX's place to act on a cancel, and a safepoint the JVM's place
to stop a thread. So a stopped VM has nothing in flight: its whole state is guest RAM and the vCPU's
registers. Three things follow. A branch is a `fork(2)` of the VMM
process and a checkpoint a copy of RAM and registers, with nothing to
quiesce or serialize first (Firecracker and Kata pause the VM and
serialize its devices' state, virtio queues included; gVisor stops every
task and saves its Sentry's kernel objects). A journal needs only the responses,
since each input arrives as the answer to a call at a known point. And
a replay can stop, or a branch start, after any response; a live
environment stops after a read of stdin that found nothing yet
(-EAGAIN). The price is that the guest can't be told anything between
calls: input waits for its next kernel entry.

### Answers, the guest's tables, and the host's policy

What crosses between guest and host takes one of three ways, and which
way decides whether a journal holds it:

| Way | Direction | What | In the journal |
|---|---|---|---|
| A hypercall | the guest asks, the host answers | output, stdin, the network, waits, exit | the answers: they are the inputs |
| A table the guest keeps | the guest writes, the host reads with the vCPU stopped | each 2 MiB page's frames allocated (`HUGE_PAGES`' `allocated`) | never: the guest doesn't read it back |
| A host action | the host acts on its own, with the vCPU stopped | releasing free memory, forking a branch or a snapshot | only what the guest can observe |

So the guest owns its state and keeps it where the host reads it, and the host owns policy:
when to release memory (after 1 s with the guest waiting, and at once
in a branch's pause), when to keep a snapshot. A release and a branch
leave nothing the guest can see (a frame is zeroed before reuse), so
they leave nothing in the journal. The host reads the guest's tables as it
reads any request: as the guest wrote it, bounded before it names
memory. A new mechanism picks its way by these questions: is it an input, a fact the guest
keeps, or a host action; and if a host action, can the guest observe it?

### Time: virtual inside, real only through the network

Programs read clocks constantly, and real time is the most common source
of nondeterminism; but some things need real dates: a TLS certificate is
valid from a date, apt rejects package lists signed "in the future", and
cloud APIs reject requests whose clock is off. The resolution: everything
that needs real time arrives over the network (or with stdin), so real
time enters there and only there, in the calls' responses, journaled with
what they bring. Inside, time is virtual: it advances as programs read it and jumps
to the next deadline when every thread waits, so a `sleep` or a test's
timeout costs nothing and durations repeat; the wall clock starts at the
image's creation and only steps forward to the host's time a response
carries ([time.md](time.md) has how).

What this costs: CPU work is not counted, but syscalls are: each, and
each `rdtsc`, takes 10 µs of virtual time, so a program's calls move its clock, the same on
every replay, and work raced against a timer can lose, as on Linux. A
computation between syscalls still appears to take no time, and a timer
in the guest (`timeout N`, SIGALRM, a watchdog) never fires around it;
with no preemption, a pure CPU loop also starves the guest's other
processes (a known difference from Linux).

### Journals hold inputs

In state machine replication's terms, the guest is a deterministic state
machine, the image and the boot block its initial state, and the journal
its input log; replay is a replica rebuilt from the log, a checkpoint a
snapshot with the log's suffix after it, and a branch a replica that
forks. Restoring a checkpoint and replaying the journal's events after it
is *rolling forward*, as a database repeats
history from a checkpoint through its log (ARIES); but where a database's
log must hold each change to its pages, ours holds only the inputs, and
the machine recomputes the rest (piecewise determinism). One difference: the machine pulls its inputs. Each arrives as the
response to the guest's own call, at a quiescent point, so the log needs
no timestamps or instruction counts (rr's and QEMU's replay inject
events into a running machine and must). The code says request and
response; an input is what a response brings from outside.

A journal is the abi's messages to the guest, in order: the header (a
run's from boot: the image digest, then the boot block, abi's bytes: start time, RAM's size, and
init's first message, the entrypoint's EXEC: the command, environment, and directory;
a branch's: its parent and where in it the branch starts, its image and run
its chain's first journal's), then each
response from outside (stdin and the network: all that comes in), as the
guest got it; nothing from the guest, not even its exit. Output is not
stored: replay produces it again. A replay checks that the run asks for
exactly the responses recorded and then exits by itself, not what it asks
or sends out (no hashes of the output), so a
replay that diverged but asks as often passes; its exit code is its own
result ([journals.md](journals.md)).
A run with no input journals in a few hundred bytes, however much it prints;
a run that fetched from the internet replays offline, years later. The
journal is written at the boundary, so it covers what the guest does in
full, and costs nothing per syscall.

### Branch the whole environment

An environment stops between commands (after its read of the next one), and
`pbox branch` copies the VMM process with `fork(2)`: guest RAM becomes the
host's copy-on-write copy, and the copy makes its own KVM VM with the same
vCPU state. Because all guest state (processes, files, the clock) lives
in guest memory, nothing else needs copying, and each side pays only for
the pages it writes (the costs: [environments.md](environments.md)). Each branch's
journal continues from the original's, so every branch replays from the
start. A snapshot is a branch kept idle, with no KVM VM: it runs nothing,
but branches new environments in its state; to take back a step that
failed or never ends, the snapshot taken before it is branched and the
environment stopped (a new name: there is no restore in place). (A
snapshot in a file system's sense: read-only, point in time,
copy-on-write, in memory; not Firecracker's, which is written to files,
our checkpoint.) And because a
run is a function of its image and its journal, a recorded environment
is had again at any event after the fact, even once it is gone: `pbox
replay <journal> --at <index>` replays its events up to the index,
mid-command or between commands ([journals.md](journals.md)), to a snapshot there. So a state is held in four forms: **live**, an
environment running in its VM; a **snapshot**, its guest memory and vCPU
kept in a process with no VM (fast, gone with that process); a
**checkpoint**, a recorded environment's snapshot written out to a file
beside its journal, its memory's own pages and the vCPU but not the
image or the journal (it outlives the host and moves, with its journal's
directory, to another machine, which maps the image from its own store,
[environments.md](environments.md)); and a **recording**, a
journal and an index in it (any event, at the cost of replaying to it).
The snapshot is the hub, read-only, of a point in time, and copied on
write: every other form converts to or from it, and only a branch runs
one. `pbox snapshot` takes a live environment to a snapshot, `pbox
branch` a snapshot to a live environment, `pbox checkpoint` a snapshot to
bytes, `pbox restore` bytes to a snapshot, and `pbox replay --at` a
journal's first events to a snapshot; given a live environment, `branch`
branches it directly and `checkpoint` writes its snapshot's, the
snapshot then stopped; and given a
checkpoint or `<journal> --at <index>`, `branch` restores or replays to
a snapshot, branches it, and stops it, the two steps as one. So a
restored or replayed state is branched as often as wanted, restored or
replayed once. Snapshots
are a cache over replay, and so is a checkpoint while the journal that
reached it is kept; a journal starts at boot and replays from there. A
branch's journal copies nothing: it points at its parent's and where it
branched, then holds its own responses, and so does a checkpoint, so an environment branched from it records on, and `pbox replay <journal> --at
<index>` starts from the nearest checkpoint at or before the index beside the journal. Determinism makes branching meaningful: two branches
given the same command produce the same result, so differences come
from the actions, not from noise.

The concepts in pairs, a form kept and its use, and where each is in
the code; restore and replay each give back a snapshot: the one a
checkpoint was written from, or the state a recording passed at the
index:

| Pair | Keep | Use | Host (`picobox-host/src/env/`) | VMM |
|---|---|---|---|---|
| snapshot & branch | `pbox snapshot`: a live environment → a snapshot | `pbox branch`: a snapshot (or a live environment, a checkpoint, a journal `--at`) → a live environment | `Env::snapshot` → `Snapshot`; `Snapshot::branch`, `Env::branch` → `Env` | `Vm::save_cpu`, `Vm::into_state` → `VmState`; a branch forks, then `VmState::resume` |
| checkpoint & restore | `pbox checkpoint`: a snapshot (or a live environment) → bytes | `pbox restore`: bytes → a snapshot | `Snapshot::checkpoint`, `Env::checkpoint`; `start::restore` → `Snapshot` | the same `VmState`, written and read |
| record & replay | every run (`--journal` keeps it) | `pbox replay <journal> --at <index>`: a journal's first events → a snapshot | `record::Recorder`; `replay::Replay`, `start::replay` → `Snapshot` | none |

A branch is a fork of the VMM's process and then a resume, so the VMM's
word is resume and the host's is branch (one word a layer).

### Images mapped in place

An image's layers are each converted once into a format whose files
are page-aligned, and the host merges them once, when the image is
imported, into the image's metadata (the newest layer's name wins, a
whiteout hides older ones, rather than the kernel merging each
directory as it reads it). Each VM maps the metadata and the
layers privately, at fixed bases whatever its RAM, each layer from a
2 MiB boundary: the kernel
reads the metadata alone for the tree, maps the files' pages,
in their layers, straight into programs (shared libraries, Python's
standard library), and never writes them: a file from the image is
copied whole into RAM's frames on its first change (a write, a truncate,
which copies only what it keeps, or a write to a shared mapping), not at
an open, as overlayfs copies up (rather than the host copying a page as
it is written, for that VM alone), and the host
maps the image read-only, so a stray write ends the run. So starting
costs nothing per file, images share the layers they have in common, on
disk and in the host's page cache, all a run changed is in its own
frames, and the file system the guest sees is the image plus its own
writes, in its memory, which branches with it. Files' new pages and
copies are RAM's, so `-m` bounds programs and files together, as
Docker's memory cgroup counts tmpfs and the page cache (rather than a
disk of its own, whose large KVM slot would cost most of a start on
Linux 6.8). Hard links are common (uv links packages from its cache),
so `link` must be cheap.

### Docker's interface, kept outside the kernel

Harnesses call `docker run -d` and `docker exec`; `pbox` takes the same
arguments. A live environment's program is Picobox's init (`/pbox-init`), which
runs each command the environment's server sends it on CONTROL (the
exec protocol); `pbox exec` asks the server on its API socket.
So the kernel knows nothing of environments, and a whole agent session is
one run: journaled, replayable, and branchable like any other. Commands
are the interface, as `docker exec`'s: each one a request, its output
and exit code the answer, so a step is one
request with a clear end, where branches, snapshots, and a journal's
steps fall. An interactive terminal (`pbox exec -t`) is a command too, one request ending with its
command: what is typed comes as its stdin, what the terminal shows as
its output, its size fixed at its start.
Inside, programs make their own pseudo-terminals, which is how Terminal-Bench's Terminus drives tmux: each
`send-keys` and `capture-pane` is a command, a step with an end; the
VM runs between commands, so what a step types into tmux runs
while the model thinks.

### The network at the socket level

The guest has no network stack and no network card: an internet
socket's connection is a byte channel the VMM dials on a host socket, so
the host's TCP/IP does the protocol (as gVisor's host network and libkrun's TSI do). Loopback
stays in the guest, as a container's localhost does, so the host's
127.0.0.1 is out of reach; every other address goes where the host's
sockets go, unfiltered ("Limits" says what that reaches); a
guest's TCP listener is one on the host too, at its environment's own
loopback address (none with `--no-publish`).

## What it is for

The main use is the sandbox a personal-assistant agent works in: a
shell, files, a browser, documents. RL training and evaluation of agents
come second, and agent benchmarks' tasks are how progress is checked.

Each use draws on some of five properties:

- **D, deterministic.** The same image and inputs give the same run.
  Randomness (hash seeds, temporary names, which of two racing threads
  goes first) is fixed at one value, not removed: a patch that iterates
  a set unordered passes in a container on some runs, and in Picobox
  always or never.
- **J, journaled.** A run that takes live input (stdin, the internet)
  replays offline from its journal, given the same image and the same
  `pbox` build.
- **B, branchable.** A live environment, processes included, branches
  in milliseconds, copy-on-write.
- **V, virtual time.** `sleep` and timeouts cost nothing when nothing
  else can run.
- **S, small and fast.** An environment starts in milliseconds and
  holds little memory idle, and its boundary is seven hypercalls.

Picobox is meant for uses that need several of these at once. One that
needs a single property usually has a better tool: a sandbox (gVisor,
Firecracker), a snapshot (DeltaBox, CRIU), or a debugger (rr).

| Use | Needs | What it gives |
|---|---|---|
| A personal assistant's sandbox (a shell, files, a browser, documents) | S B J | a small boundary; a step taken back by branching the snapshot taken before it, processes included; files in and out as commands, with no host mount; what the assistant took in, replayable |
| RL rollouts and search (GRPO groups, best-of-N, tree search) | B D S | resets and branches in milliseconds; a reward computed twice is the same number |
| Counterfactuals for training data | B D | a branch at step k tries another action and gets the real observation, not a model's guess |
| Debugging an agent's failure | J D | the episode replayed exactly, and any event of it had again as a snapshot to branch (`pbox replay <journal> --at <index>`, [journals.md](journals.md)) |
| Checkable benchmark results | J D | a submission carries its journals; anyone replays them to compute the rewards again and see every command |
| A deterministic performance reward | D | guest instructions are the same every run, where time is noise |
| Analyzing untrusted packages (`pip install`, `npm install`) | V J S | malware that sleeps to outwait a sandbox has its sleep returned at once; its journal holds every response it got |
| A sandbox for generated code | S | a small boundary and no host mounts; where it may connect is the host firewall's to say |
| An audit trail | J | a run replayable rather than only logged |

### RL environments

Agent RL resets an environment to a task's start, runs the policy's
commands in it one step at a time, and ends each episode with a reward
(the task's tests). Search methods branch the environment and try
several actions from the same state. The environment is on the critical
path of every rollout, and a trainer runs thousands at once.

| Need | Picobox | docker (a container per environment) |
|---|---|---|
| Reset to a task's start | `pbox run -d`, or `pbox branch` of a warmed template: milliseconds | `docker run`, cold every time |
| A step (one command) | a request on the environment's API socket | `docker exec`: a process and the runtime's setup |
| Branch between steps | `pbox branch`: the whole VM, processes included, copy-on-write | `docker commit` and `run` (files only) or CRIU |
| Undo a step | branch the snapshot taken before it and stop the old environment, even if the step never ends | `docker commit`, then a new container (files only) |
| The same actions, the same reward | offline episodes repeat byte for byte | flaky tests, timing, random temporary names |
| Explain a reward later | the journal replays the episode offline | logs, if any |
| Many environments per machine | a branch of a template holds only the pages it writes | a container per episode, and its runtime |

How to use it ([environments.md](environments.md) has the costs):

- **Drive it** with `picobox_host::env`'s `Env` and `Snapshot`, the
  Python binding, or `pbox` from any language. A step is a request on
  the environment's API socket, cheaper than a `pbox exec` process.
- **Reset by branching a template.** Run a task's setup once (install,
  import the heavy modules, even `pytest --collect-only` to fill
  `__pycache__`), snapshot it, and branch the snapshot for every
  episode. Each branch pays only for the pages it writes.
- **Snapshot before a risky step.** If the step breaks the environment
  or never ends, branch the snapshot and stop the old environment. A
  recorded environment needs no snapshot: `pbox branch <journal> --at
  <index>` starts again at any step's index, by replaying up to it.
- **Train without the network** where possible: then nothing outside
  the image comes in, and an episode repeats exactly, dates included
  (the clock starts at the image's creation, [time.md](time.md)).
- **Record episodes worth keeping** (`--journal`), to debug a reward or
  audit a trajectory later.

## The parts

| Document | What | Code |
|---|---|---|
| [vmm.md](vmm.md) | the boundary: the seven hypercalls and the halt that ends a run, memory map, boot, what the trace reads | `picobox-vmm`, `picobox-abi` |
| [kernel.md](kernel.md) | how syscalls are answered; starting programs | `picobox-kernel/src/main.rs`, `hypercall.rs`, `exec.rs`, `arch.rs` |
| [memory.md](memory.md) | frames, the kernel heap, address spaces, page faults, copy-on-write | `frame.rs`, `heap.rs`, `mm.rs`, `paging.rs` |
| [processes.md](processes.md) | threads, scheduling at syscalls, blocking, signals, ids | `task.rs`, `wait.rs`, `sched.rs`, `signal.rs`, `arch.rs` |
| [files.md](files.md) | the file tree over the image, fds, pipes, polling | `fs.rs`, `pseudo.rs`, `file.rs`, `fd.rs`, `pipe.rs`, `pty.rs`, `poll.rs` |
| [time.md](time.md) | virtual time; real time from the network | `time.rs` |
| [network.md](network.md) | sockets at the VMM, loopback, the host's addresses, DNS | `socket.rs`, `inet.rs`, `netdev.rs`, `picobox-vmm/src/live.rs` |
| [images.md](images.md) | pulling, converting layers, the image format | `picobox-image`, `picobox-host/src/store.rs`, `picobox-host/src/oci/import.rs` |
| [journals.md](journals.md) | record and replay | `picobox-host/src/{journal,record,replay}.rs` |
| [debugging.md](debugging.md) | tracing a run's syscalls, a panic's report, call chains once | `picobox-host/src/profile.rs`, `picobox-host/src/symbols.rs` |
| [running.md](running.md) | using it: `pbox run` and its counts, `pbox` and `pbox-images`, the Python binding, files in and out, `pbox build`, seeing a GUI program | `picobox-host`, `picobox-py` |
| [environments.md](environments.md) | how a live environment works: its server and init, the API socket, and by verb branch, snapshot, checkpoint, restore, and replay to an index | `picobox-host/src/env/`, `picobox-init` |

## Limits

In scope: daemons run for clients inside the
environment, on loopback or Unix sockets (a mail system, sshd for git
pushes, a web server the tests fetch from); and reaching them from the
host: each environment and each branch on a
loopback address of its own, a free one or `--publish`'s, where a guest's
TCP listener is one on the host too, at the same port (a GUI through
noVNC in the guest, a dev server, Jupyter; a port the host already uses
there stays the guest's alone; at most 64 a VM, a listen past them
`EMFILE`), a branch's listeners its own again at its address, its
connections inputs a journal records; with `--no-publish`, an
environment's servers are its own, so benchmark runs on a shared host
stay apart. A
daemon runs between commands too: while the server waits for the
next command, its timers take real time, as beside any wait for a host
socket; with nothing in the background, the VM sleeps in one POLL.

Out of scope on purpose (a program that needs one stays unsupported):
inbound
connections from beyond the host's loopback and servers run for others,
distributed training (not a target, though some runs), emulators and VMs
run inside the environment (qemu's TCG), and architectures and hosts other than x86-64 no
older than Intel's Haswell or AMD's Zen 3 (pbox refuses a host without the kernel's own POPCNT, LZCNT, BMI1, BMI2, or MOVBE; the rest unchecked). A
failure ends the process that caused it, but for two: RAM's limit is the
VM's (out of memory in the kernel ends the run: a fault in kernel mode,
as a syscall's copy, the kernel's own memory, as page tables made
outside a fault or the kernel heap's fixed room used up; a harness gives
programs and files more with `-m`, which doesn't bound the heap; a
program's own page fault that finds RAM all used ends that
process, as SIGKILL would, and logs why: pid 1's too, whose end is the
run's, with no case of its own; and a shared mapping's page the file
can't be given is the process's SIGBUS, as Linux's past a file's end),
and so is every thread blocked for good. The speed of preparing an image
(pull, convert) is not a goal.

What the kernel assumes of the machine and the system it presents,
true today and relied on: one file system and no mounts (every path's
`st_dev` is 1, `statfs` the same tmpfs answer everywhere, `rename` and
`link` never `EXDEV` but of /proc's files and of anon files, which are no
file of the tree, `mount` `ENOSYS`); /dev and /proc the kernel's
alone, as docker's mounts make them (an image's names there are hidden,
and only /proc, /proc/net, /proc/sys, /proc/sys/kernel, and their constant files
(cpuinfo, version, stat, filesystems, net's two, pid_max, and the mount table:
[files.md](files.md)) are in the init layer, each other name there the kernel's at its lookup, so boot
makes nothing);
no `/sys` but the init layer's three lists of CPUs (another path under it is `ENOENT`, logged); pseudo-terminals as
tmux and ssh need them, two pipes and a line discipline on write (no
canonical mode or sessions); one user (ids kept, a new file the creator's, its group a
set-group-ID directory's, and permission bits reported, but
none enforced, an environment having one user, but for an execute bit at
exec and `access(X_OK)`, and only root taking ids it lacks); and one CPU
(one vCPU per environment: CPU 0 in `sched_getaffinity` and `getcpu`,
one processor in /proc/cpuinfo and sysfs's CPU lists).

Signals as far as programs have needed
(handlers, `kill`, faults as SIGSEGV, SIGBUS, SIGFPE, SIGILL, and SIGTRAP, `alarm` and `setitimer`
in virtual time, process groups); no preemption between syscalls, so a
thread spinning without them is stopped only from outside, and a command
sent to a live environment waits while its programs compute without
syscalls (the kernel looks at its control channel every 10 ms of
virtual time, 1,000 syscalls, and when every thread waits: an `exec` behind a 10 s pure-Python loop
waits the 10 s); CPU work between syscalls not counted; x86-64
with KVM only, on a host no older than Intel's Core Haswell or AMD's Zen 3,
of which the guest sees a fixed model (agents' images are amd64 first).
The host runs Linux
6.8 or later (a KVM memory slot's cost grows with its size on Ubuntu's
6.8, so with RAM and the image: [vmm.md](vmm.md)). The syscalls are the ones real images need: `pbox
run --console` shows each missing one once (and each missing `/proc` or
`/sys` path).

Choices that bound what Picobox protects:

- **Secrets are journaled**: a journal records every command, `exec -e`
  values (an API key) included, and every network response.
- **A guest's network is the host's, unfiltered**: the VMM dials every address a guest
  names as it is, on the host's own sockets, as pbox's user. What the
  host does for a guest is those socket calls (the VMM's `live.rs`,
  behind its checks), its stdin and output, and its
  clock; never a file or a command of the host's. So a guest reaches the
  internet; the host's services on its addresses other than loopback
  (Docker's bridge, 172.17.0.1, where a container reaches its host; the
  LAN), as a container does; and, with no refusal kept, cloud metadata
  (169.254.169.254, with the host's cloud
  credentials where it has them) and other containers on 172.17/16, as
  from a Docker container with no firewall. Not the host's 127.0.0.1: a
  guest's loopback is its own, which its kernel answers and never sends
  out; a kernel taken over could still ask the VMM for the host's
  loopback, which nothing refuses. A host that runs untrusted code
  firewalls what it must (a network namespace, egress rules for pbox's
  user).
- **The VMM is not confined** (no seccomp filter, no jail):
  it runs as pbox's user, with every right that user
  has. A host that runs untrusted code confines pbox's user itself.
- **A command's output can be forged** by a process an earlier command
  left behind: a leftover job holding stdout writes into later commands'
  output. Its exit code can't be: Picobox's init sends it out of band, on
  CONTROL, which no other process can open ([environments.md](environments.md)), where the sh command server's marker in the
  output could be printed by any process that read its nonce. Guest
  userspace is trusted, so nothing more is built for the output.

Not supported, beside what is out of scope above: multiple vCPUs;
`timer_create`; lazy or shared image layers; an OCI runtime shim; a
journal replayed on another kind of CPU. The importer is not
sandboxed. What to support is ranked by traces of agent tasks, not by
an outside compatibility suite (LTP, gVisor's syscall tests).
