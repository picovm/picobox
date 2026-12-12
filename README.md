# kvm

A minimal arm64 KVM VMM with its own tiny guest kernel, aiming to become a
small, fast, deterministic environment for the programs AI agents run.

## Vision

Agents mostly need to *run programs*, not to have a whole operating system.
Their workloads usually come as OCI container images. The idea: run the
programs from an OCI image in a micro-VM, without booting Linux. Our own
small guest kernel emulates the Linux kernel's syscall interface, so
programs run unmodified.

What it should be good at, in order:

1. **Determinism.** The whole system state is a function of the image and the
   inputs: the agent's commands and everything else from outside, such as
   network responses. To restore an environment, replay its inputs; there is
   no need to persist checkpoints.
2. **Cheap fork.** An agent exploring several actions from one state (search,
   best-of-N, RL) forks the environment, sharing memory copy-on-write.
3. **A small attack surface.** Agents run untrusted, LLM-written code. The
   VMM exposes only a few narrow interfaces to the guest, and no emulated
   hardware.

Determinism serves debugging (replay a failure exactly) and RL training
(reproducible rollouts, and forking from any state). Also required:
compatibility with OCI images, network access, multiple threads and
processes, few resources per environment, and fast startup.

One design idea ties these together: everything from outside the guest,
including the network, crosses a single narrow VMM interface. That interface
is both the whole attack surface and the record/replay boundary. Networking
goes through it at the socket level (`connect`, `send`, `recv` forwarded to
the VMM), so the guest needs no TCP/IP stack and the VMM emulates no network
card; it can also enforce an allowlist.

## Why build the OS, not the VMM

Projects that run OCI images in micro-VMs (Firecracker, Kata Containers,
libkrun, Cloud Hypervisor) innovate in the VMM and boot a stock Linux guest.
We do the opposite: the VMM stays trivial, and the work goes into the guest
kernel. Owning the kernel makes the three priorities natural:

- Determinism by construction: our kernel decides scheduling, time, and
  randomness. Time is virtual from the start (no trapping of counter reads),
  and threads can usually switch deterministically at syscalls and futex
  waits. Making Linux deterministic from below instead means timer
  interrupts at exact instruction counts and deterministic devices.
- Fork knows what to copy: the kernel knows which memory is in use and which
  process it belongs to, where a hypervisor must copy-on-write everything,
  including Linux's page cache and the virtual disk.
- Inputs are logged at the syscall level ("`recv` returned these bytes"),
  which is compact, instead of as device-level packets and interrupts.
- The VMM has almost nothing in it to attack.

This is not unexplored ground, though, and the projects that tried it are
the cautionary tale. gVisor's Sentry is a Linux-compatible kernel (its KVM
platform runs it inside a VM); Unikraft runs unmodified Linux ELF binaries;
OSv, Nabla, and Asterinas are further examples. Most projects choose VMM +
Linux because compatibility is the hard part, and library OSes and
unikernels have repeatedly stalled on the long tail of Linux behavior. The
bet here: agent workloads use a narrower, measurable slice of Linux, and
determinism and cheap fork are worth the compatibility cost.

## Status

What works today:

- `vmm/`: a VMM (Rust, `kvm-ioctls`) that copies a kernel and one program
  into guest RAM and runs one vCPU. Its only devices are three MMIO
  registers: console, exit, and kernel panic.
- `kernel/`: a `no_std` Rust kernel that loads a static Linux ELF, runs it at
  EL0 with the MMU off, and implements `write` and `exit`. Other syscalls
  return `-ENOSYS`. EL0 cannot read the timer, which keeps it deterministic.
- `tests/`: test programs, static `no_std` Linux executables. Each runs twice
  in the VM (the runs must match) and natively (must match the VM).

Measured on an Apple Silicon Linux VM, with KVM running nested: a syscall
handled inside the guest costs about 33 ns; a VM exit costs about 31 µs.

## Build and test

```sh
./setup.sh   # clang, lld, make, Rust with the two bare-metal targets
make test    # build the kernel and test programs, then cargo test
make run     # run the hello world test program in the VM
```

## Critique and risks

The vision is plausible, but these points decide whether it holds up.

1. **Emulating the Linux kernel is a very large job.** Programs in OCI
   images are dynamically linked against glibc (whose startup alone uses a
   dozen syscalls), run under `bash` (`fork`/`execve`/pipes for every
   command), and use threads, files, signals, and `/proc`. gVisor has spent
   years on roughly 250 syscalls and still has compatibility gaps. To keep
   this tractable: trace which syscalls the target images actually use,
   implement them by frequency, and make unimplemented ones fail loudly.

