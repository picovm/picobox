# Kernook

Run container images in a tiny, deterministic, branchable VM, built for the
programs AI agents run.

`nook run` takes any image `docker run` takes and runs it, unmodified, in a
micro-VM with our own small kernel instead of Linux. Unlike a container:

- **Deterministic.** The same image and inputs give the same output, every
  run: time, randomness, and scheduling are the kernel's.
- **Recordable.** A run's inputs go in a journal that replays offline.
- **Branchable.** A live environment copies itself in 3 ms.
- **Fast and small.** Starts in 4 ms. The kernel is ~5,300 lines, the VMM
  ~600, and their whole interface is one register.

## Quick start

```sh
./setup.sh                                 # what's missing: gcc, curl, rustup
cargo install --locked --path crates/host  # nook into ~/.cargo/bin
nook run busybox:musl echo hello           # pulls the image, runs it: hello
```

Images go in `~/.local/share/kernook`, pulled on first use; `data` in
the checkout links there. `./setup.sh --all` adds the runtimes
`./test.sh --all` and the benchmark compare against: docker (the
reference), podman, and gVisor.

## Examples

### Any image, unmodified

```sh
nook run busybox:musl sh -c 'echo hello | tr a-z A-Z'
nook run ubuntu:24.04 bash -c 'for i in 1 2 3; do echo $((i * i)); done'
nook run python:3-slim python3 -c 'import sqlite3; print(sqlite3.sqlite_version)'
nook run node:22-slim node -e 'console.log("node", process.version)'
nook run ruby:3-slim ruby -e 'puts "ruby #{RUBY_VERSION}"'
nook run php:8-cli php -r 'echo "php ", PHP_VERSION, "\n";'
nook run gcc:14 sh -c 'echo "int main(){puts(\"hello from C\");}" | gcc -x c -include stdio.h - -o /tmp/a && /tmp/a'
nook run golang:1.23 sh -c 'cd /tmp && echo "package main; import \"fmt\"; func main() { fmt.Println(\"hello from go\") }" > m.go && go run m.go'
nook run rust:1 sh -c 'echo "fn main() { println!(\"hello from rust\"); }" > /tmp/m.rs && rustc -o /tmp/m /tmp/m.rs && /tmp/m'
nook run redis:7 sh -c 'redis-server --daemonize yes; sleep 1; redis-cli set k hello; redis-cli get k'   # OK, hello
```

A browser: Chromium, from Selenium's image, loads a page and runs its script.

```sh
nook run --entrypoint /usr/lib/chromium/chromium selenium/standalone-chromium --headless --no-sandbox --use-gl=disabled --log-level=3 --dump-dom 'data:text/html,<script>document.write(6*7)</script>'   # ...<body>42</body>...
```

Each change is checked against docker on the images and commands in
[`tests/containers.json`](tests/containers.json).

### The same every time

Run any of these twice: under docker the output changes every time, here
it never does. Randomness, time, and scheduling are the kernel's, so even
what programs mean to be random repeats.

```sh
nook run python:3-slim python3 -c 'import random; print(random.random())'   # 0.7570504758595875
nook run python:3-slim python3 -c 'import uuid; print(uuid.uuid4())'         # fb18e66f-a5da-4148-b62c-5ac6e1cc1735
nook run busybox:musl sh -c 'for i in 1 2 3 4 5; do (seq 20000 >/dev/null; echo -n "$i ") & done; wait'   # racing jobs: 1 2 3 4 5
nook run busybox:musl date                     # Wed May 13 02:21:49 UTC 2026: when the image was made
```

### Record and replay

`--record` keeps a journal of the run: its inputs (stdin, network answers)
and a hash of what it sent out, a few hundred bytes for a run that takes
nothing in. `nook replay` runs it again from the journal alone and checks
that it sends out the same.

```sh
nook run -i --record j.nook python:3-slim python3 <<< 'print(6 * 7)'   # 42
nook replay j.nook                                               # 42 again, without our stdin
```

### The network

A program has the network: its sockets are host sockets, reaching
wherever the host's do (its localhost is its own, until no listener of
its own takes a port). A recorded run replays offline.

```sh
url='https://www.random.org/integers/?num=1&min=1&max=1000000&col=1&base=10&format=plain'
nook run --record r.nook curlimages/curl -s "$url"  # 318333: a random number from the internet
nook replay r.nook                                  # 318333 again, offline
```

### Live environments and branches

As `docker run -d` and `docker exec`: start an environment and run
commands in it, each seeing what the last left. A branch is a second
machine: it starts with everything the original had, then goes its own way.

```sh
orig=$(nook run -d busybox:musl)               # start one; prints its id
nook exec $orig sh -c 'echo orig > /tmp/name'  # each command sees what the last left
copy=$(nook branch $orig)                        # copy it, in 3 ms
nook exec $copy sh -c 'echo copy > /tmp/name'  # change the copy
nook exec $orig cat /tmp/name                  # orig: untouched
nook exec $copy cat /tmp/name                  # copy
snap=$(nook snapshot $orig)                    # keep its state
nook exec $orig rm /tmp/name; nook restore $orig $snap  # and go back to it
nook get $orig /tmp/name                       # orig, again (nook put writes one)
nook stop $snap; nook stop $orig; nook stop $copy
```

