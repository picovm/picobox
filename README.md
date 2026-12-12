# Picobox: Deterministic, Branchable, Linux-Compatible Environments for AI Agents

[![arXiv](https://img.shields.io/badge/arXiv-2612.16603-b31b1b.svg)](https://arxiv.org/abs/2612.16603)

Picobox runs unmodified Linux container images by co-designing a guest kernel
(**7.8 kLoC**) and VMM (**0.8 kLoC**) in Rust.

- **Lightweight:**
  - **Minimal:** The kernel is about the size of xv6 or Linux 0.01 (~20x
    smaller than gVisor and over 200x smaller than Linux 7.0); the VMM is
    over 60x smaller than Firecracker and 2,000x smaller than QEMU.
  - **Fast:** Cold-start in **1.58 ms**, launching **25.6k** environments in
    30 s.
  - **Dense:** Idle Python environment in **~1 MB**, fitting **32k**
    environments in 32 GB.
- **Deterministic:** Same inputs give the same execution; record external I/O
  to replay identically offline or rewind to any step.
- **Branchable:** Fork a running environment copy-on-write in **2.3–3.4 ms**
  (**0.78 MB** per branch).
- **Linux-compatible:** Runs unmodified Docker/OCI images, including Python,
  Node, Go, Rust, SQLite, ffmpeg, Chrome, Firefox, VS Code, JupyterLab, and
  LibreOffice.

Read the preprint: [PicoVMs: Deterministic, Branchable Agent Environments via Kernel–VMM Co-Design](https://arxiv.org/abs/2612.16603).

![Picobox launching and branching performance relative to Kata Containers on Firecracker](docs/teaser.png)

## Tour

### OCI compatibility

![One picoVM running an Xfce desktop with VS Code, Firefox with JupyterLab, and LibreOffice Calc on Picobox's own kernel](docs/one-picovm.png)

`pbox` is a drop-in for `docker run` and pulls unmodified images from Docker
Hub or any OCI registry:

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
$ pbox run -d selenium/standalone-chrome    # GUI Chrome over noVNC (port 7900)
```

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
$ pbox run python:3-slim python3 -c 'import os, threading; b=threading.Barrier(4); [threading.Thread(target=lambda c=c: (b.wait(), [os.write(1, c) for _ in range(3)])).start() for c in (b"a", b"b", b"c", b"d")]'
ddbdacacacbb
$ pbox run python:3-slim python3 -c 'import os, threading; b=threading.Barrier(4); [threading.Thread(target=lambda c=c: (b.wait(), [os.write(1, c) for _ in range(3)])).start() for c in (b"a", b"b", b"c", b"d")]'
ddbdacacacbb
```

External I/O is recorded into a compact journal, so even live HTTP requests
replay without a network:

```console
$ url='https://www.random.org/integers/?num=1&min=1&max=1000000&col=1&base=10&format=plain'
$ pbox run --journal r.pbox curlimages/curl -s "$url"
88460
$ pbox run curlimages/curl -s "$url"        # live again: a new number
815362
$ pbox replay r.pbox                        # offline: the recorded one
88460
```

### Branching

Fork a live environment copy-on-write and let the two diverge:

```python
import picobox

with picobox.run("python:3-slim") as base:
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

with picobox.run("python:3-slim", journal="session.pbox") as env:
    step1 = env.exec(["sh", "-c", "echo v1 > /tmp/config"]).index
    env.exec(["rm", "/tmp/config"])

with picobox.replay("session.pbox", at=step1).branch() as env:
    print(env.exec(["cat", "/tmp/config"]).stdout)         # b'v1\n'
```

## Quick start

[![Open in GitHub Codespaces](https://github.com/codespaces/badge.svg)](https://codespaces.new/picovm/picobox)

Requires an x86-64 Linux host (6.8+) with KVM. `./setup.sh` prepares Ubuntu
hosts (using `sudo` for system settings):

```sh
git clone https://github.com/picovm/picobox && cd picobox
./setup.sh                                  # once: build tools and /dev/kvm
cargo install --locked --path picobox-host  # installs pbox
pbox run python:3-slim python3 -c 'print("hello from a picoVM")'
```

### CLI

| Command | Action |
|---|---|
| `pbox run -d <image>`, `pbox exec <env> <cmd>` | Start a live environment and run commands in it |
| `pbox branch <env>` | Fork a running copy (processes and files) |
| `pbox snapshot <env>`, `pbox checkpoint`, `pbox restore` | Freeze in memory, save to disk, and restore |
| `pbox run --journal <file>`, `pbox replay <file>` | Record external inputs and replay offline |
| `pbox branch <journal> --at <index>`, `pbox journal <file>` | Branch live from a past step, and inspect steps |
| `pbox ps`, `pbox stop <env>` | List and stop environments |

### Python (and Rust)

Install the Python bindings (Python 3.9+, `abi3`) with
`python3 -m venv .venv && .venv/bin/pip install ./picobox-py`:

```python
import picobox

with picobox.run("python:3-slim") as env:
    env.exec(["pip", "install", "requests"])
    env.write("/app/main.py", b"import requests\nprint(requests.__version__)\n")
    branches = env.branches(64)              # 64 running branches of that state
    results = [b.exec(["python3", "/app/main.py"]) for b in branches]
    for b in branches:
        b.stop()
```

Full API in [docs/running.md](docs/running.md#python-picobox-py); from Rust,
use `picobox_host::env`'s `Env` and `Snapshot`.

## How it works

Picobox co-designs the guest kernel and VMM around three principles:

- **Deviceless interface.** No virtual devices. Its kernel, about 7,800 lines
  of Rust (~165 Linux syscalls), talks to an ~800-line VMM over seven
  synchronous hypercalls, the sole boundary for external I/O and journaling.
- **Self-contained state.** Container images map read-only into guest memory
  (shared via the host page cache, zero copy); writes and processes live in
  guest RAM, with host-coordinated reclamation. Branching is host CoW `fork`;
  checkpointing saves vCPU registers and non-zero pages directly.
- **Deterministic execution.** Virtual time, single-vCPU cooperative
  scheduling, and fixed-seed randomness remove internal nondeterminism, so a
  compact journal of hypercall inputs rebuilds any past state.

See [docs/design.md](docs/design.md) and the
[preprint](https://arxiv.org/abs/2612.16603) for the full design, limits, and
subsystem docs.

## Testing

Tests run in tiers via `./test.sh` (all except `lint`, Kani proofs, and the
VMM fuzzer need KVM; images cache in
`${XDG_DATA_HOME:-~/.local/share}/picobox-test-store`):

- `./test.sh`: unit tier and repository checks
- `./test.sh <tier>`: run one tier (see `./test.sh` header)
- `./test.sh all`: all tiers except proofs, fuzzers, and `stress-ng`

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
