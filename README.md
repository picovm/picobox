# Picobox: Deterministic, Branchable, Linux-Compatible Environments for AI Agents [![arXiv](https://img.shields.io/badge/arXiv-2612.16603-b31b1b.svg)](https://arxiv.org/abs/2612.16603) [![Open in Codespaces](https://img.shields.io/badge/Open_in-Codespaces-2ea44f?logo=github)](https://codespaces.new/picovm/picobox)

A tiny Rust kernel (7.9k lines) and VMM that run unmodified container images as deterministic, branchable environments for AI agents.

- *Lightweight:* **1.58 ms** cold start, **~1 MB** per idle Python
  environment, **25.6k** launched in 30 s.
- *Deterministic:* Same inputs, same execution; record external I/O to
  replay offline or rewind to any step.
- *Branchable:* Fork a running environment copy-on-write in **0.73 ms**
  (**1.3 ms** with 2 GB in use; **0.78 MB** per branch).
- *Linux-compatible:* Runs unmodified OCI images (Python, Node, Chrome, VS
  Code, LibreOffice).

![Picobox launching and branching performance relative to Kata Containers on Firecracker](docs/teaser.png)

> **[PicoVMs: Deterministic, Branchable Agent Environments via Kernel–VMM Co-Design](https://arxiv.org/abs/2612.16603)**
>
> [Shawn Wanxiang Zhong](https://shawnzhong.com)<sup>1</sup>,
> [Junxuan Liao](https://pages.cs.wisc.edu/~ljx/)<sup>1</sup>,
> [Xiangpeng Hao](https://xiangpeng.systems)<sup>2</sup>,
> [Andrea C. Arpaci-Dusseau](https://pages.cs.wisc.edu/~dusseau/)<sup>1</sup>, and
> [Remzi H. Arpaci-Dusseau](https://pages.cs.wisc.edu/~remzi/)<sup>1</sup><br>
> <sup>1</sup>University of Wisconsin–Madison, <sup>2</sup>Deterministic Machines
>
> *Preprint, arXiv:2612.16603, Dec 2026*

<details>
<summary>BibTeX</summary>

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

</details>

## Tour

### OCI compatibility

`pbox run` pulls unmodified images from Docker Hub or another OCI registry.
It uses the image's entrypoint and passes along any arguments you supply.

```console
$ pbox run python:3-slim python3 -V
Python 3.15.3
$ pbox run node:22-slim node -p process.version
v22.24.0
$ pbox run golang:1.23 go version
go version go1.23.12 linux/amd64
$ pbox run jrottenberg/ffmpeg -version | head -1
ffmpeg version 9.1 Copyright (c) 2000-2026 the FFmpeg developers
$ pbox run alpine/git clone --depth 1 https://github.com/octocat/Hello-World
Cloning into 'Hello-World'...
```

For a foreground service, run the image with its default command. Open
[noVNC](http://127.0.0.1:7900/) on the host while Selenium runs. Make sure port 7900 is free first.

```console
$ pbox run selenium/standalone-chrome
```

![One picoVM running an Xfce desktop with VS Code, Firefox with JupyterLab, and LibreOffice Calc on Picobox's own kernel](docs/one-picovm.png)
<p align="center"><sub>Xfce desktop with VS Code (Electron/Chromium), Firefox with JupyterLab, and LibreOffice Calc, all unmodified on Picobox's 7.9k-line kernel.</sub></p>

### Determinism

Same inputs give the same random number, UUID, and clock:

```console
$ pbox run python:3-slim python3 -c 'import random, uuid, time; print(random.random(), uuid.uuid4(), time.time())'
0.6221266793467393 c36273a8-4fb4-4c1e-8654-2fee8504f39e 1796768123.2962532
$ pbox run python:3-slim python3 -c 'import random, uuid, time; print(random.random(), uuid.uuid4(), time.time())'
0.6221266793467393 c36273a8-4fb4-4c1e-8654-2fee8504f39e 1796768123.2962532
```

Multithreaded execution interleaves identically too:

```console
$ pbox run python:3-slim python3 -c 'from threading import *; b=Barrier(8); [Thread(target=lambda c=c: (b.wait(), print(c, end=""))).start() for c in "abcdefgh"]'
habcefgd
$ pbox run python:3-slim python3 -c 'from threading import *; b=Barrier(8); [Thread(target=lambda c=c: (b.wait(), print(c, end=""))).start() for c in "abcdefgh"]'
habcefgd
```

With `--journal`, Picobox records external inputs (including network responses
and GUI/VNC input) so runs replay identically offline.

```console
$ url='https://www.random.org/integers/?num=1&min=1&max=1000000&col=1&base=10&format=plain'
$ pbox run --journal r.pbox curlimages/curl -s "$url"
88460
$ pbox replay r.pbox                        # offline: the recorded one
88460
```

### Branching

Try a change in a branch without touching the original environment.

```python
import picobox

with picobox.create("python:3-slim") as base:
    base.exec(["sh", "-c", "echo v1 > /tmp/config"])
    with base.branch() as branch:
        branch.exec(["sh", "-c", "echo v2 > /tmp/config"])
        print(base.exec(["cat", "/tmp/config"]).stdout)    # b'v1\n'
        print(branch.exec(["cat", "/tmp/config"]).stdout)  # b'v2\n'
```

Or rewind to an earlier step from a recorded journal, even after the original
environment has stopped:

```python
import picobox

with picobox.create("python:3-slim", journal="session.pbox") as env:
    step1 = env.exec(["sh", "-c", "echo v1 > /tmp/config"]).index
    env.exec(["rm", "/tmp/config"])

with picobox.branch("session.pbox", at=step1) as env:
    print(env.exec(["cat", "/tmp/config"]).stdout)         # b'v1\n'
```

## Quick start

Requires an x86-64 Linux host (6.8+) with KVM:

```sh
mkdir -p ~/.local/bin
curl -fsSL https://github.com/picovm/picobox/releases/latest/download/pbox-x86_64-linux.tar.gz | tar xz -C ~/.local/bin
~/.local/bin/pbox run python:3-slim python3 -c 'print("hello from a picoVM")'
```

For Python, `pip install picovm` is all you need ([below](#python-and-rust)).

To build from source, `./setup.sh` prepares an Ubuntu host (using `sudo`):
it makes `/dev/kvm` yours, sets two sysctls, and installs the toolchain.

```sh
git clone https://github.com/picovm/picobox && cd picobox
./setup.sh                                  # once: build tools and /dev/kvm
cargo install --locked --path picobox --target x86_64-unknown-linux-musl   # pbox and pbox-oci, static
```

### CLI

| Command | Action |
|---|---|
| `pbox create <image>`, `pbox exec <env> <cmd>` | Start an idle environment and execute commands directly |
| `pbox branch <env>` | Fork a running copy (processes and files) |
| `pbox snapshot <env>`, `pbox save <env> <name>`, `pbox load <checkpoint>` | Freeze in memory, save under `<journal>.checkpoints/`, and load a snapshot |
| `pbox run --journal <file>`, `pbox replay <file>` | Record external inputs and replay offline |
| `pbox branch <journal> --at <index>`, `pbox journal <file>` | Branch live from a past step, and inspect steps |
| `pbox ps`, `pbox stop <env>` | List and stop environments |

### Python (and Rust)

Install the Python client (Python 3.9+, Linux x86-64 with glibc) with
`python3 -m venv .venv && .venv/bin/pip install picovm`:

```python
import picobox

print(picobox.run("python:3-slim", ["python3", "-V"]).stdout)

with picobox.create("python:3-slim") as env:
    env.exec(["pip", "install", "requests"])
    env.write("/app/main.py", b"import requests\nprint(requests.__version__)\n")
    branches = env.branches(64)              # 64 running branches of that state
    results = [b.exec(["python3", "/app/main.py"]) for b in branches]
```

`exec`'s `timeout` stops the whole environment, not just the command (one
spinning without syscalls can only be ended by stopping its VM): run a command
that may hang in a branch, `b.exec(argv, timeout=60)`, so a timeout loses only
the branch.

See the [Python API](docs/running.md#python-picobox-py). Rust callers can
use the `picobox` crate with `pbox` on PATH. Set `default-features = false`
to build only the SDK. It uses the same `picobox-client` library as the
Python binding. A new VM runs in a separate process, stopped when its
handle is dropped.

```rust
use picobox::{EnvConfig, Source};

fn main() -> std::io::Result<()> {
    let vm = EnvConfig { image: "busybox".into(), ..EnvConfig::default() }.start()?;
    let copy = vm.branch()?;
    copy.stop()?;
    vm.stop()
}
```

## How it works

Existing sandboxes scatter environment state across the host kernel
(containers), a userspace kernel and host filesystem (gVisor), or guest RAM,
virtual devices, and disks (microVMs). Picobox instead co-designs a minimal
guest kernel and VMM around three principles so all mutable state lives in
guest RAM:

![Containers, gVisor, microVMs, and picoVMs compared: Picobox keeps all environment state in guest RAM for in-memory copy-on-write branching and journal replay](docs/arch.png)

- **Deviceless interface.** Virtual hardware and drivers are replaced by seven
  synchronous hypercalls, giving one narrow boundary for isolation and event
  recording.
- **Self-contained state.** All mutable process and filesystem state lives in
  guest RAM, so branching is a copy-on-write `fork` with no serialization.
- **Deterministic execution.** Single-vCPU cooperative scheduling, virtual
  time, and seeded randomness remove internal nondeterminism, so state depends
  only on external events.

Together, these principles turn an environment into a deterministic state
machine with three pairs of primitives: in-memory **snapshot and branch**,
on-disk **save and load**, and **record and replay** via a compact
event journal that rebuilds any past state offline.

![An environment as a state machine: snapshots and branches in memory, checkpoints and the event journal on disk](docs/state-model.png)

Inside the guest, unmodified x86-64 Linux applications run on a 7.9k-line Rust
kernel (~165 syscalls). On the host, a deviceless VMM handles the
seven hypercalls. The runtime connects sockets to the host network and records
hypercall responses into the journal.

<p align="center"><img src="docs/architecture.png" width="60%" alt="Picobox's architecture: the guest kernel talks to a deviceless VMM over hypercalls; guest memory holds RAM and the read-only image; the runtime records and replays an event journal"></p>

**Host-coordinated memory.** Guest RAM is backed by the host's demand-zeroed
anonymous memory: metadata tables encode zero as empty, so initialization takes
O(1) time regardless of configured RAM. Long-lived frames (written files) and
transient frames (process memory) grow from opposite ends of the frame pool, so
whole 2 MB hugepages empty out when processes exit and the VMM hands them back
to the host directly, with no balloon driver.

![Guest physical memory layout: kernel state, out-of-band metadata tables, a frame pool growing from both ends, and the read-only image](docs/memory-layout.png)

**Direct-access container filesystem.** Instead of a virtual disk under
OverlayFS, the container image is mapped read-only into guest memory and shared
through the host's page cache. The guest reads metadata and file data in place
with no guest page cache and no VM exits. Writes go to an in-memory upper layer
that copies files up on first change, so files branch together with processes
and need no disk blocks or crash consistency.

<p align="center"><img src="docs/fs-layout.png" width="60%" alt="Direct-access filesystem: a host-mapped read-only lower layer and an in-memory writable upper layer"></p>

**Correctness.** The guest kernel and VMM are checked with differential tests
against Linux (verifying exact replay on every run), syscall fuzzing with
Trinity (148M calls, no kernel panics), and `stress-ng` (no memory leaks). At
the VMM boundary, hypercall decoding is fuzzed with `cargo-fuzz` and
model-checked with Kani to verify it cannot panic, read out of bounds, or
confuse control channels with network sockets.

See the [paper](https://arxiv.org/abs/2612.16603) for the full design and
evaluation.

## FAQ

<details>
<summary><b>Why not just use Docker?</b></summary>

Docker is great at packaging, and Picobox happily runs Docker's images. But
a container is a set of processes on the host's kernel, which means it
inherits the host's clock, its scheduler, and its randomness: run the same
agent twice and you get two different worlds. Copying a running container
is also hard, since its state is spread across the host kernel, so tools
like CRIU have to dump and restore it piece by piece. And because every
container shares that one kernel, a bad command is only one kernel bug
away from the host.
</details>

<details>
<summary><b>What about gVisor?</b></summary>

gVisor gets the isolation right: it puts a Linux reimplementation between
the program and the host. But that kernel is about 20x larger than
Picobox's, runs threads in parallel, and lets real time and randomness leak
in, so runs still diverge. Picobox makes the opposite trade: a kernel small
enough to read, built so that the same inputs always produce the same run.
</details>

<details>
<summary><b>And microVMs like Firecracker or Kata?</b></summary>

MicroVMs give strong isolation by booting a full Linux guest, with virtio
devices for disk and network. That is a lot of machinery to start, hold in
memory, and copy, and the state ends up split between the guest kernel and
the VMM's device emulation. A picoVM has no devices at all, so it starts in
milliseconds, idles in about 1 MB, and branches by simply forking: one
process becomes two, with the memory shared copy-on-write.
</details>

<details>
<summary><b>Isn't this just a unikernel?</b></summary>

Unikernels are tiny and fast too, but they usually mean rebuilding one
application around a library OS. Agents don't run one application: they
open a shell, `pip install` things, start a server, and run the tests.
Picobox runs those unmodified container images, with real processes,
`fork`, and `exec`.
</details>

<details>
<summary><b>Why not WebAssembly or a language sandbox?</b></summary>

They are a good fit when you control the code. An agent's environment is
the opposite: whatever the task needs, from `apt` packages to compiled
binaries to a browser. WebAssembly needs programs compiled for it, and a
Python or JavaScript sandbox runs only its own language. Picobox runs any
x86-64 Linux binary.
</details>

<details>
<summary><b>How is replay different from rr?</b></summary>

rr records one process tree, for debugging, and pays for watching every
nondeterministic event. Picobox removes the nondeterminism instead, so its
journal only needs what came from outside, such as network replies and
keystrokes. That makes journals small and lets you branch a live
environment from any past step, not just watch it again.
</details>

## License

Apache-2.0.
