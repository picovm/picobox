# Picobox

Run container images in a tiny, deterministic, branchable VM, built for the
programs AI agents run.

`pbox run` takes any image `docker run` takes and runs it, unmodified, in a
micro-VM with our own small kernel instead of Linux. Unlike a container:

- **Deterministic.** The same image and inputs give the same output, every
  run: time, randomness, and scheduling are the kernel's.
- **Recordable.** A run's inputs go in a journal that replays offline.
- **Branchable.** A live environment copies itself in milliseconds.
- **Fast and small.** Starts in milliseconds. The kernel is ~7,600 lines, the VMM
  ~700, and their whole interface is nine hypercalls.

![One Picobox environment: an Xfce desktop with Chrome, GIMP, a file manager and LibreOffice Writer; the terminal shows uname -v "#1 SMP Picobox", pid 1 pbox-init, and a /dev with no devices](docs/figures/desktop.png)

*Unmodified desktop programs on our kernel: `uname` names Picobox, process
1 is our init, and `/dev` holds no device, since the VM has none.*

## Quick start

```sh
./setup.sh                                 # what's missing: gcc, curl, rustup, KVM access
cargo install --locked --path picobox-cli  # pbox (and pbox-images) into ~/.cargo/bin
pbox run busybox:musl echo hello           # pulls the image, runs it: hello
```

Images go in `~/.local/share/picobox`, pulled on first use; `data` in
the checkout links there. `./setup.sh /mnt/nvme/picobox` makes that
directory a link to a larger disk's (it refuses if one with files is
in the way). The benchmark setup adds what the benchmarks
compare against: docker (the reference), gVisor,
and Kata on QEMU and Firecracker (on a containerd of
its own, as its users run it), and Harbor.

## Examples

### Any image, unmodified

```sh
pbox run busybox:musl sh -c 'echo hello | tr a-z A-Z'
pbox run ubuntu:24.04 bash -c 'for i in 1 2 3; do echo $((i * i)); done'
pbox run python:3-slim python3 -c 'import sqlite3; print(sqlite3.sqlite_version)'
pbox run node:22-slim node -e 'console.log("node", process.version)'
pbox run ruby:3-slim ruby -e 'puts "ruby #{RUBY_VERSION}"'
pbox run php:8-cli php -r 'echo "php ", PHP_VERSION, "\n";'
pbox run gcc:14 sh -c 'echo "int main(){puts(\"hello from C\");}" | gcc -x c -include stdio.h - -o /tmp/a && /tmp/a'
pbox run golang:1.23 sh -c 'cd /tmp && echo "package main; import \"fmt\"; func main() { fmt.Println(\"hello from go\") }" > m.go && go run m.go'
pbox run rust:1 sh -c 'echo "fn main() { println!(\"hello from rust\"); }" > /tmp/m.rs && rustc -o /tmp/m /tmp/m.rs && /tmp/m'
pbox run redis:7 sh -c 'redis-server --daemonize yes; sleep 1; redis-cli set k hello; redis-cli get k'   # OK, hello
```

A browser: Chromium, from Selenium's image, loads a page and runs its script.

```sh
pbox run --entrypoint /usr/lib/chromium/chromium selenium/standalone-chromium --headless --no-sandbox --use-gl=disabled --log-level=3 --dump-dom 'data:text/html,<script>document.write(6*7)</script>'   # ...<body>42</body>...
```

A Windows program: Notepad++ under Wine 8.0, running on Picobox's guest
kernel in a live environment (here drawn on an Xvfb inside the guest; a
GUI can also be viewed through noVNC). Its tab shows the guest's `uname`
and process list; [`docs/programs.md`](docs/programs.md) has the Wine entry.

![Notepad++ under Wine on Picobox](docs/figures/wine-notepad.png)

To use it yourself: on the dev machine, build the image
(a Wine image), load it, and start it

```sh
docker build -t localhost/picobox/wine-gui wine-gui
docker save --platform linux/amd64 localhost/picobox/wine-gui | pbox load localhost/picobox/wine-gui
name=$(pbox run -d --publish 127.0.6.80 localhost/picobox/wine-gui)   # pbox stop $name ends it
password=$(tr -dc A-Za-z0-9 < /dev/urandom | head -c 8)   # the host's randomness
echo -n $password | pbox exec -i $name sh -c 'cat > /root/vnc-password'
echo $password                                   # noVNC asks for it
```

