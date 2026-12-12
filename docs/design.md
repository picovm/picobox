# Design

What Picobox is, how it differs from what exists, and the ideas that
make it work. Each part has its own document, below; the README has how
to use it; the rest is left for later; `use-cases.md` has what it is for.

## The problem

Agents run their commands in sandboxes: personal-assistant agents, the
main motivation, in VMs with a shell, files, and a browser; agent
benchmarks and RL, a second one, in containers (a SWE-bench task is a
Docker image, a repository, and a test command). Three things that work
needs, containers don't give:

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

`pbox run` runs an OCI image in a micro-VM whose kernel is ours: a small
Linux-compatible kernel written for this (its size held by
`tests/repo/size.rs`), behind a VMM whose whole interface to the guest is nine
hypercalls, each a write to one I/O port: bytes on numbered channels, each call synchronous. Inside, a run is deterministic: one vCPU, threads switching
only at syscalls, virtual time, seeded randomness. Everything the run
takes in from outside (stdin, the network, the host's time) comes in
those calls' responses, so a journal of them, its events, replays the run
exactly. What `pbox run` starts is an environment, the VM and its
host process: a live one (`-d`) serves commands until it is stopped,
and one without `-d` is a short one, ending with its program; the
journal is the environment's. A live environment can be
branched: the whole VM, copy-on-write, in milliseconds.

Three interfaces cross the boundaries, each named for what it is:

- **the hypercalls**: the guest kernel to the VMM, the machine's
  boundary (`picobox-abi`'s `Hypercall`, `vmm.md`): DIAL to EXIT on
  numbered channels, those from boot (CONTROL, STDOUT, STDERR, CONSOLE) as
  plain as the dialed ones, as Linux's system calls are a program's;
- **the VM API**: a client to an environment's server, on its API
  socket, for branch, snapshot, checkpoint, stop, and exec
  (`picobox_host::env`, `running.md`);
- **the exec protocol**: the server to our init, on CONTROL, for what
  runs (`picobox-init`, `running.md`).

The VM API and the exec protocol share one message format (a type
byte, a u32 length, the payload), and an exec's messages go through the
server to init as they are. The kernel's console, on CONSOLE, is output alone.

## The one cut

Most of what Picobox does follows from one decision: **all of an
environment's state is guest RAM and one vCPU's registers, and
everything else crosses nine hypercalls.** Processes, files, sockets'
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
- **Fork** is a copy of guest RAM (the host's copy-on-write `fork(2)`)
  and of the registers: processes, open files, and the clock come along
  without being named.
- **The security boundary** is those hypercalls: the VMM responds to the nine
  and no other exit, reads each request only as abi's `decode`
  makes it a `Hypercall` (refusing any the kernel never makes), bounds
  every number the guest gives before it addresses host memory, and
  makes only internet sockets (every address a request names is an
  internet one, which the host's sockets route as they are; a listen
  names only its port, which the host binds at the environment's
  address): a guest can reach nothing else (what it reaches through
  them: "Limits").

And because the kernel is ours, virtual time makes runs faster, not
only repeatable: a `sleep` or a test's timeout returns at once when
nothing else is runnable, where a container waits it out.

## How it differs

| | Containers (runc, crun) | gVisor | Firecracker, Kata | rr, Hermit, DetTrace | Picobox |
|---|---|---|---|---|---|
| Kernel the program sees | the host's Linux | the Sentry (Go), in user space | a full Linux guest | the host's Linux, intercepted | ours, in a VM |
| Boundary | the host kernel's syscalls | Sentry + seccomp | a VMM with virtio devices | none (a debugger, a test tool) | 1 hypercall (an I/O port write), synchronous requests |
| Deterministic | no | no | no | yes (by intercepting, at a cost) | yes, by construction |
| Record and replay | no | no | no | rr: yes, for debugging | yes: inputs only, offline |
| Branch a live environment | no (CRIU checkpoints) | checkpoint/restore | restore from a snapshot | no | yes, in milliseconds |
| Start (`busybox true`) | a runtime's setup | a sandbox's, and its Go runtime's | a Linux boot | — | milliseconds: no boot to speak of |
| Overhead on real work | none (pip) | some (pip) | little | DetTrace: several times, on builds (ptrace) | none (pip) |

(The benches' rows in the data directory hold what they measured,
the measurements say how; the rest is from the related-work notes.)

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

### A kernel we own, behind a tiny boundary

The guest kernel implements Linux's syscalls as programs need them, and
returns `ENOSYS` (logged once) for the rest; which come next is driven
by real images (`tests/commands/commands.json`, `tests/apps/apps.json`, SWE-bench). It is not the
security boundary: it trusts the program (its pointers are used
unchecked, a bad one's fault absorbed for EFAULT: `kernel.md`), and runs
in the same VM. The boundary is the VMM: the guest can send bytes
(output, its console, a dialed channel's), dial and hang up connections, receive
what came in (stdin, the network), give memory back, and exit, and
nothing else; any other VM exit ends the VM. There are no devices, no
host mounts, no shared directories: the image is the only host data the
guest reads. A program that took over our kernel could break its own
determinism, not the host. Programs still run in user mode (ring 3), for
Linux's behavior rather than for safety: a touch of a guard page
(`PROT_NONE`, mapped without the user bit) or a wild write into the
kernel faults, and the program gets `SIGSEGV` as on Linux, where in ring
0 it would corrupt the kernel; and a fault switches to the kernel's
stack, sparing the 128 bytes below the program's stack pointer that
x86-64 code may use. Ring 0 could keep the first with not-present pages
and the second with a stack per exception (IST), but not the third
without protection keys this hardware lacks, for some 15 lines and a few
cycles a syscall.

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
  `/dev/urandom`, and `AT_RANDOM` give the same bytes every run of one seed; there is
  no address randomization; inode numbers, directory order, and page
  frames are allocated in a fixed order. So a secret made inside a guest
  (a key, a token, a password) is predictable to whoever knows or guesses
  its run's seed; secrets a guest needs come in from the host.
- **Inputs are explicit.** Everything nondeterministic enters through
  the VMM, in the calls' responses: stdin, the network's bytes and
  readiness, the host's time (when the guest gives memory back follows from
  them), and a branch (a POLL answered early: `memory.md`). Only one call waits (POLL), for time
  to pass or for a host channel; one that waited out its timeout with
  nothing ready brought nothing, so its response carries no host time
  and its event holds only its channel count (`journals.md`): the journal holds what the
  outside decided. A read of stdin with nothing read ahead
  asks the host for the next input (a RECV on CONTROL; `pbox run -i`'s
  host responds when input comes, the VM waiting); with none yet in a
  live environment (-EAGAIN), the thread waits as a host socket's reader does, other
  threads running, and the idle wait's POLL awaits CONTROL among the
  sockets. The guest has no preemption, so it takes an input only
  at a kernel entry: where input arrives is a journaled response at a
  call, exact on replay with no count of work. The guest is a function of
  the image, the command, and those inputs.

What this costs: one core per environment, and preemption only at
syscalls (a thread switches out after 1,000 in a row while another can
run; one that spins without syscalls runs until it stops).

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
carries (`time.md` has how).

What this costs: CPU work is not counted, but syscalls are: each, and
each `rdtsc`, takes 10 µs of virtual time,
so a program's calls move its clock, the same on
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

A journal is the abi's messages to the guest, in order: the header (the
image digest, then the boot block, abi's bytes: start time, seed, and
init's first message, the entrypoint's EXEC: the command, environment, and directory), then each
response from outside (stdin and the network: all that comes in), as the
guest got it; nothing from the guest, not even its exit. Output is not
stored: replay produces it again. A replay checks that the run asks for
exactly the responses recorded and then exits by itself, not what it asks
or sends out (a later change removed the hashes that did), so a
replay that diverged but asks as often passes; its exit code is its own
result (`journals.md`).
A run with no input journals in a few hundred bytes, however much it prints;
a run that fetched from the internet replays offline, years later. The
journal is written at the boundary, so it covers what the guest does in
full, and costs nothing per syscall.

### Branch the whole environment

An environment stops between commands (after its read of the next one), and
`pbox branch` copies the VMM process with `fork(2)`: guest RAM becomes the
host's copy-on-write copy, and the copy makes its own KVM VM with the same
vCPU state. Because all guest state (processes, files, the clock) lives
in guest RAM, nothing else needs copying, and each side pays only for
the pages it writes (the costs: `running.md`). Each branch's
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
mid-command or between commands (`journals.md`), to a snapshot there. So a state is held in four forms: **live**, an
environment running in its VM; a **snapshot**, its guest memory and vCPU
kept in a process with no VM (fast, gone with that process); a
**checkpoint**, a recorded environment's snapshot written out to a file,
its memory's own pages and the vCPU but not the image or the journal
(it outlives the host and moves to another machine, which maps the
image from its own store, `running.md`); and a **recording**, a
journal and an index in it (any event, at the cost of replaying to it).
The snapshot is the hub (2026-11-16: snapshot
means something read only and point in time and copy on write and
such"): every other form converts to or from it, and only a branch runs
one. `pbox snapshot` takes a live environment to a snapshot, `pbox
branch` a snapshot to a live environment, `pbox checkpoint` a snapshot to
bytes, `pbox restore` bytes to a snapshot, and `pbox replay --at` a
journal's first events to a snapshot; given a live environment, `branch`
copies it (a fork of it) and `checkpoint` writes its snapshot's, the
snapshot then stopped; and given a
checkpoint or `<journal> --at <index>`, `branch` restores or replays to
a snapshot, branches it, and stops it, the two steps as one. So a
restored or replayed state is branched as often as wanted, restored or
replayed once. Snapshots
are a cache over replay, and so is a checkpoint while the journal that
reached it is kept; a journal starts at boot and replays from there. A
branch's journal copies nothing: it points at its parent's and where it
branched, then holds its own responses,
and so does a checkpoint, so an environment branched from it records on, and `pbox replay <journal> --at
<index>` starts from the nearest checkpoint at or before the index beside the journal
Determinism makes branching meaningful: two copies
given the same command produce the same result, so differences come
from the actions, not from noise.

The concepts in pairs, a form kept and its use, and where each is in
the code; restore and replay each give back a snapshot: the one a
checkpoint was written from, or the state a recording passed at the
index:

| Pair | Keep | Use | Host (`picobox-host/src/env/`) | VMM |
|---|---|---|---|---|
| snapshot & branch | `pbox snapshot`: a live environment → a snapshot | `pbox branch`: a snapshot (or a live environment, a checkpoint, a journal `--at`) → a live environment | `Env::snapshot` → `Snapshot`; `Snapshot::branch`, `Env::branch` → `Env` | `Vm::save`, `Vm::freeze` → `Frozen`; a branch forks, then `Frozen::resume` |
| checkpoint & restore | `pbox checkpoint`: a snapshot (or a live environment) → bytes | `pbox restore`: bytes → a snapshot | `Snapshot::checkpoint`, `Env::checkpoint`; `start::restore` → `Snapshot` | the same `Frozen`, written and read |
| record & replay | every run (`--journal` keeps it) | `pbox replay <journal> --at <index>`: a journal's first events → a snapshot | `journal::Record`; `journal::Replay`, `start::replay` → `Snapshot` | none |

A branch is a fork of the VMM's process and then a resume, so the VMM's
word is resume and the host's is branch (one word a layer).

### Images mapped in place

An image's layers are each converted once into a format whose files
are page-aligned, and the host merges them once, when the image is
imported, into the image's metadata (the newest layer's name wins, a
whiteout hides older ones: decided 2026-11-06, over the kernel
merging each directory as it read it). Each VM maps the layers and the
metadata privately, each from a 2 MiB boundary, right after its RAM: the kernel
reads the metadata alone for the tree, maps the files' pages,
in their layers, straight into programs (shared libraries, Python's
standard library), and never writes them: a file from the image is
copied whole into RAM's frames on its first change (a write, a truncate,
which copies only what it keeps, or a write to a shared mapping), not at
an open, as overlayfs copies up (2026-11-11, over the
host copying a page as it was written, for that VM alone), and the host
maps the image read-only, so a stray write ends the run. So starting
costs nothing per file, images share the layers they have in common, on
disk and in the host's page cache, all a run changed is in its own
frames, and the file system the guest sees is the image plus its own
writes, in its memory, which branches with it. Files' new pages and
copies are RAM's, so `-m` bounds programs and files together, as
Docker's memory cgroup counts tmpfs and the page cache (decided,
2026-11-06, over a disk of its own, whose large KVM slot cost most of a
start on Linux 6.8). Hard links are common: a SWE-bench task makes
about 6,766 at the median, as the uv Harbor's adapter adds links
packages from its cache, so `link` must be cheap; how often a task
renames a directory of the image, the costly case for a later `pbox image`,
is unmeasured.

### Docker's interface, kept outside the kernel

Harnesses call `docker run -d` and `docker exec`; `pbox` takes the same
arguments. A live environment's program is our init (`/pbox-init`), which
runs each command the environment's server sends it on CONTROL (the
exec protocol); `pbox exec` asks the server on its API socket.
So the kernel knows nothing of environments, and a whole agent session is
one run: journaled, replayable, and branchable like any other. Commands
are the interface, as `docker exec`'s: each one a request, its output
and exit code the answer, so a step is one
request with a clear end, where branches, snapshots, and a journal's
steps fall. An interactive terminal (`pbox exec -t`, a user's
"let's try", 2026-11-15) is a command too, one request ending with its
command: what is typed comes as its stdin, what the terminal shows as
its output, its size fixed at its start.
Inside, programs make their own pseudo-terminals,
which is how Terminal-Bench's Terminus drives tmux: each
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