### From agent harnesses

`nook` takes docker's arguments for these commands, so harnesses that drive
docker's command line can drive it instead: mini-swe-agent's calls
(`run -d --name n -w dir --rm image sleep 2h`, `exec -w dir -e K=V id
bash -c cmd`, `stop`) work as they are. A SWE-bench Verified task's tests,
in one go with `nook run`, then as a harness runs them, one command at a time
in an environment that stays (an agent's commands come minutes apart, each
seeing what the last changed, and `nook branch` can copy the environment
between them):

```sh
img=swebench/sweb.eval.x86_64.astropy_1776_astropy-12907:latest
nook run -w /testbed $img bash -c \
  'source /root/.bashrc && pytest -q -p no:cacheprovider astropy/modeling/tests/test_separable.py | tail -1'   # 11 passed

id=$(nook run -d -w /testbed $img)
nook exec -e BASH_ENV=/root/.bashrc $id bash -c \
  'pytest -q -p no:cacheprovider astropy/modeling/tests/test_separable.py | tail -1'   # 11 passed
nook stop $id
```

## Numbers

Each workload cold, under `nook` and other runtimes, each on one core.
The benchmark harness measures them and writes these
tables; the commands are in the benchmark harness. Native can't run
images whose working directory isn't `/`.

<!-- benchmark macro -->

Time (ms, median; the least in bold):

| | `nook` | native (chroot) | crun | gVisor | gVisor (KVM) | podman |
|---|---|---|---|---|---|---|
| startup | **4** | 14 | 14 | 112 | 129 | 934 |
| python | **47** | 56 | 55 | 209 | 218 | 783 |
| pip | **2,161** | 2,210 | 2,189 | 2,960 | 2,851 | 3,326 |
| memory | **1,051** | 1,081 | 1,179 | 1,393 | 1,369 | 1,993 |
| fork | **61** | 232 | 183 | 2,050 | 870 | 1,363 |
| imports | **1,197** | 1,267 | 1,229 | 1,653 | 1,611 | 2,088 |
| sqlite | **574** | 644 | 618 | 820 | 885 | 1,675 |
| node | 271 | 252 | **247** | 563 | 447 | 1,180 |
| ruby | **113** | 130 | 123 | 350 | 361 | 898 |
| grep | **68** | **68** | **68** | 506 | 519 | 838 |
| tar | 3,281 | 3,189 | **3,151** | 4,059 | 4,188 | 4,259 |
| find | **23** | 49 | 48 | 534 | 437 | 804 |
| git | **9** | — | 25 | 176 | 195 | 1,024 |
| go run | **8,439** | — | 8,708 | 12,323 | 11,379 | 16,264 |

Peak memory (MB, all a run starts, in a cgroup of its own; the least in bold):

| | `nook` | native (chroot) | crun | gVisor | gVisor (KVM) | podman |
|---|---|---|---|---|---|---|
| startup | 8 | **2** | **2** | 19 | 38 | 23 |
| python | 12 | **6** | **6** | 21 | 42 | 22 |
| pip | 40 | 34 | **33** | 54 | 77 | 46 |
| memory | 118 | **113** | **113** | 129 | 152 | 125 |
| fork | 8 | 3 | **2** | 20 | 41 | 22 |
| imports | 30 | **24** | **24** | 42 | 62 | 35 |
| sqlite | 16 | 12 | **11** | 27 | 46 | 23 |
| node | 18 | 13 | **11** | 26 | 48 | 22 |
| ruby | 12 | **7** | **7** | 24 | 46 | 23 |
| grep | 8 | 3 | **2** | 24 | 42 | 24 |
| tar | 84 | **14** | **14** | 35 | 54 | 34 |
| find | 8 | **2** | **2** | 21 | 39 | 22 |
| git | 7 | — | **2** | 18 | 37 | 22 |
| go run | 597 | — | **253** | 262 | 285 | 272 |

<!-- /benchmark macro -->

`nook`'s memory includes its own kernel and the VM (about 5 MB) and the
files a run writes (on its disk, in memory: the host copies an image's
page when it is written).

Kernel operations (the benchmarks), each many times in a tiny static
program (`tests/guest/src/bin/ops.rs`), in `nook` and natively on this host,
both on one core. Native pays this CPU's Meltdown mitigation (page-table
isolation, a Xeon E5-2660 v3) on every kernel entry; our kernel needs none:

<!-- benchmark kernel -->

Time per operation (ns; the least in bold):

| | `nook` | native |
|---|---|---|
| syscall | **58** | 528 |
| fork | **7,012** | 69,530 |
| fault | **1,779** | 2,692 |
| pipe | **2,360** | 7,354 |
| futex | **944** | 6,479 |

