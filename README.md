# Worldline

Run container images in a tiny, deterministic, forkable VM, built for the
programs AI agents run.

`wl run` takes an OCI image (anything `docker run` takes) and runs it in a
micro-VM with our own small kernel instead of Linux. Programs run
unmodified: busybox, Debian and Ubuntu tools, Python and pip, Node, Go,
gcc, git, and SWE-bench's task images. What makes it different from a
container:

- **Deterministic.** Time, randomness, and scheduling are the kernel's, so
  the same image and inputs give the same output, every run.
- **Recordable.** A run's inputs (stdin, network answers) go in a journal
  that replays offline and checks every output.
- **Forkable.** A live environment copies itself, copy-on-write, in under
  a millisecond.
- **Small.** One vCPU, no emulated devices, and a VMM whose whole interface
  is five registers.

It is a research prototype: x86-64 Linux with KVM, and only the syscalls
real programs have needed so far.

## Quick start

```sh
./setup.sh                                   # gcc, skopeo, podman, rustup and the pinned toolchain; opens /dev/kvm
./wl.sh run busybox:musl echo hello          # builds wl, pulls the image, runs it: hello
```

`./wl.sh` builds and runs `wl` from the repository root. Images are pulled
into `data/` on first use.

## Examples

### Run images, as `docker run` does

```sh
./wl.sh run busybox:musl sh -c 'echo hello | tr a-z A-Z'          # HELLO
./wl.sh run ubuntu:24.04 bash -c 'for i in 1 2 3; do echo $((i * i)); done'
./wl.sh run python:3-slim python3 -c 'import sqlite3; print(sqlite3.sqlite_version)'
echo 'print(6 * 7)' | ./wl.sh run -i python:3-slim python3       # 42 (-i: our stdin)
./wl.sh run --entrypoint sh alpine/git:latest -c 'git --version'
```

### The same every time

Run any of these twice: under docker the output changes every time, here
it never does. Randomness, time, and scheduling are the kernel's, so even
what programs mean to be random repeats.

```sh
# Random numbers and UUIDs:
./wl.sh run python:3-slim python3 -c 'import random, uuid; print(random.random(), uuid.uuid4())'

# Things nobody chose to randomize: set order (hash seeds), memory
# addresses (ASLR), bash's $RANDOM, /dev/urandom, temporary file names:
./wl.sh run python:3-slim python3 -c 'print({"apple", "banana", "cherry"}, id(object()))'
./wl.sh run python:3-slim bash -c 'echo $RANDOM $(head -c4 /dev/urandom | od -An -tx1)'
./wl.sh run busybox:musl sh -c 'seq 5 | shuf | tr "\n" " "; mktemp'

# How threads interleave (here the first runs to the end: threads switch
# only at syscalls; under docker, a different order every run):
./wl.sh run python:3-slim python3 -c 'import threading
o = []
f = lambda c: [o.append(c) for _ in range(10**6)]
t = [threading.Thread(target=f, args=(c,)) for c in "ab"]
[x.start() for x in t]; [x.join() for x in t]
print("switches:", sum(a != b for a, b in zip(o, o[1:])))'

# Time is virtual: every run starts at the same moment, and sleeping
# takes no real time.
./wl.sh run busybox:musl date                                     # Thu Jan  1 00:00:00 UTC 2026
./wl.sh run python:3-slim python3 -c 'import time; time.sleep(3600); print("an hour later")'

# So whole programs repeat: the same git commit hash every run (under
# docker it changes with the clock):
./wl.sh run --entrypoint sh alpine/git:latest -c 'cd /tmp && git init -q r && cd r &&
  echo hi > f && git add f && git -c user.name=me -c user.email=me@x commit -qm first &&
  git log --oneline'
```

### Record and replay

`--record` keeps a journal of the run: its inputs and outputs. `wl replay`
runs it again from the journal alone and stops at the first output that
differs.

```sh
echo 'print(6 * 7)' | ./wl.sh run -i --record j.wl python:3-slim python3   # 42
./wl.sh replay j.wl                                               # 42 again, without our stdin
```

### The network

As in a container, a program has the network: its sockets are host
sockets that reach the internet, but not the host's own or private
addresses, and its localhost is its own. A recorded run replays offline.

```sh
./wl.sh run --record pip.wl python:3-slim pip install six
./wl.sh replay pip.wl                                             # the same, offline
```

### Live environments and fork

As `docker run -d` and `docker exec`: start an environment and run
commands in it, each seeing what the last left. Fork it, and the copy goes
its own way.

```sh
id=$(./wl.sh run -d python:3-slim)            # start one; prints its id
./wl.sh exec $id sh -c 'echo hi > /tmp/note'
./wl.sh exec $id cat /tmp/note                # hi: still there

copy=$(./wl.sh fork $id)                      # copy it, in under a millisecond
./wl.sh exec $copy sh -c 'echo bye > /tmp/note'
./wl.sh exec $id cat /tmp/note                # hi: the original is unchanged
./wl.sh exec $copy cat /tmp/note              # bye

./wl.sh stop $id; ./wl.sh stop $copy
```

### From agent harnesses