## The parts

| Document | What | Code |
|---|---|---|
| `vmm.md` | the boundary: the nine hypercalls, memory map, boot, what the profiler and the trace read | `picobox-vmm`, `picobox-abi`, `picobox-host/src/respond.rs` |
| `kernel.md` | how syscalls are answered; starting programs | `picobox-kernel/src/main.rs`, `hypercall.rs`, `exec.rs`, `arch.rs` |
| `memory.md` | frames, address spaces, page faults, copy-on-write | `frame.rs`, `mm.rs`, `paging.rs` |
| `processes.md` | threads, scheduling at syscalls, blocking, signals, ids | `process.rs`, `sched.rs`, `signal.rs`, `arch.rs` |
| `files.md` | the file tree over the image, fds, pipes, polling | `fs.rs`, `pseudo.rs`, `file.rs`, `fd.rs`, `pipe.rs`, `pty.rs`, `poll.rs` |
| `time.md` | virtual time; real time from the network | `time.rs` |
| `network.md` | sockets at the VMM, loopback, the host's addresses, DNS | `socket.rs`, `net.rs`, `picobox-host/src/respond.rs` |
| `images.md` | pulling, converting layers, the image format | `picobox-image`, `picobox-host/src/{store,import}.rs` |
| `journals.md` | record and replay | `picobox-host/src/journal.rs` |
| `debugging.md` | tracing a run's syscalls, a panic's report, call chains once | `picobox-host/src/profile.rs`, `picobox-host/src/symbols.rs` |
| `running.md` | `pbox run`, live environments, and by verb branch, snapshot, checkpoint, restore, and replay to an index; `pbox` and `pbox-images`, the binaries; `pbox ui`, a page over them; the Python binding, seeing a GUI program | `picobox-host`, `picobox-cli`, `picobox-ui`, `picobox-py` |
| `plans/` | open proposals, numbered, a page each | |
| `rl.md` | Picobox as an RL environment: reset, step, branch, snapshot, what is missing | |
| `use-cases.md` | what it is for: assistants' sandboxes, RL and evaluation, and beyond | |
| `programs.md` | what programs depend on: each Linux behavior a named program needed or broke on, and whether it is specified, documented, or undocumented | |