<!-- /benchmark kernel -->

A live environment's operations (the benchmarks):

<!-- benchmark micro -->

| | `nook` | podman |
|---|---|---|
| Start one | **5.5** | 488 |
| Run a command in one (`true`; `python3 -c 'print(1)'`) | **1.6**; **16.7** | 442; 407 |
| The same by the client (a request on its socket, not a `nook exec` process) | 0.5; 15.3 | — |
| Branch one (podman: `commit` and `run`, files only) | **3.1** | 1,069 |
| Stop one | **20** | 812 |
| A SWE-bench task's tests (astropy-12907) | 94,600 | **92,200** (gVisor: 116,500) |
| Memory each holds, idle after a Python step (MB) | 23 | **0.8** |

<!-- /benchmark micro -->

An idle podman container holds its `sleep` alone; an idle `nook`
environment, its own kernel, the files programs wrote (on its disk, in
memory), and up to 64 MiB they freed (32 of RAM's, 32 of the disk's), kept so that the next step starts without the
host faulting pages in.

## Commands

| Command | What it does |
|---|---|
| `nook run [options] <image> [args]...` | Run an image in a fresh VM, as `docker run` does, and exit with its exit code. |
| `nook run -d [options] <image> [args]...` | Start a live environment in the background and print its id. |
| `nook exec [-i] [-w dir] [-e K=V]... <id> <cmd>...` | Run a command in an environment (with `-i`, its stdin ours): its output and errors, apart, then its exit code. |
| `nook branch <id>` | Copy an environment, copy-on-write, and print the copy's id (from a snapshot: a new environment in its state). |
| `nook branch <journal> --at <k>` | A new environment as a recorded one (`--record`) was after its k-th command: its journal replayed to there, then live; print its id. |
| `nook snapshot <id>` | Keep an environment's state as a snapshot (no VM, nothing running) and print its id. |
| `nook restore <id> <snapshot>` | Put an environment back in a snapshot's state, in place: the same id. |
| `nook put <id> <path>`, `nook get <id> <path>` | Write stdin to a file in an environment, or print one; any bytes. |
| `nook stop <id>`, `nook rm -f <id>` | End an environment, or free a snapshot. |
| `nook replay <file>` | Rerun a recorded run from its journal, offline, checking its output. |
| `nook replay --trace <file>` | The same, printing everything that crossed the boundary (stdin, output, network requests decoded) as JSON lines. |
| `nook pull <image>` | Fetch an image (or refresh a tag) and print its digest; from Docker Hub with the login in `~/.docker/config.json`, if any (`docs/images.md`). |
| `nook load <layout> <image>` | Take an OCI layout (`docker save`'s, unpacked) into the store as `<image>`: its blobs move in. |

Options of `nook run`: `-i` (our stdin), `-d`, `--name <id>`, `-w <dir>`,
`-m <size>` (RAM: `512m`, `8g`; 2 GiB without; files are not in it; out
of it, a process is killed, 137), `--entrypoint <cmd>`, `--record <file>`, `--rm`
(accepted; an environment leaves nothing behind).

`nook run --log` (and `nook replay --log`) shows the kernel's log, among it
each syscall it doesn't implement (`missing syscall N`) and each `/proc`
or `/sys` path that isn't there (`missing /proc/...`); most programs
carry on without them. Without `--log` the kernel doesn't send it at all.

## How it works

Our own small kernel, not Linux, runs in a KVM VM behind a VMM that is the
security boundary; everything that crosses to the host (output, stdin,
the network at the socket level) crosses one MMIO register, and that is
what a journal records. An image is mapped in place as each VM's disk,
so all state is guest RAM and a branch is the host's copy-on-write `fork`.
Threads switch only at syscalls and time is virtual. `docs/design.md`
has the ideas, how they compare, and a document per part; related work
the related work.

## The repository

| Part | What | Lines of code |
|---|---|---|
| `crates/kernel` | the guest kernel (`no_std`): the Linux syscalls programs need | ~5,300 |
| `crates/vmm` | the VMM, the whole boundary between guest and host; starts the kernel it is given | ~600 |
| `crates/abi` | the memory map, the register's requests, and how an internet address reads, shared by VMM and kernel | ~90 |
| `crates/image` | our image format, written on the host, mapped privately as each VM's disk | ~300 |
| `crates/host` | the host's side but for the VMM: images, journals, live environments, and the `nook` command over them | ~1,800 |
| `python/kernook.py` | live environments from Python, over their sockets (`docs/running.md`) | ~80 |
| `tests/` | testing it: test programs (`tests/guest`) run in the VM and natively, real images (`containers.json`) against what docker prints, live environments, branches, memory, the store's concurrent pulls, the docs' and the core's size checks | ~3,700 |

Lines of code are neither blank nor comments, as `tests/size.rs` counts
them. `./test.sh` runs everything that must pass before a push, and
The benchmark harness measures it; the repository's rules say how to work here
and what is next.
