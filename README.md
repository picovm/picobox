# Picobox

A sandbox for AI agents. Picobox runs any container image, unmodified,
in a picoVM: a tiny VM with no virtual devices, whose kernel and VMM are
made for each other. An environment cold-starts in 1.58 ms, idles in
about 1 MB of memory, and branches while running in 2.3-3.4 ms.

![An Xfce desktop running in one Picobox environment: Chrome, GIMP, a file manager and LibreOffice Writer, and a terminal showing that the kernel is Picobox's](docs/desktop.png)

*Unmodified desktop programs on Picobox's own kernel: `uname` names
Picobox, process 1 is its init, and `/dev` is empty because the VM has
no devices.*

## Why

- **Fast.** An environment cold-starts in 1.58 ms, and agent benchmark
  tasks run 1.34 times as fast as under Kata Containers with
  Firecracker (the median).
- **Dense.** An idle environment holds 0.99 MB of host memory: 32,100
  fit in 32 GB, 178 times as many as Kata Containers with Firecracker.
- **Branchable.** `pbox branch` copies a running environment, its
  processes and files, in 2.3-3.4 ms (64 MB to 2 GB of RAM), for
  rollouts or search from a shared setup.
- **Deterministic.** Time, randomness and scheduling belong to the
  kernel, so a run gives the same result every time. A run can be
  recorded and replayed offline, exactly.
- **Compatible.** 98.7% of 1,067 tasks of six agent benchmarks
  (SWE-bench Verified, Aider Polyglot, AppWorld, TUA-Bench,
  Terminal-Bench 2, and OSWorld Apps' ten desktop sessions) pass with
  their reference solutions, leaving out the 24 that fail under docker
  too.

These numbers are from a paper describing Picobox, measured on a
two-socket Xeon Silver 4314.

Citation: to appear.

## Quick start

Picobox needs an x86-64 host running Linux 6.8 or newer, with KVM.
`./setup.sh` prepares the host. It is written for Ubuntu and uses sudo:

- It installs gcc, rustup and the pinned Rust toolchain, uv, and
  Python 3.12 (for the Python binding's tests). `./setup.sh --kani` also
  installs Kani, for the ABI's proofs, and `./setup.sh host` makes only
  the `/dev/kvm` and sysctl settings below.
- It gives `/dev/kvm` to the `kvm` group, with a udev rule, and adds you
  to that group.
- It writes `/etc/sysctl.d/60-picobox.conf`, which sets
  `perf_event_paranoid` to 1, for counting the guest's instructions, and
  opens `ping_group_range` to all groups, for the guest's ping sockets.
- It links `./data` to `~/.local/share/picobox`, where images and live
  environments' records are kept.

```sh
./setup.sh                                 # once (sudo)
cargo install --locked --path picobox-host # installs pbox
pbox run python:3-slim python3 -c 'print("hello")'
```

`pbox` takes `docker run`'s common arguments, and images come from
Docker Hub or any registry.

## In a minute

```sh
env=$(pbox run -d python:3-slim sleep infinity)   # a live environment
pbox exec $env sh -c 'echo original > /tmp/f'
b=$(pbox branch $env)                             # a running branch
pbox exec $b sh -c 'echo changed > /tmp/f'
pbox exec $env cat /tmp/f                         # original
pbox exec $b cat /tmp/f                           # changed
pbox stop $b; pbox stop $env

pbox run python:3-slim python3 -c 'import random; print(random.random())'   # the same number every run

url='https://www.random.org/integers/?num=1&min=1&max=1000000&col=1&base=10&format=plain'
pbox run --journal r.pbox curlimages/curl -s "$url"   # a random number from the internet
pbox replay r.pbox                                    # the same number, offline
```

## From Python

```python
import picobox

env = picobox.run("python:3-slim", ["sleep", "infinity"])
env.exec(["pip", "install", "requests"])     # set up once
branches = env.branches(64)                  # 64 running branches of that state
results = [b.exec(["python3", "-c", "import requests; print(requests.__version__)"])
           for b in branches]
for b in branches:
    b.stop()
env.stop()
```

Build the module with `uv tool run maturin build --release -m picobox-py/Cargo.toml`
and install the wheel it writes to target/wheels. The module uses
CPython's stable ABI (abi3), so one wheel works with Python 3.9 or newer;
its tests run under 3.12. [docs/running.md](docs/running.md#python-picobox-py)
lists every call.

## What runs

Language runtimes and their package managers (Python, Node, Go, Rust,
Java, C), databases, headless Chrome, desktop programs (Xfce, Firefox,
GIMP, LibreOffice), and Windows programs under Wine. A desktop's
display is a VNC server in the guest, at the environment's address on
the host. A VNC client reaches it through an ssh tunnel
(`ssh -L 5900:<its address>:5900`), and a browser through noVNC in the
image ([docs/running.md](docs/running.md#seeing-a-gui-program)). Each
change is checked against a list of images and commands, compared with
the output docker gives ([tests/commands](tests/commands/commands.json), [tests/apps](tests/apps/apps.json)).

## Limits

- x86-64 Linux hosts with KVM only.
- Linux 6.8 or later on the host: it places a large anonymous mapping on
  a 2 MiB boundary, so guest RAM gets whole 2 MiB pages, and a checkpoint
  finds its pages with `PAGEMAP_SCAN`.
- One vCPU per environment. Threads switch at system calls; a thread that
  spins without making one keeps the CPU until it does. CPU time is not
  counted: a program timing its own computation sees it take none.
- Picobox covers the part of the Linux interface that programs were
  found to need, not all of it. Its kernel implements about 165 Linux
  system calls; about 30 more are accepted and do nothing, or refused
  with Linux's error. A missing call fails as an older Linux would, and
  is logged.
- Files an environment writes live in its memory. One user per environment:
  file permissions are kept and reported but not enforced. No inotify.
- The VMM is the isolation boundary. Its decoding of the guest's
  requests is fuzzed and model-checked with Kani ([docs/vmm.md](docs/vmm.md)),
  but it has had no outside audit, and the VMM process itself is not
  confined (no seccomp filter or jail): it runs with its user's rights.
- A guest's network is the host's: it reaches what the host reaches,
  unfiltered, so a host that runs untrusted code firewalls it. A guest's
  listeners are on the host's loopback, where every local user reaches
  them, unless started with `--no-publish`.
- A journal records every input, secrets included (an API key passed
  with `-e`, every network response): keep journals private.
- Replay is checked on one kind of CPU; a journal replayed on another
  (Intel against AMD) is untested.

## Words

- **Environment**: what `pbox run` starts, an image's programs running
  in a picoVM. A live one (`pbox run -d`) takes commands (`pbox exec`)
  until it is stopped.
- **picoVM**: a KVM virtual machine with one vCPU and no virtual
  devices, running Picobox's own kernel. It reaches the host only
  through seven hypercalls to a small VMM made for that kernel.
- **Branch**: a running copy of a live environment, its processes and
  files included, made between two commands (`pbox branch`). The two
  then go on separately.
- **Snapshot**: an environment's state held in memory, not running, to
  branch from later (`pbox snapshot`).
- **Checkpoint**: a snapshot written to a file, which outlives the host
  process and can be restored elsewhere (`pbox checkpoint`, `pbox restore`).
- **Journal**: the record of everything a run took in from outside:
  stdin, network responses, the host's time. Replaying it (`pbox replay`)
  repeats the run exactly, offline.
- **Init layer**: a small layer Picobox adds over every image. It holds
  `/pbox-init`, the init that runs a live environment's commands, and
  the fixed files of `/dev`, `/proc` and `/sys`.

## How it works

Picobox runs its own small kernel, about 7,700 lines of Rust, in a KVM VM
in place of Linux. Everything that crosses to the host (output, input,
network sockets) goes through seven hypercalls to a VMM of about 800
lines. There are no virtual devices. An image is mapped into the VM's
memory in place, so an environment's whole state is guest memory, and a
branch is the host's copy-on-write `fork` of the VMM's process. Because
time is virtual and threads switch only at system calls, a journal of a
run's inputs is enough to replay it.

Line counts here are of code only, in `picobox-kernel/src` and
`picobox-vmm/src`: not blank lines, comments, a file's tests (from
`#[cfg(test)]` on), or Kani's proofs.

[docs/design.md](docs/design.md) has the design, with a document per part.

## Testing

`./test.sh` runs the unit tier: the tests beside the code, and the
repository's own checks. `./test.sh all` runs every tier but host
(which checks the expected outputs against this host's), and
`./test.sh <tier>` runs one; the script's header lists them. Every tier
runs guests, the unit tier too, so each needs KVM. Images are pulled on
first use into the tests' own store, `picobox-test-store` beside
`~/.local/share/picobox`: several GB for the commands and apps tiers. The
Python binding's tests use uv's Python 3.12, which `./setup.sh`
installs.

## License

Apache-2.0.