## Limits

In scope (2026-11-12): daemons run for clients inside the
environment, on loopback or Unix sockets (a mail system, sshd for git
pushes, a web server the tests fetch from); and reaching them from the
host
(first opt-in
per environment, then on by default):
each environment and each branch on a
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

Out of scope on purpose (a task that needs one
stays unsupported, its note saying why): inbound
connections from beyond the host's loopback and servers run for others,
distributed training (not a target, though some runs: Terminal-Bench 2's
torch-pipeline-parallelism passes, its torch-tensor-parallelism hangs on
the wake's yield, a known gap), emulators and VMs run inside the
environment (qemu's TCG: Terminal-Bench 2's qemu-startup and
qemu-alpine-ssh; torch-tensor-parallelism is not a
target workload either), and architectures and hosts other than x86-64 no
older than Intel's Haswell or AMD's Zen 3 (no checks for older hosts). A
failure ends the process that caused it, but for two: RAM's limit is the
VM's (out of memory in the kernel ends the run: a fault in kernel mode,
as a syscall's copy, the kernel's own memory, as the heap and page
tables made outside a fault, or pid 1's fault; a harness gives more with
`-m`; a program's own page fault that finds RAM all used ends that
process, as SIGKILL would (a), and a shared mapping's page the file
can't be given is the process's SIGBUS, as Linux's past a file's end),
and so is every thread blocked for good. The speed of preparing an image
(pull, convert) is not a goal.