`wl` takes docker's arguments for these commands, so harnesses that drive
docker's command line can drive it instead: mini-swe-agent's calls
(`run -d --name n -w dir --rm image sleep 2h`, `exec -w dir -e K=V id
bash -c cmd`, `stop`) work as they are. A SWE-bench Verified task's tests,
in one go with `wl run`, then as a harness runs them, one command at a time
in an environment that stays (an agent's commands come minutes apart, each
seeing what the last changed, and `wl fork` can copy the environment
between them):

```sh
img=swebench/sweb.eval.x86_64.astropy_1776_astropy-12907:latest
./wl.sh run -w /testbed $img bash -c \
  'source /root/.bashrc && pytest -q -p no:cacheprovider astropy/modeling/tests/test_separable.py | tail -1'   # 11 passed

id=$(./wl.sh run -d -w /testbed $img)
./wl.sh exec -e BASH_ENV=/root/.bashrc $id bash -c \
  'pytest -q -p no:cacheprovider astropy/modeling/tests/test_separable.py | tail -1'   # 11 passed
./wl.sh stop $id
```

## Commands

| Command | What it does |
|---|---|
| `wl run [options] <image> [args]...` | Run an image in a fresh VM, as `docker run` does, and exit with its exit code. |
| `wl run -d [options] <image> [args]...` | Start a live environment in the background and print its id. |
| `wl exec [-w dir] [-e K=V]... <id> <cmd>...` | Run a command in an environment: its output (stderr merged), then its exit code. |
| `wl fork <id>` | Copy an environment, copy-on-write, and print the copy's id. |
| `wl stop <id>`, `wl rm -f <id>` | End an environment. |
| `wl replay <file>` | Rerun a recorded run from its journal, offline, checking every output. |
| `wl pull <image>` | Fetch an image (or refresh a tag) and print its digest. |

Options of `wl run`: `-i` (our stdin), `-d`, `--name <id>`, `-w <dir>`,
`--entrypoint <cmd>`, `--record <file>`, `--rm`
(accepted; an environment leaves nothing behind).

`WL_LOG=1` shows the kernel's messages, among them each syscall it doesn't
implement (`unimplemented syscall N`); most programs carry on without one.

## Limits, for now

- x86-64 Linux hosts with KVM; amd64 images.
- One vCPU per VM, so programs don't run in parallel.
- Not all of Linux: no signal delivery yet, no servers reachable from
  outside the VM, no `/proc` beyond `/proc/self/exe`; unknown syscalls
  return `ENOSYS`.
- An environment runs one command at a time; between commands, nothing in
  it runs.

## How it works

- **The work goes into the kernel, not the VMM.** Others (Firecracker, Kata
  Containers, libkrun) build a VMM and boot Linux. Owning the kernel makes
  determinism natural: we decide scheduling, time, and randomness, and
  fork knows which memory to copy.
- **The VMM is the security boundary, not the guest kernel.** The kernel
  trusts the program; the VMM checks everything that crosses to the host.
- **One narrow boundary.** Output, stdin, and the network cross five MMIO
  registers. The network crosses at the socket level: no TCP/IP stack in
  the guest and no emulated network card. That boundary is also what the
  journal records: the answers that came in, not the guest's syscalls.
- **The file system is memory.** An image is flattened once into a
  read-only format the guest maps in place, shared between VMs; writes
  live in the VM's memory, so fork covers files too.
- **Cooperative scheduling and virtual time.** Threads switch only at
  syscalls, which are deterministic points; time advances as the program
  reads it and jumps when everything waits.

`docs/design.md` has the details.

## The repository

- `crates/vmm`: the VMM, the whole boundary between guest and host; the
  kernel is embedded in it.
- `crates/kernel`: the guest kernel, `no_std` Rust: the Linux syscalls
  programs need.
- `crates/wl`: the `wl` command: images, runs, live environments,
  journals.
- `crates/image`: our read-only image format, written on the host, read in
  place by the kernel.
- `crates/abi`: the memory map and registers, shared by VMM and kernel.
- `eval/`: measuring it: test programs run in the VM and natively, commands
  from real images checked against podman (`containers.json`), the
  benchmark (run after `eval/setup.sh`:
  against native, crun, gVisor, and podman, in `src/backends.rs`), and
  SWE-bench parity against podman and gVisor (`eval/swebench`).

`./test.sh` runs everything that must pass before a push; the repository's rules and
the task list say how to work here and what is next.

## Risks and open questions

- **Compatibility is the hard part.** gVisor took years to cover about 250
  syscalls; library OSes stalled on Linux's long tail. The bet: agent
  workloads use a measurable slice, so syscalls come in order of use.
- **Cooperative scheduling has limits.** A thread spinning purely in user
  space hangs the VM.
- **Replay time grows with history;** checkpoints would bound it.
- **Journals hold secrets** (API keys, tokens, private code), and redacting
  breaks replay. Undecided.
- **Replaying later needs everything pinned:** the image by digest and
  mirrored, the kernel and VMM build, and CPU features (glibc picks code by
  them).
- **Fork versus the network:** open connections stay with the parent; what
  a copy should see is open.
