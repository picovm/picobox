# Worldline

A tiny KVM VMM and guest kernel, aiming to be a small, deterministic,
forkable environment for the programs AI agents run.

## Vision

Agents need to run programs, usually from OCI images, not a whole OS. We run
those programs in a micro-VM without booting Linux: our own small guest
kernel implements the Linux syscall interface, so they run unmodified.

Priorities, in order:

1. **Determinism.** The system state is a function of the image and the
   inputs (the agent's commands, network responses). Every environment
   records its inputs in a journal, uploaded to S3, so anyone can replay it
   later. A journal is far smaller than a checkpoint. This serves debugging
   and RL training.
2. **Cheap fork.** Branch an environment copy-on-write, for search,
   best-of-N, and RL.
3. **Small attack surface.** Agents run untrusted code; the VMM exposes a
   few narrow interfaces and no emulated hardware.

Also required: OCI compatibility, network access, threads and processes,
little memory, fast startup.

## Design

- **The work goes into the kernel, not the VMM.** Others (Firecracker, Kata
  Containers, libkrun) build a VMM and boot Linux. Owning the kernel makes
  the priorities natural: we decide scheduling, time, and randomness; fork
  knows which memory to copy. Only what crosses the VMM boundary is
  logged, never the guest's own syscalls (unlike Arnold or rr), and it is
  logged as answers ("this `recv` got these bytes"), not as device-level
  interrupts and DMA (unlike ReVirt). Getting the same below Linux, as
  Antithesis does, takes interrupts at exact instruction counts and
  deterministic devices.
- **The VMM is the security boundary, not the guest kernel.** The guest
  kernel trusts the program: it has its own page tables but doesn't
  check syscall pointers, and the program could take over the kernel.
  That costs nothing in safety (the guest has nothing to protect from
  itself), but a program that took over the kernel could also break
  determinism (e.g. read the real time stamp counter).
- **One narrow boundary.** Everything from outside crosses one VMM
  interface, which is both the whole attack surface and the record/replay
  boundary. The network goes through it at the socket level, so there is no
  TCP/IP stack in the guest and no emulated network card.
- **The journal records answers, not requests.** Replay makes the guest ask
  the same questions in the same order, so replay needs only the VMM's
  answers in order (a command, the bytes a `recv` got, whether a poll found
  data), after a header naming the image and command. No timestamps;
  asynchronous arrival becomes "the Nth poll returned data". (Today's
  journal also keeps the requests and outputs, to check a replay. Planned:
  kernel and VMM versions and a random seed in the header; large data,
  downloads and image layers, in content-addressed storage referenced by
  hash, so rollouts fetching the same packages store them once.)
- **State = F(image, kernel and VMM, journal).** All three are pinned.
  The journal also records the outputs, which replay doesn't need but
  checks, so a diverging replay stops at its first differing output.
  Checkpoints are a disposable cache: restore from the nearest one and
  replay the rest. The journal stays the source of truth.
- **The file system is disposable memory.** Its state derives from the
  inputs, so it is never persisted: no block device, no crash consistency,
  `fsync` is a no-op. An OCI image is imported once, offline, into a
  read-only content-addressed format, mapped read-only and shared between
  VMs; each VM's writes live in its own memory, so copy-on-write fork covers
  the file system too. Large writes need not fit in RAM: the host can swap
  or compress guest memory. Results leave through the output channel, and
  there are no writable host mounts (a workspace arrives in the image or as
  input). Deterministic details: `readdir` order, inode numbers, and file
  times from the virtual clock.
- **Cooperative scheduling.** One vCPU; threads switch only at syscalls,
  which are deterministic points, so no instruction counting (PMU) is
  needed. Time is virtual, and sleeping takes no real time.

## Status

How it works in detail: `docs/design.md`.


- `crates/vmm`: maps a file system image read-only into the guest,
  copies the kernel and the command into guest RAM, and runs one vCPU.
  Its only devices are five MMIO registers: console, log, stdin, network,
  exit.
  The kernel is embedded in it.
- `crates/wl`: the `wl` command: pulling images (skopeo) and flattening
  them into our format, running them, live environments (`run -d`,
  `exec`), and journals and replay.
- `crates/image`: our read-only image format, written by the importer on
  the host and read in place by the kernel.
- `crates/kernel`: `no_std` Rust, the Linux syscalls programs need:
  processes and threads, a writable in-memory file system over the
  image, virtual memory, virtual time, sockets through the VMM. How it
  works: `docs/design.md`.
- `crates/abi`: the memory map and MMIO registers, shared by both sides.
- `eval/`: measuring the system against references (native, crun,
  gVisor, podman). Its tests run our static `no_std` test programs
  (`eval/guest-tests`) in the VM twice (the runs must match) and natively
  (must match the VM), and commands from real images (`containers.json`)
  against podman; the benchmark harness measures times and guest
  instructions against the references and another commit.
  `swebench/` runs SWE-bench Verified tasks' tests under podman and
  under `wl` and compares (Python, uv).

Development is on x86-64; the arm64 code is kept as a second backend. On
the earlier arm64 host (KVM nested in an Apple Silicon VM), a syscall
handled in the guest cost about 33 ns and a VM exit about 31 µs.

## Build and test

```sh
./setup.sh                 # gcc, skopeo, podman, rustup, the pinned toolchain and targets
./test.sh                  # everything that must pass before a push
./wl.sh run <image> [cmd]  # build wl if needed and run the image in a fresh VM
the benchmark harness [-- <commit>]  # times and guest instructions vs. native, crun, gVisor, podman (and a commit)
```

For example (images are pulled into `data/` on first use; `wl run` takes
the same arguments as `docker run`):

```sh
./wl.sh run busybox:musl sh -c 'echo hello | tr a-z A-Z'      # HELLO
./wl.sh run ubuntu:24.04 bash -c 'for i in 1 2 3; do echo $((i * i)); done'
./wl.sh run python:3-slim python3 -c 'import sqlite3; print(sqlite3.sqlite_version)'

# Time is virtual: an hour's sleep returns at once, and every run starts
# at the same moment.
./wl.sh run python:3-slim python3 -c 'import time; time.sleep(3600); print("done")'
./wl.sh run busybox:musl date                                 # Thu Jan  1 00:00:00 UTC 2026

# So runs are reproducible: this prints the same commit hash every time
# (under docker it changes, with the clock).
./wl.sh run --entrypoint sh alpine/git:latest -c 'cd /tmp && git init -q r && cd r &&
  echo hi > f && git add f && git -c user.name=me -c user.email=me@x commit -qm first &&
  git log --oneline'

# With -i the program reads our stdin; --record keeps a journal of the run,
# which replays without it, checking the output is the same.
echo 'print(6 * 7)' | ./wl.sh run -i --record j.wl python:3-slim python3   # 42
./wl.sh replay j.wl                                           # 42 again

# Its sockets are ours (the internet, not the host's own or private
# addresses). A recorded run replays offline.
./wl.sh run --record f.wl python:3-slim pip install six
./wl.sh replay f.wl

# A live environment, as docker run -d and docker exec, which agent
# harnesses drive: each command sees what the last left.
id=$(./wl.sh run -d python:3-slim)
./wl.sh exec -w /tmp $id sh -c 'echo hi > f'
./wl.sh exec -w /tmp $id cat f                                # hi
# A copy-on-write copy of it, in under a millisecond: the two go on apart.
copy=$(./wl.sh fork $id)
./wl.sh exec -w /tmp $copy sh -c 'echo bye > f'
./wl.sh exec -w /tmp $id cat f                                # hi
./wl.sh stop $id; ./wl.sh stop $copy

./wl.sh pull busybox:musl                                     # refresh a tag; prints the digest
```

With `WL_LOG=1`, the kernel's messages go to stderr, among them each
syscall it doesn't implement (`unimplemented syscall N`); most programs
carry on without them.

`data/oci/` is one OCI layout holding every pulled image (compressed, the
source of truth); `data/images/<digest>` is each flattened for the
kernel (a cache; delete it to rebuild).

The kernel and guest programs build for bare-metal targets. The VMM
depends on them as artifact dependencies (nightly `bindeps`), so cargo
builds each for its own target and the VMM embeds the kernel.

## Risks

- **Compatibility is the hard part.** OCI programs need glibc and `ld.so`,
  `fork`/`execve`, threads, files, and signals. gVisor took years to cover
  about 250 syscalls; library OSes and unikernels (OSv, Unikraft, Nabla)
  stalled on Linux's long tail. The bet: agent workloads use a measurable
  slice. Implement syscalls in order of observed use, and fail loudly on
  the rest.
- **Processes need their own address spaces,** so the kernel must manage
  page tables. (On arm64 the prototype ran with the MMU off, where all
  memory is Device memory: unaligned accesses fault and atomics are
  unreliable. x86-64 long mode always has paging on.)
- **Cooperative scheduling has limits.** A thread spin-waiting purely in
  user space hangs; detect that with a real-time watchdog and fail loudly.
  There is no parallelism within one environment.
- **Replay time grows with history.** Replaying a 10-minute `pip install`
  takes 10 minutes; checkpoints cached by state ID (see Design) bound this.
- **Journals hold secrets.** API keys the agent typed, tokens in HTTP
  responses, private code: a journal anyone can replay exposes all of it.
  Redacting data breaks replay. Undecided; one option is to store secrets
  like large blobs, by reference, in an access-controlled vault: only
  those with access can replay fully, and deleting a secret revokes it.
- **Replaying later needs everything pinned:** the image by digest and
  mirrored (registries delete old layers), and old kernel and VMM builds
  kept or reproducible.
- **Hidden nondeterminism must become input:** CPU features (glibc chooses
  code by them, so pin the ID registers), and the kernel and VMM version.
  Some can't be closed: RDRAND and RDSEED are hidden from CPUID, but only
  Intel's KVM can then trap them; on AMD a program that ignores CPUID
  still gets hardware randomness.
- **Fork versus the network.** Open connections can't be duplicated; fork
  needs defined semantics.
- **Architecture.** Most agent images are `linux/amd64`; the prototype
  started on arm64 and is moving to x86-64 (arm64 kept as a second backend).
- **Startup alone is a weak argument.** Firecracker restores a snapshot in
  milliseconds. Determinism, fork, and density are the stronger case.

## Open questions

- Which images and commands are the first target?
- What happens to open connections on fork?
- How do journals handle secrets?

## Milestones

1. Port to x86-64, with paging on and an identity map.
2. A static musl program, e.g. busybox `echo`.
3. An in-memory file system: OCI layers shared read-only, private writes.
4. A dynamically linked glibc program.
5. `fork`, `execve`, and pipes, so `bash -c` works.
6. `python3 -c "print(1)"` from a stock image.
7. Socket-level networking through the VMM, recorded.
8. Record a journal, and replay an environment from it.
9. Copy-on-write fork.