What the kernel assumes of the machine and the system it presents,
true today and relied on: one file system and no mounts (every path's
`st_dev` is 1, `statfs` the same tmpfs answer everywhere, `rename` and
`link` never `EXDEV` but of /proc's files and of objects, which are no
file of the tree, `mount` `ENOSYS`); /dev and /proc the kernel's
alone, as docker's mounts make them (an image's names there are hidden,
and only /proc, /proc/self, /proc/net, and their constant files
(cpuinfo, version, stat, filesystems, net's two, and the mount table:
`files.md`) are in our layer, each other name there the kernel's at its lookup, so boot
makes nothing);
no `/sys` but our layer's three lists of CPUs (another path under it is `ENOENT`, logged); pseudo-terminals as
tmux and ssh need them, two pipes and a line discipline on write (no
canonical mode or sessions); one user (ids kept, a new file the creator's, its group a
set-group-ID directory's, and permission bits reported, but
none enforced, it being one user's sandbox, but for an execute bit at
exec and `access(X_OK)`, and only root taking ids it lacks); and one CPU
(one vCPU per environment: CPU 0 in `sched_getaffinity` and `getcpu`,
one processor in /proc/cpuinfo and sysfs's CPU lists).

Signals as far as programs have needed
(handlers, `kill`, faults as SIGSEGV, SIGBUS, SIGFPE, SIGILL, and SIGTRAP, `alarm` and `setitimer`
in virtual time, process groups); no preemption between syscalls, so a
thread spinning without them is stopped only from outside, and a command
sent to a live environment waits while its programs compute without
syscalls (the kernel looks at its control channel every 1,000 syscalls
and when every thread waits: an `exec` behind a 10 s pure-Python loop
waits the 10 s; kept so, 2026-11-18, with a later change's
arrival-driven form, about 155 lines and 160 journal bytes an arrival,
as what would end it); CPU work
between syscalls not counted; x86-64
with KVM only, on a host no older than Intel's Core Haswell or AMD's Zen 3,
of which the guest sees a fixed model (agents' images are amd64 first,
SWE-bench's amd64 only; the
arm64 port the prototype began on is in git history). The host runs Linux
6.8 or later (a KVM memory slot's cost grows with its size on Ubuntu's
6.8, so with RAM and the image: `vmm.md`). The syscalls are the ones real images have needed: `pbox
run --console` shows each missing one once (and each missing `/proc` or
`/sys` path), and the parity runs against docker say
which come next.

Decided (moved from the known gaps, 2026-11-14):

- **Results stay in the data directory**, not the repository:
  2026-11-03), and the data directory is a git repository of its own,
  a results repository (private), holding the raw records only and no
  journals:
  moving hosts means a clone, plus the journals and images by hand.
