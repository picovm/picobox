# Picobox

[![arXiv](https://img.shields.io/badge/arXiv-2612.16603-b31b1b.svg)](https://arxiv.org/abs/2612.16603)

**Deterministic, branchable sandboxes for AI agents.** Read the preprint:
[PicoVMs: Deterministic, Branchable Agent Environments via Kernel–VMM
Co-Design](https://arxiv.org/abs/2612.16603) (arXiv:2612.16603).

Picobox runs each environment in a picoVM: a tiny KVM virtual machine
that runs unmodified container images on Picobox's own guest kernel. The kernel and the VMM are
designed together, around three principles: a **deviceless interface**
(seven hypercalls in place of virtual hardware), **self-contained state**
(everything lives in guest memory) and **deterministic execution**. An
environment is then a deterministic state machine, which can be forked,
rewound and replayed.

**The kernel and VMM together are 8.6k lines of Rust**, with no virtual
devices. The 7.8k-line kernel is the size of a teaching one (xv6's is
5.2k lines, Linux 0.01's 7.1k), yet runs Chrome, VS Code and JupyterLab
from unmodified images; gVisor's kernel, the Sentry, is 19x larger
(148k lines of Go). The 0.8k-line VMM is 63x smaller than Firecracker's
(50k), 130x smaller than Cloud Hypervisor (105k) and 2,000x smaller than
QEMU (1.6M lines of C). Lines of code, tests left out.

**8.6k lines** of kernel and VMM · **1.58 ms** cold start · **~1 MB**
idle · a running 2 GB environment branched in **3.4 ms** · **98.7%** of
1,067 agent tasks passing

- **Deterministic.** The clock is virtual (it starts at the same moment
  and advances with the program's system calls), threads switch only at
  system calls, and randomness comes from a fixed seed, so the same
  inputs give the same world. Recorded with `--journal`, everything from outside
  (commands, network responses, the host's clock) goes into a compact
  journal: a run replays identically, offline, or branches live at any
  of its steps.
- **Lightweight.** A cold start in
  **1.58 ms** (1,126x faster than Kata Containers on Firecracker,
  "Kata-Firecracker" below), about **1 MB** of host memory idle, and
  **178x** as many environments as Kata-Firecracker in 32 GB.
- **Branchable.** A running environment, its processes, files and
  memory, forks copy-on-write in **2.3 ms** with 64 MB of memory dirty,
  **3.4 ms** with 2 GB (**119x** and **314x** faster than
  Kata-Firecracker). A recorded one also checkpoints to a file and
  restores elsewhere.
- **Linux ABI compatible.** About **165** Linux system calls, enough for
  the unmodified container images agents use: run inside Picobox, the
  official solutions of six agent benchmarks' tasks pass their tests
  (below), a median **1.34x** faster than on Kata-Firecracker.
- **Host-coordinated memory.** Guest RAM is the host's demand-zeroed
  memory, so neither boot time nor host memory grows with the RAM
  configured, and the VMM hands emptied pages back to the host
  directly, with no guest involvement.
- **A direct-access container filesystem.** An image's merged metadata
  and file data are mapped read-only into guest memory: shared through
  the host's page cache by every environment of that image, and read
  with no guest page cache and no exit to the VMM. Writes go to an
  in-memory upper layer, so files branch with the processes.

![Picobox's launching and branching, relative to Kata Containers on Firecracker: a cold start of true in 1.58 ms (1,126x), 26k environments launched in 30 s (253x), 32k in 32 GB (178x), and a running environment branched with 64 MB dirty in 2.3 ms (119x) or 2 GB in 3.4 ms (314x)](docs/teaser.png)

*Launching and branching, relative to Kata Containers on Firecracker
(1x; Docker, gVisor, Kata on QEMU and bare Firecracker beside it), on a
two-socket Xeon Silver 4314. Details in the preprint.*

## Getting started

Picobox needs an x86-64 Linux host with KVM, Linux 6.8 or newer.
`./setup.sh` prepares one (written for Ubuntu; sudo for what changes
the system):

```sh
git clone https://github.com/picovm/picobox && cd picobox
./setup.sh                                  # once: build tools and /dev/kvm
cargo install --locked --path picobox-host  # installs pbox
pbox run python:3-slim python3 -c 'print("hello from a picoVM")'
```

`pbox` takes `docker run`'s common arguments, and images come from
Docker Hub or any registry. The rest of it:

| Command | Does |
|---|---|
| `pbox run -d <image>`, `pbox exec <env> <cmd>` | a live environment, and a command in it |
| `pbox branch <env>` | a running copy, processes and files included |
| `pbox snapshot <env>`, `pbox checkpoint`, `pbox restore` | a state held in memory, written to a file, and read back |
| `pbox run --journal <file>`, `pbox replay <file>` | record a run, and replay it offline |
| `pbox branch <journal> --at <index>`, `pbox journal <file>` | a live environment at any step of a recording, and the steps |
| `pbox ps`, `pbox stop <env>` | what is running, and ending it |

What Picobox leaves out, on purpose:

- one vCPU an environment: threads run, but one at a time;
- x86-64 hosts with KVM only, and no GPU;
- no mounts, one file system an environment, and one user;
- servers reachable from the host's loopback only.

Before running untrusted code, read the rest, and what a journal holds:
[design.md's Limits](docs/design.md#limits).

<details>
<summary>What <code>./setup.sh</code> changes</summary>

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
</details>

## A tour

Run the same program twice and get the same world twice: the random
number, the UUID, the clock.

```console
$ pbox run python:3-slim python3 -c 'import random, uuid, time; print(random.random(), uuid.uuid4(), time.time())'
0.6221266793467393 c36273a8-4fb4-4c1e-8654-2fee8504f39e 1796768123.2962532
$ pbox run python:3-slim python3 -c 'import random, uuid, time; print(random.random(), uuid.uuid4(), time.time())'
0.6221266793467393 c36273a8-4fb4-4c1e-8654-2fee8504f39e 1796768123.2962532
```

What comes from outside is recorded, so the internet replays too.
random.org gives a new number to every request; the journal keeps the
one this run saw, in 9.8 KB, and replays it with the network unplugged.

```console
$ url='https://www.random.org/integers/?num=1&min=1&max=1000000&col=1&base=10&format=plain'
$ pbox run --journal r.pbox curlimages/curl -s "$url"
88460
$ pbox run curlimages/curl -s "$url"        # live again: a new number
815362
$ pbox replay r.pbox                        # offline: the recorded one
88460
```

Branch a running environment, processes and files and all, in a few
milliseconds, and let the two go separate ways.

```console
$ env=$(pbox run -d python:3-slim)
$ pbox exec $env sh -c 'echo original > /tmp/f'
$ b=$(pbox branch $env)                     # ~3 ms
$ pbox exec $b sh -c 'echo changed > /tmp/f'
$ pbox exec $env cat /tmp/f; pbox exec $b cat /tmp/f
original
changed
$ pbox stop $env; pbox stop $b
```

Go back to any point of a recorded session, live. Record a session
that overwrites a file twice, saving the journal's index after the
first command (`--index`), then branch the journal there:

```console
$ env=$(pbox run -d --journal notes.pbox python:3-slim)
$ pbox exec --index i1 $env sh -c 'echo "draft 1" > /tmp/notes'
$ pbox exec $env sh -c 'echo "draft 2" > /tmp/notes'
$ pbox stop $env
$ b=$(pbox branch notes.pbox --at $(cat i1))
$ pbox exec $b cat /tmp/notes
draft 1
```

## From Python

```python
import picobox

env = picobox.run("python:3-slim")           # runs until stopped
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

## Runs unmodified images

![One picoVM running an Xfce desktop: VS Code's terminal running hello world in seven languages on Picobox's kernel, Firefox with JupyterLab plotting with numpy and matplotlib, and LibreOffice Calc charting start times](docs/one-picovm.png)

*One picoVM, seen from the host over VNC: an Xfce desktop with VS Code
running hello world in C, C++, Rust, Go, Java, Python and Node.js in its
terminal; Firefox with JupyterLab; and LibreOffice Calc. The terminal's
first lines show that this is not Linux but Picobox's own kernel, and
that `/dev` holds a few fixed files rather than devices.*

Images come from Docker Hub or any registry, as they are:

```console
$ pbox run python:3-slim python3 -V
Python 3.15.3
$ pbox run node:22-slim node -p process.version
v22.24.0
$ pbox run golang:1.23 go version
go version go1.23.12 linux/amd64
$ pbox run keinos/sqlite3 sqlite3 :memory: 'select sqlite_version(), 6*7'
3.55.0|42
$ pbox run jrottenberg/ffmpeg -version | head -1
ffmpeg version 9.1 Copyright (c) 2000-2026 the FFmpeg developers
$ pbox run curlimages/curl -sI https://example.com | head -1
HTTP/2 200
$ pbox run alpine/git clone --depth 1 https://github.com/octocat/Hello-World
Cloning into 'Hello-World'...
$ pbox run --entrypoint google-chrome apify/actor-python-playwright-chrome \
    --headless --no-sandbox --dump-dom https://example.com 2>/dev/null | grep -o '<title>.*</title>'
<title>Example Domain</title>
```

### A desktop

A GUI program draws on an X server in the guest, and a VNC server there
shows it at the environment's address on the host
([docs/running.md](docs/running.md#seeing-a-gui-program)). The desktop
above is the tests' image, built from
[tests/images/Dockerfile](tests/images/Dockerfile): Xfce, VS Code,
Firefox, JupyterLab, LibreOffice and compilers for seven languages.

```console
$ pbox build -t desktop tests/images
$ pbox run -d -m 6g --name desktop desktop  # 6 GB of RAM, used only as touched
desktop
$ pbox ps                                   # its address on the host
desktop  desktop  3479.1 MiB  127.0.81.1
$ vncviewer 127.0.81.1::5900
```

The VNC server has no password, as its address is the host's own; from
another machine, forward it (`ssh -L 5900:127.0.81.1:5900 <host>`).

### How it is checked

On six agent benchmarks, each task's official solution, run inside
Picobox, passes its tests for 98.7% of 1,067 tasks: 100% of the
personal-assistant suites (AppWorld,
TUA-Bench, OSWorld Apps), 99.0% of SWE-bench Verified, 99.6% of
Polyglot, 90.4% of Terminal-Bench 2. Every change is checked against
images whose output must match Docker's byte for byte
([tests/images](tests/images/images.json)):

| Image | What is checked |
|---|---|
| `python` | subprocesses, multiprocessing, asyncio, SQLite's WAL and locks, TCP over loopback |
| `golang` | gcc and `go build`, then the programs they make |
| `apify/actor-python-playwright-chrome` | headless Chrome rendering a page, filling a form, taking a screenshot |
| `e2bdev/code-interpreter` | a Jupyter kernel running a cell, matplotlib, docx and xlsx, ImageMagick, V8 |
| `gotenberg/gotenberg` | LibreOffice converting docx to PDF and CSV |
| `jrottenberg/ffmpeg`, `minidocks/poppler` | encoding video, reading a PDF |
| `debian`, `busybox`, `alpine/git` | the shell's tools, `/proc` and `/dev`, tar, git |

## How it works

Picobox's kernel and VMM are one design, each built for the other,
whereas a microVM pairs a general-purpose kernel with emulated
hardware:

- **Deviceless interface.** The guest has no virtual devices. Its kernel,
  about 7,800 lines of Rust in place of Linux, reaches the host through
  seven hypercalls to a VMM of about 800 lines. Every external event
  (output, input, network) crosses that one boundary, so a journal only
  has to watch it.
- **Self-contained state.** An image is mapped into the VM's memory in
  place, written files and processes live in guest RAM, and the VMM
  reads the kernel's own allocation table to hand emptied 2 MB pages
  back to the host. An environment's whole state is guest memory, so a
  branch is the host's copy-on-write `fork` of the VMM's process, and a
  checkpoint is the vCPU's registers and the guest's non-zero pages, with
  no kernel objects to serialize.
- **Deterministic execution.** Time is virtual and threads switch only at
  system calls, so a run's state depends only on its inputs, and a
  journal of them is enough to replay it.

The preprint has the whole design and its evaluation:
[arXiv:2612.16603](https://arxiv.org/abs/2612.16603).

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

<details>
<summary>The words these documents use</summary>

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
- **Checkpoint**: a recorded environment's snapshot written to a file,
  which outlives the host process and can be restored elsewhere (`pbox checkpoint`, `pbox restore`).
- **Journal**: the record of everything a run took in from outside:
  stdin, network responses, the host's time. Replaying it (`pbox replay`)
  repeats the run exactly, offline.
- **Init layer**: a small layer Picobox adds over every image. It holds
  `/pbox-init`, the init that runs a live environment's commands, and
  the fixed files of `/dev`, `/proc` and `/sys`.

</details>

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
Every tier needs KVM except lint, the proofs and the VMM's fuzzer. The tests pull images on first use
into a store of their own,
`${XDG_DATA_HOME:-~/.local/share}/picobox-test-store`; the images tier's
images take several GB. The Python module's tests need Python 3.9 or
newer.

## Citing

```bibtex
@misc{picovms,
  title         = {{PicoVMs}: Deterministic, Branchable Agent Environments via Kernel--{VMM} Co-Design},
  author        = {Zhong, Shawn Wanxiang and Liao, Junxuan and Hao, Xiangpeng and Arpaci-Dusseau, Andrea C. and Arpaci-Dusseau, Remzi H.},
  year          = {2026},
  eprint        = {2612.16603},
  archivePrefix = {arXiv},
  primaryClass  = {cs.DC},
}
```

## License

Apache-2.0.
