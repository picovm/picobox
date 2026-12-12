# Picobox

Picobox runs AI agents' environments as deterministic state machines:
an environment's state depends only on where it started and what it
took in from outside (commands, network data, the host's time).
Picobox is a picoVM for unmodified container images: a tiny VM with no
virtual devices, whose guest kernel and VMM are designed together. All
of an environment's state is guest memory, so it can be snapshotted
and branched while it runs, checkpointed to a file and restored, and
recorded and replayed exactly. An environment cold-starts in 1.58 ms,
idles in about 1 MB of memory, and branches while running in
2.3-3.4 ms.

![An Xfce desktop running in one Picobox environment: Chrome, GIMP, a file manager and LibreOffice Writer, and a terminal showing that the kernel is Picobox's](docs/desktop.png)

*Unmodified desktop programs on Picobox's own kernel: `uname` names
Picobox, process 1 is its init, and `/dev` is empty because the VM has
no devices.*

## Why

- **Lightweight.** An environment cold-starts in 1.58 ms, and agent
  benchmark tasks run 1.34 times as fast as under Kata Containers with
  Firecracker (the median). An idle environment holds 0.99 MB of host
  memory: 32,100 fit in 32 GB, 178 times as many as Kata Containers
  with Firecracker.
- **Branchable.** `pbox branch` copies a running environment, its
  processes and files, in 2.3-3.4 ms (64 MB to 2 GB of RAM), for
  rollouts or search from a shared setup.
- **Reproducible.** Time, randomness and scheduling belong to the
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

Picobox needs an x86-64 host with KVM, running Linux 6.8 or newer.
`./setup.sh` prepares such a host. It is written for Ubuntu, and it uses
sudo for the steps that change the system. It does two things:

- It installs the build tools: gcc, python3-venv (for installing the
  Python module, below), rustup, and the Rust toolchain the repository
  pins. With `--dev`, it also installs Kani and cargo-fuzz, which the
  proofs and the fuzzer need.
- It lets you use KVM and sets two kernel settings, each only if the
  host doesn't allow it already. A udev rule
  (`/etc/udev/rules.d/60-picobox-kvm.rules`) gives you `/dev/kvm`. Two
  sysctl files (`/etc/sysctl.d/60-picobox-<name>.conf`) set
  `perf_event_paranoid` to 1, so that Picobox can count the guest's
  instructions, and `ping_group_range` to your group, so that
  `ping` works in a guest.

Picobox keeps images, and the records of live environments, in
`$XDG_DATA_HOME/picobox` (`~/.local/share/picobox` if it is unset).

```sh
./setup.sh                                 # once (sudo)
cargo install --locked --path picobox-host # installs pbox
pbox run python:3-slim python3 -c 'print("hello")'
```

`pbox` takes `docker run`'s common arguments, and images come from
Docker Hub or any registry.

## Example

A live environment, a branch of it, a deterministic run, and a run
recorded and replayed:

```sh
env=$(pbox run -d python:3-slim)                  # a live environment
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

env = picobox.run("python:3-slim")           # up until stopped
env.exec(["pip", "install", "requests"])     # set up once
env.write("/app/main.py", b"import requests\nprint(requests.__version__)\n")
branches = env.branches(64)                  # 64 running branches of that state
results = [b.exec(["python3", "/app/main.py"]) for b in branches]
for b in branches:
    b.stop()
env.stop()
```

Install the module into a virtual environment with
`python3 -m venv .venv && .venv/bin/pip install ./picobox-py` (pip builds
it with maturin). The module uses CPython's stable ABI (abi3), so one
wheel works with Python 3.9 or newer.
[docs/running.md](docs/running.md#python-picobox-py) lists every call.
From Rust, the entry points are `picobox_host::env`'s `Env` and `Snapshot`.

## What runs

Language runtimes and their package managers (Python, Node, Go, Rust,
Java, C), databases, headless Chrome, desktop programs (Xfce, Firefox,
GIMP, LibreOffice), and Windows programs under Wine. A desktop's
display is a VNC server in the guest, at the environment's address on
the host. A VNC client reaches it through an ssh tunnel
(`ssh -L 5900:<its address>:5900`,
[docs/running.md](docs/running.md#seeing-a-gui-program)). Each
change is checked against a list of images and commands, compared with
the output docker gives ([tests/images](tests/images/images.json)).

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

## Concepts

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

## Documents

Start with the design; each other document describes one part, and
names its code.

| Document | What it covers |
|---|---|
| [design.md](docs/design.md) | the design: the problem, the ideas, what Picobox is for, and its limits |
| [running.md](docs/running.md) | using it: `pbox`, the Python module, tracing a run's system calls, files in and out, `pbox build`, a GUI program |
| [environments.md](docs/environments.md) | live environments: their server and init, branch, snapshot, checkpoint and restore, and replay to a step |
| [journals.md](docs/journals.md) | recording a run and replaying it |
| [images.md](docs/images.md) | pulling images, converting their layers, and Picobox's image format |
| [vmm.md](docs/vmm.md) | the VMM: the seven hypercalls, the memory map, boot, and its checks |
| [kernel.md](docs/kernel.md) | the kernel: how system calls are answered, and starting programs |
| [memory.md](docs/memory.md) | frames, the kernel's heap, address spaces, page faults, copy-on-write |
| [processes.md](docs/processes.md) | threads, scheduling at system calls, blocking, signals |
| [files.md](docs/files.md) | the file tree over the image, file descriptors, pipes, polling |
| [time.md](docs/time.md) | virtual time, real time from the network, and randomness |
| [network.md](docs/network.md) | sockets through the VMM, loopback, the host's addresses, DNS |

## Testing

The tests are in tiers, which `./test.sh` runs (its header lists them):

- `./test.sh` runs the unit tier: the tests beside the code, and the
  repository's own checks.
- `./test.sh <tier>` runs one tier.
- `./test.sh all` runs every tier but four long ones: the proofs, the
  two fuzzers (the VMM's, and Trinity on the kernel), and the stress-ng
  run.

Most tiers are a directory of `tests/`, built as one test binary, except
where a test needs a process of its own (`tests/Cargo.toml` says which).
The tiers that run guests (all but lint, the proofs and the VMM's
fuzzer; the unit tier too) need KVM. The tests pull images on first use
into a store of their own,
`${XDG_DATA_HOME:-~/.local/share}/picobox-test-store`; the images tier's
images take several GB. The Python module's tests need Python 3.9 or
newer.

## License

Apache-2.0.