- **Secrets** stay on the host, which makes authenticated requests for
  the guest; journals record placeholders (2026-10-20).
- **Kept** (2026-11-11 and 12): `tests/repo/size.rs`'s budget
  history, Kata's docker runtime, snapshot and checkpoint as separate
  commands, the image's read-only KVM slot.
- **Dropped**: Gaia2, hackbench, redis-benchmark, podman, restore in
  place, state ids, a kernel digest in journals, a differential
  file-system test against docker; a recorded branch of a checkpoint
  (2026-11-12); SpreadsheetBench-Verified after its 40 of 40
  under pbox: Python and spreadsheet
  libraries, with no system surface the other suites lack.
- **A guest's network is the host's, unfiltered**:
  the VMM dials every address a guest
  names as it is, on the host's own sockets, as pbox's user. What the
  host does for a guest is those socket calls (`respond.rs`, trusted
  host code behind the VMM's checks), its stdin and output, and its
  clock; never a file or a command of the host's. So a guest reaches the
  internet; the host's services on its addresses other than loopback
  (Docker's bridge, 172.17.0.1, where a container reaches its host; the
  LAN), as a container does; and, by choice (no refusal
  kept), cloud metadata (169.254.169.254, with the host's cloud
  credentials where it has them) and other containers on 172.17/16, as
  from a Docker container with no firewall. Not the host's 127.0.0.1: a
  guest's loopback is its own, which its kernel answers and never sends
  out; a kernel taken over could still ask the VMM for the host's
  loopback, which nothing refuses now. A host that runs untrusted code
  firewalls what it must (a network namespace, egress rules for pbox's
  user).
- **The VMM is not confined** (2026-11-06, 13 and 14: no
  seccomp filter, no jail; `use-cases.md`): it runs as pbox's user, with
  every right that user has. The numbers (the design critique of
  2026-11-17, on the old host, gone: `/mnt/pmem/kernook-build/design-critique-2026-11-17.md`):
  after the first KVM_RUN, four strace'd runs (a run, a live
  environment's exec, snapshot and branch, a recorded run and its
  replay) made 33 distinct host syscalls, about 45 to 50 with the paths
  only the code has. A filter for them, 110 to 140 lines of BPF, still
  can't close `openat`, `connect`, or the KVM ioctls, because a branch
  opens /dev/kvm (and makes its API socket) after the guest has run: it
  narrows the host kernel's surface, not the user's files or the other
  environments. Being irreversible and process-wide, it would live in
  the pbox binary, not picobox-vmm, so no in-process test or fuzz run
  would exercise it, and a syscall a rarely tested path adds (a guest's
  listen, ICMP, a recorded branch) would end a run while the tests
  pass.