then on your laptop `ssh -L 6080:127.0.6.80:6080 <dev machine>`, open
http://localhost:6080/vnc.html, and give it the password. It comes from
the host: a guest's randomness is its run's seed, so a secret made
inside it is predictable ([`docs/running.md`](docs/running.md), "Seeing a
GUI program").

A Linux desktop is started the same way: the benchmarks' desktop-gui image
(Debian's Xfce and Firefox ESR) or an Ubuntu-based desktop image
(Ubuntu 24.04's Xfce and Mozilla's Firefox, built from its Dockerfile),
each run with `-m 4g`. Their display is TigerVNC's Xvnc, VNC on 5900 at the
environment's address with no noVNC in the guest: a VNC client reaches it
through `ssh -L 5900:<its address>:5900`, or a browser through noVNC and
websockify run on the host (a benchmark script).

Each change is checked on the images and commands in
[`tests/commands/commands.json`](tests/commands/commands.json) and
[`tests/apps/apps.json`](tests/apps/apps.json), each with the output docker gives.

### The same every time

Run any of these twice: under docker the output changes every time, here
it never does. Randomness, time, and scheduling are the kernel's, so even
what programs mean to be random repeats.

```sh
pbox run python:3-slim python3 -c 'import random; print(random.random())'   # 0.7570504758595875
pbox run python:3-slim python3 -c 'import uuid; print(uuid.uuid4())'         # fb18e66f-a5da-4148-b62c-5ac6e1cc1735
pbox run busybox:musl sh -c 'for i in 1 2 3 4 5; do (seq 20000 >/dev/null; echo -n "$i ") & done; wait'   # racing jobs: 1 2 3 4 5
pbox run busybox:musl date                     # Wed May 13 02:21:49 UTC 2026: when the image was made
```

### Record and replay

`--journal` keeps a journal of the run: its inputs (all that came in: stdin, the network)
and its exit, a few hundred bytes for a run that takes nothing in. `pbox
replay` runs it again from the journal alone and checks that it asks for
as many inputs as the run did and exits the same (not its output:
`docs/journals.md`).

```sh
pbox run -i --journal j.pbox python:3-slim python3 <<< 'print(6 * 7)'   # 42
pbox replay j.pbox                                               # 42 again, without our stdin
```

### The network

A program has the network: its sockets are host sockets, reaching
wherever the host's do, unfiltered (cloud metadata and the host's
bridge, 172.17.0.1, too), but its localhost is its own, as a
container's: the host's 127.0.0.1 is out of reach. An environment's
servers are on the host too, at a loopback address of its own (`pbox
ls` shows it; `--publish 127.x.y.z` picks one), where every local user of
the host reaches them: on a shared machine, `pbox run -d --no-publish`
keeps them its own. A recorded run replays offline.

```sh
url='https://www.random.org/integers/?num=1&min=1&max=1000000&col=1&base=10&format=plain'
pbox run --journal r.pbox curlimages/curl -s "$url"  # 318333: a random number from the internet
pbox replay r.pbox                                  # 318333 again, offline
```

### Live environments and branches

As `docker run -d` and `docker exec`: start an environment and run
commands in it, each seeing what the last left. A branch is a second
machine: it starts with everything the original had, then goes its own way.

```sh
orig=$(pbox run -d busybox:musl)               # start one; prints its name
pbox exec $orig sh -c 'echo orig > /tmp/name'  # each command sees what the last left
copy=$(pbox branch $orig)                      # copy it
pbox exec $copy sh -c 'echo copy > /tmp/name'  # change the copy
pbox exec $orig cat /tmp/name                  # orig: untouched
pbox exec $copy cat /tmp/name                  # copy
snap=$(pbox snapshot $orig)                    # keep its state
pbox exec $orig rm /tmp/name                   # a step to take back:
back=$(pbox branch $snap); pbox stop $orig     # branch the snapshot, stop the old one
pbox exec $back cat /tmp/name                  # orig, again
echo data | pbox exec -i $back sh -c 'cat > /tmp/in'  # a file in: stdin
pbox stop $snap; pbox stop $back; pbox stop $copy
```

### Watching a desktop

Selenium's Firefox image, with its web viewer (noVNC) built in, runs
unchanged but for one exec: x11vnc needs SysV shared memory, which pbox
lacks, and `noshm` in its `~/.x11vncrc` turns it off.
The guest's listeners are on the host at the environment's own
address, which `pbox ls` shows.

```sh
img=selenium/standalone-firefox@sha256:e85b262cd5e07a7dbaf9f871a2476263ff24b4dc5d0969f58cb52d15d18dba07
pbox run -d --name browser -m 4g $img
sleep 15   # supervisord starts X, VNC, noVNC, and Selenium
pbox exec browser bash -c 'echo noshm > ~/.x11vncrc &&
  /home/seluser/venv/bin/supervisorctl -c /etc/supervisord.conf restart vnc'
pbox ls    # its address last on its line: 127.0.81.1 if no other environment runs
```

From a laptop, `ssh -L 7900:127.0.81.1:7900 <host>`, then open
http://localhost:7900/vnc.html (password `secret`): the desktop, with the
Firefox that WebDriver at 127.0.81.1:4444 drives (forward 4444 too to
drive it from there). `pbox stop browser` ends it.

A snapshot keeps it, the WebDriver session open, and a branch of the
snapshot goes on from there apart from it, its servers on the same
ports at an address of its own: the copy's noVNC is at its address's
7900, beside the original's.

```sh
snap=$(pbox snapshot browser)
copy=$(pbox branch $snap)
pbox ls    # the copy under the snapshot, at its own address: 127.0.81.2, say
curl -s 127.0.81.2:4444/status   # the copy's grid; its open session answers too
pbox stop $copy; pbox stop $snap
```

### From agent harnesses

`pbox` takes docker's arguments for these commands, so harnesses that drive
docker's command line can drive it instead: mini-swe-agent's calls
(`run -d --name n -w dir --rm image sleep 2h`, `exec -w dir -e K=V name
bash -c cmd`, `stop`) work as they are. A SWE-bench Verified task's tests,
in one go with `pbox run`, then as a harness runs them, one command at a time
in an environment that stays (an agent's commands come minutes apart, each
seeing what the last changed, and `pbox branch` can copy the environment
between them):

```sh
img=swebench/sweb.eval.x86_64.astropy_1776_astropy-12907:latest
pbox run -w /testbed $img bash -c \
  'source /root/.bashrc && pytest -q -p no:cacheprovider astropy/modeling/tests/test_separable.py | tail -1'   # 11 passed

name=$(pbox run -d -w /testbed $img)
pbox exec -e BASH_ENV=/root/.bashrc $name bash -c \
  'pytest -q -p no:cacheprovider astropy/modeling/tests/test_separable.py | tail -1'   # 11 passed
pbox stop $name
```

## Numbers

The benchmark harness measures `pbox` against native Linux, docker, gVisor, and
Kata (on QEMU and Firecracker), each on one
core, at three levels: the
kernel's operations (`syscall`: LMbench, from one image), commands
(`commands`: each cold, in a fresh environment, and warm, in a live one;
the commands are in the benchmark harness), and benchmarks' tasks
(`tasks`), each run kept in the data directory; `replay` replays
recorded tasks offline; the benchmark harness prints the suites'
agreement with docker (a table) from the results store.
How each is measured is in the benchmark documents; what changed the
numbers, in the measurements.

## Commands

| Command | What it does |
|---|---|
| `pbox run [options] <image> [args]...` | Run an image in a fresh VM, as `docker run` does, and exit with its exit code. |
| `pbox run -d [options] <image> [args]...` | Start a live environment in the background and print its name. |
| `pbox exec [-i] [-t] [-u user[:group]] [-w dir] [-e K=V]... [--index file] [--stat[=json]] <name> <cmd>...` | Run a command in an environment (with `-i`, its stdin ours; with `-t`, on a terminal of 24x80, `-it` typing on it from ours in raw mode): its output and errors, apart (on a terminal, as it shows them), then its exit code; with `--index`, the journal index after it written to the file (`pbox replay <journal> --at`'s index); with `--stat`, the guest's instructions meanwhile on stderr, as `pbox run --stat`'s `instructions` line (docs/running.md). |
| `pbox snapshot <name>` | Keep an environment's state as a snapshot (read-only, point in time, copy-on-write, in memory: no VM, nothing running) and print its name; the environment goes on. |
| `pbox branch <snapshot> [--copies <n>]` | A new environment in a snapshot's state, copy-on-write; print its name (with `--copies`, n made at one pause, a name a line; to take a step back, branch the snapshot taken before it and stop the old one). Of a live environment, a copy of it between commands; of a checkpoint's file or `<journal> --at <index>`, a restore or a replay branched, its snapshot then stopped. |
| `pbox checkpoint <name> <file>` | Write a snapshot's state (a recorded environment's), or a live environment's through a snapshot of it, to a file, to restore on another machine (it points at the environment's journal, which must be there too); the environment goes on. A file already there is refused. |
| `pbox restore <file>` | A snapshot of a checkpoint, its image already pulled; print its name. Each branch of it records on in `<journal>.<name>`, beside the journal the checkpoint points at. |
| `pbox replay <journal> --at <index>` | A snapshot of a recorded environment (`--journal`) as it was after that many events (an index: after a command, or inside one): from the nearest checkpoint beside the journal at or before there (`<journal>.<anything>.checkpoint`), or boot, its journal replayed to there; print its name. |
| `pbox image <name> <image>` | Name `<image>` an image of an environment's files, as `docker commit` does: its image with a layer of what its run changed (read in a branch, so the environment goes on untouched); print its digest. `pbox run <image>` runs it (`docs/running.md`). |
| `pbox cp <name>:<path> <dest>` | Copy a file or a directory out of an environment to the host, as `docker cp` does. |
| `pbox build [-t <image>] [-f <Dockerfile>] [--build-arg K=V]... [--no-cache] <context>` | Build an image from a Dockerfile as `docker build` does, in pbox (each RUN in an environment, its changes a layer and its journal kept; no docker, no build cache); print its digest. The forms the benchmarks use, multi-stage builds among them; the rest are refused (`docs/running.md`). |
| `pbox stop <name>`, `pbox rm -f <name>` | End an environment, or free a snapshot. |
| `pbox ps [--json]`, `pbox ls` | List the environments and snapshots there are as a tree by parent (a copy under its source, at the index it was copied at; a source gone, marked so), each with its image, age, memory, and address (where its servers are on the host); `--json`, their records (`docs/running.md`). |
| `pbox ui [--listen <address>:<port>]` | Serve a page at 127.0.0.1:8216 (or `--listen`'s address), with a token it prints, that lists the environments and snapshots as `pbox ps` does, each with its CPU, memory, journal, and commands, and acts on them: exec, branch, snapshot, checkpoint, stop, and a desktop's screen in noVNC (`docs/running.md`). |
| `pbox replay <file>` | Rerun a recorded run from its journal, offline, checking that it makes the calls recorded, each responded to from the journal (not its output); `--sample <samples>` samples it and `--stat` counts it as `pbox run`'s do. |
| `pbox report <samples>` | Print a run's or replay's samples (`--sample`) by kernel function, the names pbox's own (only the pbox that wrote them reads them). |
| `pbox journal [-v] <file>` | Read a journal without running it: its inputs (commands, downloads) at their indexes; `-v`, every event. |
| `pbox journal --flatten <file>` | Write a journal to stdout whole, its parents' events in it (a branch's file points at its parent's), to move it alone. |
| `pbox pull <image>` | Fetch an image (or refresh a tag) and print its digest; from Docker Hub with the login in `~/.docker/config.json`, if any (`docs/images.md`). |
| `pbox load <image>` | Take what `docker save --platform linux/amd64` writes, on stdin, into the store as `<image>`, as `docker load` does (an `<image>` with a digest must be the loaded manifest's). |
| `pbox --version` | Print the commit it was built from, `-dirty` after it if pbox's sources had uncommitted changes (the benchmark harness checks it against the tree's before measuring, and refuses a dirty one). |
| `pbox gc [--dry-run] [--blobs] [<image>...]` | The one command that deletes: first forget the names given (as `docker rmi`), then remove all no name reaches (`docs/images.md`), and, with no image given, older format versions' files and other builds' kernels, each printed with its size; `--blobs` also the blobs of layers already converted; `--dry-run` only prints what would go. |

Options of `pbox run`: `-i` (our stdin), `-d`, `--name <name>`, `-w <dir>`,
`-e K=V` (repeatable: the variable K set to V, the image's or a new one,
as `docker run -e`; K=V only, not docker's `-e K` from our own),
`-m <size>` (RAM, programs' and the files a run writes: `512m`, `8g`;
2 GiB without; out of it, a write is `ENOSPC`, a program's page fault
ends that process, and a syscall's or pid 1's the run, 137:
`docs/memory.md`), `--seed <n>` (the random stream's, 0
without: `docs/time.md`), `--entrypoint <cmd>`, `--journal <file>`,
`--sample <samples>` (where the guest's instructions go, for `pbox
report`: the measurements, "How it's measured"), `--stat` (what
the host saw of the run, at its end, on stderr: guest instructions,
times, calls, bytes, KVM's counters; `--stat=json` the same as one
JSON line: `docs/running.md`, "A run's counts"), `--rm`
(accepted; an environment leaves nothing behind). An image (here, and
for `pbox pull` and `load`) never starts with `-`: one that does is an
option pbox doesn't know, exit 2 before any pull.

`pbox run --console` (and `pbox replay --console`) shows the kernel's console, among it
each syscall it doesn't implement (`missing syscall N`) and each `/proc`
or `/sys` path that isn't there (`missing /proc/...`); most programs
carry on without them. Without `--console` the kernel doesn't send it at all.
`--trace` (on `pbox run` and `pbox replay`) prints a line per syscall
(the journal's index, virtual time in ns, thread, name, three
arguments, result, guest instructions), for a run that hangs or spins,
and `--trace=summary` a row per syscall at the end: the VMM reads them
from outside, so the kernel and the run are the same traced or not, and
any journal replays with it (`docs/debugging.md`).

## How it works

Our own small kernel, not Linux, runs in a KVM VM behind a VMM that is the
security boundary; everything that crosses to the host (output, stdin,
the network at the socket level) crosses nine hypercalls, each a write to one
I/O port: bytes on numbered channels, each call one request and one
response, and the responses that come from outside are what a journal records. An image is mapped in place into each VM's memory,
so all state is guest RAM and a branch is the host's copy-on-write `fork`.
Threads switch only at syscalls and time is virtual. `docs/design.md`
has the ideas, how they compare, and a document per part; related work
the related work.

## The repository

| Part | What | Lines of code |
|---|---|---|
| `picobox-kernel` | the guest kernel (`no_std`): the Linux syscalls programs need | ~7,600 |
| `picobox-vmm` | the VMM, the whole boundary between guest and host; starts the kernel it is given (with the host's `respond`, answering its calls: ~700) | ~400 |
| `picobox-abi` | the memory map, the nine hypercalls (`Hypercall`, its `encode` and `decode`) and their heads, and how an internet address reads, shared by VMM and kernel | ~400 |
| `picobox-image` | a layer's blocks (its files' data) and changeset, and an image's metadata, its layers' changesets merged: written on the host, mapped privately into each VM's memory after its RAM, each from a 2 MiB boundary | ~600 |
| `picobox-host` | the host's side but for the VMM: images, journals, live environments, and the kernel a VM boots | ~2,200 |
| `picobox-cli` | the `pbox` command over them, and `pbox-images`, its image commands (pull, load, build, gc, image, cp, ui), which `pbox` execs (`docs/running.md`) | ~300 |
| `picobox-ui` | `pbox ui`, a page over the live environments and recordings, and its assets (`docs/running.md`, "pbox ui") | ~500, and a page |
| `picobox-py` | the Python binding, `picobox.Env` and `picobox.Snapshot` over `picobox`'s client (`docs/running.md`, "Python") | ~300 |
| `tests/` | testing it, by tier (`./test.sh <tier>`): syscalls (test programs, `tests/syscalls/programs`, in the VM against what they give natively, `tests/syscalls/expected`; host checks those files still are the host's), commands of base images and applications (`tests/commands`, `tests/apps`: each case with its expected output), pbox's features (images' files and layers, live environments, branches, memory, the network), and the docs' and the core's size checks | ~3,300, and ~7,500 of test programs |

Lines of code are neither blank nor comments, as `tests/repo/size.rs` counts
them. `./test.sh` runs everything that must pass before a push, and
The benchmark harness measures it; the repository's rules say how to work here
and what is next.