2. **The MMU has to be turned on.** With the MMU off, all memory is Device
   memory: unaligned accesses fault (glibc's `memcpy` does them) and atomics
   are unreliable. Separate processes also need separate address spaces.

3. **Threads without preemption.** Threads and processes are required, and
   the plan is cooperative scheduling: one vCPU, and the kernel switches
   threads only at syscalls, which are deterministic points. That needs no
   PMU (this host has none: `KVM_CAP_ARM_PMU_V3` is 0) and works for
   programs that wait through the kernel, which well-behaved ones do (glibc
   mutexes and condition variables use `futex`; spinners call
   `sched_yield`). Consequences:
   - A thread that spin-waits purely in user space (`pthread_spin_lock`, a
     JIT loop without safepoints) hangs, because the thread it waits for
     never runs again. The VMM should detect this with a real-time
     watchdog (no syscall for, say, a second) and fail loudly. The watchdog
     only decides whether to fail, so it cannot break determinism.
   - No parallelism inside one environment: `make -j8` runs at single-core
     speed. Throughput comes from running many environments at once.
   - Virtual time must be defined, e.g. each syscall advances the clock a
     fixed step and sleeping jumps it forward. Sleeps then take no real
     time, but long pure computation looks instantaneous to the program.
   - On arm64, a store-exclusive (`stxr`) can fail spuriously, e.g. after a
     VM exit. That changes instruction counts but not results, so it only
     matters if we ever add instruction-count preemption.

4. **Replay time grows with history.** Restoring an environment after a
   10-minute `pip install` means re-running 10 minutes of work. Record/replay
   systems such as rr add occasional checkpoints for this reason; we will
   probably need them too, as a cache rather than the source of truth.

5. **Every source of nondeterminism has to become an input**, including some
   easy to miss: time, randomness, network responses, the CPU's features
   (glibc picks e.g. its `memcpy` by CPU feature, so the ID registers must be
   pinned), and the exact kernel and VMM version (a log only replays on the
   same version).

6. **Architecture.** Most agent images (SWE-bench's, for example) are
   `linux/amd64`, but this is arm64-only. Supporting x86 means a second
   kernel port, and x86's 64-bit mode requires page tables.

7. **Network versus determinism and fork.** Server responses differ between
   runs, so the bytes received are recorded as inputs, and a replay reads
   them from the log instead of contacting servers. (TLS still replays: the
   client's randomness comes from our seeded `getrandom`.) Open connections
   cannot be forked, since the server holds only one; fork needs defined
   semantics, e.g. connections close in the child, or fork only when none
   are open.

8. **Is startup really the bottleneck?** An agent waits seconds for each LLM
   call, and Firecracker restores a Linux snapshot in milliseconds. The
   stronger arguments are density (thousands of environments sharing an
   image's files read-only, which our design makes easy) and determinism.

9. **The alternative: keep Linux, make the hypervisor deterministic.**
   Antithesis runs real Linux and containers under a deterministic
   hypervisor (one vCPU, deterministic devices, timer interrupts by
   instruction count). That gives full OCI compatibility and moves all the
   difficulty into the VMM, at the cost of memory and startup. We chose
   against it: determinism and fork are expensive to retrofit below an OS
   and natural inside one (see "Why build the OS"), so we accept the
   compatibility work instead. Related projects: gVisor, Kata Containers,
   libkrun, Hyperlight, Firecracker.

## Open questions

- Which architecture do we deploy on: arm64, x86-64, or both?
- How exactly does virtual time advance?
- Which concrete images and commands are the first target?
- What does fork do with open network connections?

## Possible milestones

1. Turn the MMU on with an identity map (RAM as Normal memory, MMIO as
   Device).
2. Run a static musl program, e.g. busybox `echo`.
3. An in-memory file system built from OCI image layers, read-only and
   shared between VMs, with a private writable layer per VM.
4. Run a dynamically linked glibc program (`ld.so`, `mmap`).
5. `fork`/`execve`/pipes, so `bash -c "..."` works.
6. `python3 -c "print(1)"` from a stock image.
7. Socket-level networking through the VMM, with recording.
8. Record the inputs and replay an environment from them.
9. Fork an environment copy-on-write.