- **A command's output can be forged** by a process an earlier command
  left behind: a leftover job holding stdout writes into later commands'
  output. Its exit code can't be: our init sends it out of band, on
  CONTROL, which no other process can open (`running.md`), where the sh command server's marker in the
  output could be printed by any process that read its nonce. Guest
  userspace is trusted, so nothing more is built
  for the output; a later change would have closed it.

Not now (the user's), beside what is out of scope above: new suites
until the five are done (famous ones with ground
truth, one at a time): τ³-bench, ClawsBench, PinchBench, GAIA, SWE-bench
Pro, Multi-SWE-bench, and OSWorld-Verified's
tasks (no OSWorld pass rate is claimed, since its
community solutions edit files with no GUI and a model's replayed clicks
would be fragile; OSWorld stands in the evaluation as its 8 apps' checks,
the desktop sessions, and Figure 1's task d681960f); the RL training
sets. Multiple vCPUs; preemption; `timer_create`; budgets in guest instructions;
bare Firecracker beyond the benchmark environment (Kata on Firecracker runs tasks
since 2026-11-18: wanting Firecracker in the task-level
table); lazy or shared image layers; an OCI runtime
shim; re-grading recorded episodes; a journal replayed on a second kind
of CPU; sandboxing the importer; an outside compatibility suite (LTP,
gVisor's syscall tests: the workload study ranks what to support
instead). Not worth it, so not proposed again: a hash table beside a
directory's sorted entries, replacing the VMAs' sorted Vec, either
kernel allocator rewrite, `pseudo::proc_which` as a
`ProcDir` enum (about six lines for two named numbers, 2026-11-12).
