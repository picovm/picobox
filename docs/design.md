# Design

This document explains what Picobox is, how it differs from other sandboxes, and the design ideas behind it. Each subsystem has its own document under [The parts](#the-parts). For CLI usage, see [running.md](running.md) and the repository README.

## The problem

Agents run their commands in sandboxes. Personal-assistant agents—our primary motivation—run in VMs with a shell, files, and a browser. Agent benchmarks and RL—the second—typically run in containers: a SWE-bench task is a Docker image, a repository, and a test command.

Standard containers fall short in three ways:

- **Determinism.** Test outcomes depend on scheduling, clocks, and random seeds. Episode rewards become noisy, and a failure seen once may never reproduce.
- **Offline replay.** You want a record of what happened that can be rerun and verified long after the external network that answered is gone.
- **Fast branching.** Undoing an assistant step, best-of-N search, tree search, and RL rollouts all need to copy a live environment between steps and try different actions from the same state, cheaply and repeatedly.

At the same time, the sandbox has to run existing images and harnesses as they are—such as SWE-bench images and `docker run -d` / `docker exec` workflows.

## What Picobox is

`pbox run` executes an OCI image inside a **picoVM**: a micro-VM with no virtual devices, whose kernel and VMM are co-designed. The guest kernel is a small Linux-compatible kernel written for Picobox. The VMM's entire interface to the guest consists of seven synchronous hypercalls (I/O port writes carrying bytes on numbered channels) and a halt instruction to end the run.

Inside the VM, execution is deterministic: one vCPU, cooperative thread switching at system calls, virtual time, and randomness from a fixed seed. Everything the guest receives from outside—stdin, network traffic, and host timestamps—arrives in hypercall responses. Recording those responses in a journal is enough to replay the run bit-for-bit.

`pbox run` creates an **environment**: the VM together with the host process serving it. A detached environment (`-d`) serves commands until stopped; a foreground run ends with its program. The journal belongs to the environment, and a live environment can be branched copy-on-write in milliseconds.

Three interfaces cross the system's boundaries:

- **Hypercalls** (`picobox-abi`'s `Hypercall`, [vmm.md](vmm.md)): the guest-to-VMM boundary (`DIAL` through `POLL` on numbered channels). Boot channels (`CONTROL`, `STDOUT`, `STDERR`, `CONSOLE`) use the same channel abstraction as dialed connections.
- **The VM API** (`picobox_runtime::env`, [environments.md](environments.md)): the client-to-server interface over an environment's API socket for `branch`, `snapshot`, `checkpoint`, `stop`, and `exec`.
- **The exec protocol** (`picobox-abi`'s `init`, [environments.md](environments.md)): the host server-to-init protocol over `CONTROL` for launching commands and streaming I/O.

The VM API and the exec protocol share a single framing format (a 1-byte type, a `u32` length, and a payload), so `exec` messages pass straight through the server to init. The kernel's `CONSOLE` channel is output-only.

## The one cut: self-contained in-memory state

Most of Picobox follows from a single architectural choice: **all environment state lives in guest RAM and one vCPU's registers, and everything external crosses seven hypercalls.** Processes, files, the guest side of sockets, and the clock all reside in guest memory inside the kernel's data structures.

Four properties follow directly:

- **Determinism.** Only the kernel needs to be deterministic and hypercall responses recorded—there is no other hidden state. Clocks, randomness, hash seeds, memory addresses, temporary names, directory order, thread interleaving, and child exit order all repeat identically.
- **Small journals.** A journal records only incoming hypercall responses (stdin, network data, host timestamps). It captures the entire run at zero per-syscall cost.
- **Instant branching.** Branching is a host copy-on-write `fork(2)` of guest RAM plus vCPU registers. Running processes, open files, and the clock come along automatically with no serialization.
- **Narrow security boundary.** The VMM handles only the seven hypercalls and halt; any other VM exit terminates the VM. It decodes requests strictly through `picobox-abi`, bounds-checks every guest-supplied address before touching host memory, and opens only internet sockets (listen requests name only a port, which the host binds on the environment's loopback address).

Because the kernel is our own, virtual time also makes runs faster: a `sleep` or test timeout returns immediately when no other thread is runnable, rather than waiting out real wall-clock time.

## How it differs

| Feature | Containers (`runc`, `crun`) | gVisor | Firecracker, Kata | rr, Hermit, DetTrace | Picobox |
|---|---|---|---|---|---|
| Kernel seen by program | Host Linux | Sentry (Go, userspace) | Full Linux guest | Host Linux (intercepted) | Picobox kernel in a VM |
| Security boundary | Host kernel syscalls | Sentry + seccomp | VMM + virtio devices | None (debugger / test tool) | 7 synchronous hypercalls + halt |
| Deterministic | No | No | No | Yes (via interception, with overhead) | Yes, by construction |
| Record and replay | No | No | No | rr: yes (for debugging) | Yes: inputs only, offline |
| Live branching | No (CRIU checkpoints) | Checkpoint/restore | Restore from snapshot | No | Yes, in milliseconds (CoW) |
| Startup (`busybox true`) | Runtime setup | Sandbox + Go runtime | Linux boot | — | Milliseconds (no Linux boot) |
| Overhead on real work | None (`pip`) | Moderate (`pip`) | Low | High (ptrace overhead on builds) | None (`pip`) |

Each comparable system trades away something Picobox keeps:

- **gVisor** (and sandboxes built on it, such as Modal and Prime Intellect) also reimplements Linux for isolation, but runs on real threads and real time—so it is neither deterministic nor branchable per step. Picobox uses a smaller, single-vCPU kernel targeting a focused class of workloads.
- **Firecracker and Kata** boot a full Linux kernel and run arbitrary workloads, but inherit Linux's nondeterminism and rely on heavier snapshot/restore rather than millisecond CoW branching.
- **rr, Hermit, and DetTrace** achieve determinism or replay via syscall interception (`ptrace`), which adds significant overhead and provides no sandbox. **Antithesis** makes a full Linux VM deterministic in a modified hypervisor—the same goal, but with a full Linux guest and a much larger hypervisor.

The bet: agent workloads exercise a measurable slice of Linux (shells, Python, `pip`, `git`, compilers, test runners). A kernel implementing that slice—and nothing more—stays small enough to make determinism, replay, and branching straightforward while running unmodified OCI images.

## The ideas

### Clean-slate kernel–VMM co-design

The guest kernel implements Linux syscalls as real images need them (`tests/images/images.json`) and returns `ENOSYS` (logged once) for the rest. The guest kernel is *not* the security boundary: it trusts userspace (a bad user pointer is found by a probe before the syscall acts, and the syscall returns `EFAULT`; see [kernel.md](kernel.md)). Programs still execute in ring 3 for Linux semantics—a stray write into kernel memory raises `SIGSEGV` instead of corrupting kernel state.

The VMM is the security boundary. A guest can send output, dial and close connections, receive stdin and network data, and exit. The host also reads the kernel's free-page accounting while the vCPU is stopped to reclaim memory. Any unexpected VM exit ends the VM. There are no virtual devices, host mounts, or shared directories—the OCI image is the only host data the guest reads. A compromised guest kernel can break its own determinism, not the host.

Owning the kernel makes everything else simple: the scheduler, clock, RNG, filesystem, and address-space layout are deterministic by design rather than by interception.

### Determinism by construction

- **Single vCPU, syscall-level switching.** A thread runs until it blocks, yields, or exits; the next runnable thread runs round-robin. Data races and concurrent output resolve identically on every run.
- **No hidden entropy sources.** `rdtsc` traps and returns virtual time. `CPUID` exposes a fixed `x86-64-v3` model rather than the host CPU, so libraries like `glibc` and `numpy` pick identical code paths across hosts. `RDRAND` and `RDSEED` are omitted; `getrandom`, `/dev/urandom`, and `AT_RANDOM` draw from a fixed seed; ASLR is disabled; inodes, directory entries, and page frames allocate in fixed order. Because guest-generated secrets are predictable to anyone who knows the image and inputs, secrets must be passed in from the host.
- **Explicit inputs.** Everything nondeterministic enters via VMM hypercall responses: stdin, network bytes and readiness, and host timestamps. Only `POLL` blocks waiting for time or host channels; a `POLL` that times out with nothing ready carries no host timestamp and records only its channel count ([journals.md](journals.md)). Reading stdin when empty issues `RECV` on `CONTROL`; if `-EAGAIN`, the thread blocks like a socket reader while other threads run, and the idle `POLL` monitors `CONTROL` alongside sockets. Because nothing preempts the guest, inputs only arrive at kernel entry, making replay exact without instruction counting.

**Trade-off:** each environment uses one core and cooperative scheduling. A thread switches only at a syscall (blocking, yielding, or after 10 ms of virtual time has elapsed since the scheduler last checked the host while another thread is runnable). A pure CPU loop without syscalls runs until it finishes or is stopped from outside ([processes.md](processes.md)).

### Nothing in flight: every response is a quiescent point

Every guest–host exchange is a synchronous hypercall: the guest stops and waits until the host responds. The host never writes into a running guest, and there are no virtual devices, virtqueues, or asynchronous interrupts.

A VM only stops immediately after a hypercall response—its **quiescent points** (analogous to RCU quiescent states or JVM safepoints). Because nothing is in flight at a quiescent point, the VM's complete state is just guest RAM and vCPU registers. Three things follow:

- **Zero-serialization branching and checkpointing.** A branch is a `fork(2)` of the VMM process, and a checkpoint writes RAM and registers directly—no device state or queues to quiesce or serialize.
- **Response-only journals.** Inputs arrive strictly as answers to guest calls at known points.
- **Arbitrary cut points.** Replay can stop—and a branch can start—after any response. A live environment pauses cleanly after a stdin read returns `-EAGAIN`.

The trade-off is that the host cannot notify a guest between hypercalls; incoming data waits for the guest's next kernel entry.

### Answers, the guest's tables, and the host's policy

Guest–host interactions fall into three categories, which determine what enters the journal:

| Mechanism | Direction | Examples | Journaled? |
|---|---|---|---|
| **Hypercall** | Guest asks, host answers | Output, stdin, network, waits, exit | Yes (responses are inputs) |
| **Guest table** | Guest writes, host reads while vCPU is stopped | Per-2 MiB allocated frame counts | Never (guest never reads it back) |
| **Host action** | Host acts while vCPU is stopped | Reclaiming free memory, forking a branch or snapshot | Only if observable by the guest |

The guest owns its state and publishes metadata where the host can inspect it; the host owns policy (such as reclaiming free memory after 1 s of idle waiting or immediately on a branch pause). Because memory reclamation and branching leave no guest-visible effect (frames are zeroed before reuse), they add nothing to the journal. The host validates guest tables the same way it validates hypercall requests, bounding all indices before accessing memory.

### Time: virtual inside, real only through the network

Real clocks are a major source of nondeterminism, yet real dates are required for TLS certificate validation, signed package lists (`apt`), and cloud APIs. Picobox resolves this by keeping time **virtual** inside the VM and bringing real timestamps in only through external responses (network and stdin), journaled alongside the data they accompany.

Inside the guest, virtual time advances on syscalls and `rdtsc`, and jumps directly to the next timer deadline when all threads are waiting—so `sleep` and timeouts finish instantly. The wall clock starts at the image's creation timestamp and steps forward whenever a response carries a newer host timestamp ([time.md](time.md)).

**Trade-off:** CPU instructions between syscalls are not timed. Each syscall and `rdtsc` adds 10 µs of virtual time, so syscall-heavy work progresses the clock deterministically and can race against timers as on Linux. Pure compute loops without syscalls appear to take zero time, so in-guest timers (`timeout N`, `SIGALRM`, watchdogs) will not fire during them.

### Journals hold inputs

In state-machine replication terms, the guest is a deterministic state machine, the OCI image and boot block form its initial state, and the journal is its input log. Replay rebuilds the state from the log, a checkpoint is a saved state plus the log suffix, and a branch forks the state machine.

Unlike database write-ahead logs (which record modified pages), Picobox logs only external inputs and recomputes everything else (piecewise determinism). Because the guest *pulls* inputs synchronously at quiescent points, the log needs no instruction counts or event timestamps.

Guest output is never stored in the journal—replay reproduces it. A run with no external input produces a journal of a few hundred bytes regardless of output volume, and a run that downloaded from the internet replays completely offline ([journals.md](journals.md)).

### Branch the whole environment

`pbox branch` forks a stopped environment's VMM process via `fork(2)`. Guest RAM becomes a host copy-on-write mapping, and the child creates its own KVM VM with the saved vCPU state. Processes, open files, and virtual clocks are preserved, and each side pays only for pages it modifies ([environments.md](environments.md)).

Environment state exists in four forms:

- **Live:** an environment actively running in a VM.
- **Snapshot:** guest RAM and vCPU registers held in a stopped host process with no active KVM VM.
- **Checkpoint:** a snapshot serialized to disk beside its journal, outliving the host process.
- **Recording:** a journal and an event index, reconstructed on demand by replaying up to that index.

The **snapshot** is the hub: every other form converts to or from a snapshot, and branching creates a live environment from one. Undoing a step means branching a prior snapshot and stopping the old environment (there is no in-place restore). Each branch's journal references its parent's journal and records only its own subsequent responses, so any branch can replay from boot; snapshots and checkpoints act as caches over replay.

| Pair | Save | Use | Host (`picobox-runtime/src/env/`) | VMM |
|---|---|---|---|---|
| Snapshot & branch | `pbox snapshot`: live → snapshot | `pbox branch`: snapshot, live env, checkpoint, or journal `--at` → live | `Env::snapshot` → `Snapshot`; `Snapshot::branch`, `Env::branch` → `Env` | `Vm::save_cpu`, `Vm::into_state` → `VmState`; fork, then `VmState::resume` |
| Checkpoint & restore | `pbox checkpoint`: snapshot or live → file | `pbox restore`: file → snapshot | `Snapshot::checkpoint`, `Env::checkpoint`; `start::restore` → `Snapshot` | Serializes and deserializes `VmState` |
| Record & replay | Automatic (`--journal` keeps it) | `pbox replay <journal> --at <index>`: prefix → snapshot | `record::Recorder`; `replay::Replay`, `start::replay` → `Snapshot` | None |

### Images mapped in place

When an OCI image is imported, each layer is converted once into a page-aligned format, and the host merges the layer directory trees into a single metadata structure (resolving overrides and whiteouts upfront).

Each VM maps the metadata and layer files privately and read-only at fixed 2 MiB-aligned addresses. The kernel reads the merged metadata for directory lookups and maps file pages directly from the layers into user processes (shared libraries, Python's standard library). On a file's first modification (write, truncate, or shared-mapping write), the kernel copies the file into guest RAM frames rather than copying on open.

As a result, startup does no per-file work, environments share common layers on disk and in the host page cache, and all guest mutations stay in RAM—so they branch automatically with the VM.

### Docker's interface, kept outside the kernel

Existing harnesses invoke `docker run -d` and `docker exec`, and `pbox` mirrors those flags. A live environment runs Picobox's init (`/pbox-init`), which receives commands over `CONTROL` via the exec protocol; `pbox exec` talks to the environment's server over its API socket.

The guest kernel knows nothing about environments or `exec`. An entire agent session is a single VM run—journaled, replayable, and branchable end to end. Each command is a discrete request with a clear boundary where snapshots, branches, and journal indices fall. Interactive terminals (`pbox exec -t`) follow the same model (with a fixed 24x80 terminal size). Inside the guest, programs can also create pseudo-terminals (for example, an agent driving `tmux` via `send-keys` and `capture-pane`), and the VM continues running background work between commands.

### The network at the socket level

The guest has no TCP/IP stack and no virtual NIC. Each guest internet socket maps to a byte channel dialed by the VMM on a host socket, letting the host kernel handle TCP/IP. See [network.md](network.md) for loopback, host address binding, and DNS behavior.

## What it is for

Picobox is designed primarily as a sandbox for personal-assistant agents (shell, files, browser, documents), and secondarily for RL training and agent evaluation.

It combines five properties:

- **D — Deterministic:** identical image and inputs produce identical execution. Randomness is fixed rather than eliminated, so order-dependent bugs fail or pass consistently.
- **J — Journaled:** runs taking live input (stdin, network) replay offline given the same image and `pbox` build.
- **B — Branchable:** live environments—processes included—branch copy-on-write in milliseconds.
- **V — Virtual time:** `sleep` and timeouts advance instantaneously when idle.
- **S — Small and fast:** millisecond startup, low idle memory, and a seven-hypercall boundary.

Picobox shines when a workload needs several of these properties together. If you need only one, a specialized tool (gVisor, Firecracker, CRIU, rr) is often a better fit.

| Use case | Properties | Benefit |
|---|---|---|
| Personal-assistant sandbox | S, B, J | Small boundary; undo steps by branching prior snapshots (processes included); no host mounts; replayable inputs |
| RL rollouts and search (GRPO, best-of-N, tree search) | B, D, S | Millisecond resets and branches; deterministic rewards |
| Counterfactual training data | B, D | Branch at step *k* to try another action and observe the true outcome |
| Debugging agent failures | J, D | Exact offline replay; branch from any point with `pbox replay <journal> --at <index>` ([journals.md](journals.md)) |
| Verifiable benchmark results | J, D | Submissions ship journals; anyone can replay to verify rewards and inspect commands |
| Deterministic performance rewards | D | Guest instruction counts repeat exactly, avoiding wall-clock noise |
| Analyzing untrusted packages (`pip`, `npm`) | V, J, S | Sleep-evasion malware wakes immediately; every network response is captured |
| Sandbox for generated code | S | Small boundary, no host mounts; egress controlled by host firewall |
| Audit trails | J | Reproducible execution rather than logs alone |

### RL environments

Agent RL resets an environment to a task's initial state, steps through policy commands, and computes a reward from tests. Tree search and rollouts branch mid-episode and run thousands of environments concurrently.

| Need | Picobox | Docker (container per environment) |
|---|---|---|
| Reset to task start | `pbox run -d` or `pbox branch` from a warm template (milliseconds) | Cold `docker run` each time |
| Execute a step | Request on the environment's API socket | `docker exec` (new process + runtime overhead) |
| Branch between steps | `pbox branch` (full VM + processes, CoW) | `docker commit` + `run` (files only) or CRIU |
| Undo a step | Branch prior snapshot and stop old environment, even if hung | `docker commit` + new container (files only) |
| Reproducible reward | Offline episodes repeat byte-for-byte | Flaky tests, timing, random temp names |
| Post-hoc debugging | Replay journal offline | Logs, if captured |
| Density per host | Branches share read-only memory and pay only for dirty pages | Full container and runtime per episode |

Recommended workflow ([environments.md](environments.md) covers costs):

- **Drive via API:** use `picobox_runtime::env` (`Env`, `Snapshot`), the Python binding (`picobox-py`), or `pbox`. Driving the API socket directly avoids spawning a `pbox exec` process per step.
- **Branch from warm templates:** run task setup once (installs, imports, `pytest --collect-only` to warm `__pycache__`), snapshot it, and branch that snapshot per episode.
- **Snapshot before risky steps:** if a command breaks or hangs the environment, branch the prior snapshot and stop the old environment. Recorded runs can also resume at any step via `pbox branch <journal> --at <index>`.
- **Train offline when possible:** without network input, episodes repeat identically, including dates ([time.md](time.md)).
- **Keep journals (`--journal`)** for episodes you want to audit or debug later.

## The parts

| Document | Scope | Key code |
|---|---|---|
| [vmm.md](vmm.md) | Hypercall boundary, memory map, boot, tracing, panic reports | `picobox-vmm`, `picobox-abi` |
| [kernel.md](kernel.md) | Syscall dispatch and program startup | `picobox-kernel/src/main.rs`, `hypercall.rs`, `exec.rs`, `arch.rs` |
| [memory.md](memory.md) | Frames, kernel heap, address spaces, page faults, CoW | `frame.rs`, `heap.rs`, `mm.rs`, `paging.rs` |
| [processes.md](processes.md) | Threads, cooperative scheduling, blocking, signals, IDs | `task.rs`, `wait.rs`, `sched.rs`, `signal.rs`, `arch.rs` |
| [files.md](files.md) | Filesystem over images, fds, pipes, PTYs, polling | `fs.rs`, `pseudo.rs`, `file.rs`, `fd.rs`, `pipe.rs`, `pty.rs`, `poll.rs` |
| [time.md](time.md) | Virtual clocks, real-time sync, deterministic RNG | `time.rs` |
| [network.md](network.md) | Host-backed sockets, loopback, host addresses, DNS | `socket.rs`, `inet.rs`, `netdev.rs`, `picobox-vmm/src/live.rs` |
| [images.md](images.md) | Pulling, layer conversion, image format | `picobox-abi/src/image.rs`, `picobox-runtime/src/store.rs`, `picobox-oci` |
| [journals.md](journals.md) | Record and replay format and verification | `picobox-runtime/src/journal.rs`, `record.rs`, `replay.rs` |
| [running.md](running.md) | `pbox` CLI, `--stat`, `--trace`, Python binding, file transfer, `pbox build`, GUIs | `picobox`, `picobox-runtime`, `picobox-oci`, `picobox-py` |
| [environments.md](environments.md) | Live environments, server/init, API socket, branch/snapshot/checkpoint/restore/replay | `picobox-runtime/src/env.rs`, `picobox-runtime/src/env/`, `picobox-init`, `picobox-abi/src/control.rs`, `picobox-abi/src/transfer.rs` |

## Limits

### In scope

- **Local daemons** serving clients inside the environment over loopback or Unix sockets (mail servers, `sshd`, local web servers for tests).
- **Host access to guest TCP listeners.** Each environment and branch gets its own host loopback address (auto-assigned or set with `--publish`). Guest TCP listeners bind the same port on that host address (e.g., noVNC, dev servers, Jupyter). Ports already bound on that host address remain guest-only; a VM allows at most 64 listeners (exceeding this returns `EMFILE`). Branches rebind their listeners on their own addresses, and incoming connections are journaled. Pass `--no-publish` to keep listeners strictly guest-internal.
- **Background daemons between commands.** While the environment waits for the next command, daemon timers advance in real time alongside socket polls. With nothing running in the background, the VM sleeps in a single `POLL`.

### Out of scope

Programs requiring any of the following are intentionally unsupported:

- Inbound connections from outside host loopback (public-facing servers).
- Distributed multi-node training.
- Nested VMs or emulators (e.g., QEMU TCG).
- Multiple vCPUs, `timer_create`, lazy or shared image layers, an OCI runtime shim, or replaying a journal across incompatible CPU models.
- Architectures other than `x86-64` with KVM, or hosts older than Intel Haswell / AMD Zen 3 (`pbox` checks for `POPCNT`, `LZCNT`, `BMI1`, `BMI2`, and `MOVBE`) or Linux older than 6.8 ([vmm.md](vmm.md)).
- Optimizing image pull/convert speed, or sandboxing the image importer itself.

### OOM and fatal errors

Normally, a fault ends only the offending process. Two conditions end the entire VM:

1. **Kernel out-of-memory** (a fault during a kernel copy, page-table allocation outside a user fault, or exhausting the fixed kernel heap). Note that `-m` increases guest RAM for programs and files, not the fixed kernel heap. By contrast, a user page fault that hits the RAM limit kills only that process (like `SIGKILL`, logging the reason)—though if that process is PID 1, the run ends. A shared-mapping fault that cannot allocate a page delivers `SIGBUS`.
2. **Global deadlock**, where every thread is blocked indefinitely with no pending external wakeups.

### Linux compatibility

Picobox implements syscalls, flags, and error cases driven by real agent workloads rather than compatibility test suites (such as LTP). Unsupported features return Linux error codes (`ENOSYS`, `EINVAL`) or are ignored when safe, logging once via `hypercall::missing` (visible with `pbox run --console`).

Programs can expect:

- **Single filesystem, no mounts:** `mount` returns `ENOSYS`; `/dev` and `/proc` are kernel-provided ([files.md](files.md)).
- **Minimal `/sys`:** only CPU list files exist.
- **Pseudo-terminals:** sufficient for `tmux` and `ssh`, without canonical mode or sessions ([files.md](files.md)).
- **Single user:** UIDs/GIDs and permission bits are stored and reported, but only execute bits are enforced.
- **Single vCPU** and **cooperative scheduling:** a thread spinning without syscalls must be stopped from outside, and incoming `pbox exec` commands wait for it ([processes.md](processes.md)).
- **Signals:** implemented as needed by real workloads ([processes.md](processes.md)).

### Security and isolation boundaries

- **Secrets are journaled.** Journals record all commands, `exec -e` environment variables (including API keys), and network responses.
- **Unfiltered host network egress.** The VMM dials guest-requested addresses directly on host sockets as `pbox`'s user. The guest can reach the internet, host non-loopback services (such as Docker's `172.17.0.1` bridge or the LAN), and cloud metadata (`169.254.169.254`), just like an unfirewalled Docker container. Guest `127.0.0.1` stays inside the guest kernel, though a compromised guest kernel could still request host loopback from the VMM. When running untrusted code, restrict egress with a network namespace or host firewall rules.
- **Unconfined VMM.** The VMM has no seccomp filter or jail and runs with all privileges of `pbox`'s user. Confine that user on the host when running untrusted workloads.
- **Forged command output.** A background process left behind by an earlier command and still holding stdout can write into a later command's output. Exit codes cannot be forged: Picobox's init sends them out of band over `CONTROL`, which no other process can open ([environments.md](environments.md)).
