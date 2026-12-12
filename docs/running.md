# Running: `pbox run`, the Python binding, files, images, and GUIs

`pbox` runs images as `docker run` does, keeps environments alive for
harnesses as `docker run -d` and `docker exec` do, and copies a live
environment, copy-on-write, between two commands. This page is how to
use it; how a live environment and its copies work (its server and
init, the API socket, branch, snapshot, checkpoint, restore, replay to
an index) is `environments.md`'s.

`pbox` is two binaries of one build (picobox-host's; `cargo install
--path picobox-host` installs both, side by side). `pbox` itself
(`src/bin/pbox.rs`) runs, drives
and reads environments: run, exec, branch, snapshot, checkpoint,
restore, replay, stop, ps, journal, report; it serves every VM.
`pbox-images` beside it (`pbox-images.rs`) has the commands of images:
pull, load, build, gc, image, and cp (`args.rs` the usage and the
parsing both share). `pbox` execs it in its own
place for those, with their arguments, and `pbox run` runs `pbox-images
local` for an image not here whole (`store::local`: not named here, or
with a layer not converted), then goes on: as `store::image`, it pulls
an image not named here, else converts the layers whose blobs a load
or a build left, pulling nothing. So a start of an image here
is one exec, as before, and the process a guest talks to links no TLS,
HTTP, archive or build code: 2.60 MB of text, against 5.50 MB
for the two in one, and a start and a branch no slower. The tests' `pbox` is the artifact
dependency's, which cargo keeps apart from `pbox-images`: both are
hard-linked into one directory (`picobox_tests::pbox`).

Both are linked statically (Cargo.toml's picobox-host profile: the
Python binding, a shared library, can't be) and load no
libraries as they start; only `pbox-images`' name lookup (a pull's
registry, a run's of an image not here too)
loads the host's NSS modules, which must be of the glibc it was built
with. So `pbox` runs where it was built (`cargo install` on the host);
on another host its name lookup needs a matching glibc.

## Running an image

`pbox run` starts an image as `docker run` would: its config (read from
the data directory by `oci::config`; the kernel never sees it) gives
the entrypoint and command, which `--entrypoint` and the command line
override (`Config::argv`), and the rest of the run (`Config::run`, which
the tests use too): RAM (2 GiB, or `-m` as `512m` or `8g`; files are
not in it), the
environment (the image's, each `-e K=V` setting K; init adds Docker's
defaults: below), and the working directory, which the boot block
passes to the kernel (created if missing). Destroying a VM takes
about 10 ms (KVM waits for RCU grace periods), so `pbox run` exits
first: a child inherits the VM and tears it down once every thread of
`pbox` is gone (a pidfd of it; on Linux 6.x a pidfd of a process is
readable once its whole thread group has exited, and KVM's huge-page
recovery thread is in that group: were the child gone before it,
`pbox`'s exit would wait out the teardown). The child runs at
`SCHED_IDLE` on any core its cgroup allows, not only `pbox`'s, whatever
`taskset` or `numactl` pinned `pbox` to: a timed run is pinned to one
core, and under a loop of runs the children piled up there.
The child shares `pbox`'s memory (`CLONE_VM`; a fork copied guest
RAM's page tables, 2 ms), and `pbox` closes its stdio before making
it, so a harness reading the output until it closes doesn't wait out
the teardown (`busybox echo` takes 5 ms end to end).

The data directory's images go by `pbox gc` alone, the Nix way: `pbox
gc <image>` forgets the name, then sweeps the files no name reaches,
older format versions' among them (`pbox gc --dry-run` to list them
first; `images.md`).

## A run's counts (`--stat`, `picobox-host/src/stat.rs`)

`pbox run --stat` and `pbox replay --stat` print, once the run is over,
what the host saw of it, on stderr (stdout is the program's), a line a
field, the value then its name, after a line `pbox stat:`, as `perf
stat` does; `--stat=json` prints the same fields as one JSON line, the
names its keys. Nothing is read from guest memory and the kernel has no
part in it. The fields, in order:

- `instructions`: the guest's, by the counter pbox opens on the vCPU's
  thread (`profile::timed_counter`, the count perf's `instructions:G`
  gives). Where it can't be opened
  (`kernel.perf_event_paranoid` above 1, no PMU, a container without
  perf events) the run is the same and it reads `unavailable` (JSON
  `null`). It is neither pinned nor grouped, and its read gives the
  time it was enabled and the time it had a PMU counter: with more
  events on a CPU than it has counters (a host `perf stat` beside pbox)
  the kernel takes turns among them, and a count that lost its counter
  for a while reads `multiplexed` (JSON `null`, so a measurement
  fails rather than keep it), never a scaled or short number (a
  pinned one would read nothing once it lost its counter). It is opened
  only under `--stat`: opening and reading it cost a cold `pbox run
  true` about 28 us, 1.6% of its 1.7 ms.
- `branches`: the guest's branches retired
  (`profile::BRANCHES`, perf's `branches:G`), by a counter opened as the instructions' is, and
  unavailable where it is. Branches repeat exactly from run to run, the
  instructions only to about 1 ppm: a host interrupt inside a `rep`
  string instruction counts it twice, where no branch retires twice
  (eight runs of one busybox loop).
- `wall_us`: from the command's start (before the image is read) to
  the stat's printing (after the journal's flush and the samples'
  write); `started_unix_us`, that start on the host's clock (µs since the
  epoch, where other processes' logs are); `vm_us`,
  from the start to the run's own start: the image read, the VM made (its
  kernel copied in, KVM's VM, slots and vCPU), the journal opened, and
  `--sample`'s profile started, before the counters are opened;
  `first_output_us`, from the start to the guest's first write to stdout,
  left out if it wrote none; `user_us`, `system_us`, and
  `max_rss_kib`, the process's `getrusage` (the vCPU runs on its main
  thread; guest RAM touched is in its resident peak).
- `hypercalls`, and `hypercalls_<kind>` for dial, listen, accept,
  recv, send, hangup, and poll: the calls the host answers or takes
  output from (`stat::Counting`, around the host; a SEND the kernel's
  console's too, with `--console`; the EXIT
  and a PANIC are the VMM's alone, so not among them; KVM's `io_exits`
  has every call).
- `stdin_bytes`, `stdout_bytes`, `stderr_bytes`, `net_sent_bytes`,
  `net_received_bytes`: from the output calls and the responses'
  results (a peek's bytes not counted).
- `kvm_exits`, `kvm_io_exits`, `kvm_mmio_exits`, `kvm_halt_exits`,
  `kvm_irq_exits`, `kvm_signal_exits`, `kvm_pf_taken` (the EPT faults
  KVM's MMU handled): KVM's own counters of the vCPU, read from its
  binary stats fd (`KVM_GET_STATS_FD`); one this KVM lacks is left out,
  all of them without the fd. These may differ run to run (host
  interrupts, signals); the branches, the calls, and the bytes are
  the same every run, the instructions to about 1 ppm (a counter that
  can't be read leaves its fields out, or the guest's counts
  unavailable: the exit stays the guest's).
- `journal_events` and `journal_bytes`, with `pbox run --journal`: its
  responses and its length.

Guest virtual time isn't among them: the host doesn't hold the guest's
clock. A replay counts as its run did (the same responses), its parent's
prefix too for a branch's journal, which it replays from boot. `pbox
run -d` refuses `--stat`; `pbox exec --stat[=json]` prints the
`instructions` line alone, as above: the environment's server opens the
counter on its thread, the vCPU's, as it takes a counted EXEC (a flag
of the API socket's, `COUNTED`; init ignores it, and it is taken off
before the guest is given the EXEC, so a counted command's journal is
byte for byte an uncounted one's), and reads it once it has taken the
EXITED, sending it after the journal index in `Exited`; an uncounted
exec opens none and its `Exited` has no count. It is the vCPU's guest
instructions from just before the EXEC is handed to the guest to once
the host has taken the EXITED: everything the guest runs meanwhile, its
kernel's own instructions too (init, the entrypoint, any background
process), not the command's alone, and not the host's.

## Python (`picobox-py`)

`picobox` is a Python module over `picobox_host::env` (PyO3, the stable
ABI, one build for every Python from 3.9), so a Python harness drives
environments with the client `pbox` is, no protocol of its own:

- `picobox.run(image, args=[], *, memory=, publish=, journal=, cwd=,
  name=, entrypoint=, console=, detach=False, timeout=None) -> Env`, `pbox
  run -d`'s flags (`memory` in bytes, or a size as `-m` takes it: `8g`;
  `publish` a free address by default, an address as `--publish` takes
  it, `False` for `--no-publish`);
  not up within `timeout` seconds, its `pbox` is killed and
  `picobox.Timeout` raised (not with `detach`, whose `pbox` forks); `picobox.restore(path)` (`pbox restore <file>`) and
  `picobox.replay(journal, at=index)` (`pbox replay <journal>
  --at`), each a `Snapshot`, which lives until dropped or until this
  process ends;
- `Env.open(name)`, `.name`; `.exec(argv, cwd=None, env=None, stdin=b"",
  timeout=None, user=None, stat=False)` returns a `Result` (`stdout`, `stderr`, bytes;
  `exit_code`, the low byte as `pbox exec` exits with it; `index`,
  `--at`'s; `instructions`, with `stat`, `pbox exec --stat`'s count, an
  int, or None without `stat`, or where the count is unavailable or
  multiplexed); `.branch() -> Env` (a port its copy couldn't take on the host is
  served guest-only; the reason is not printed, only in its record's
  `unreachable`, as `picobox.list()` shows), `.branches(n) -> list[Env]`
  (`pbox branch --copies`), `.snapshot() -> Snapshot`,
  `.checkpoint(name) -> path`, `.read(path) -> bytes`, `.write(path,
  data, mode=0o644, user=None)`, `.upload(local, path, user=None)` and
  `.download(path, local)` (below, "Files in and out"), `.stop()`, and
  `with ... as env:`, which stops it; `Snapshot.start() -> Env`, `.checkpoint(name) -> path`, `.drop()`, `.name`; `picobox.list()`,
  every environment and snapshot there is, this process's or not, a
  dict each: its record as `pbox ps --json` prints it (`environments.md`);
  `picobox.digest(image)`, the manifest digest (`sha256:<hex>`) a start
  of `image` runs, from the store's names, or None; `picobox.gc(image)
  -> int` (`pbox gc <image>`: the name forgotten and the files no name
  reaches removed, the bytes it removed; `Error` for an image not
  there); `picobox.commit()`, the commit the module was built from, as
  `pbox --version` says its own. `exec` with `env`
  runs the command under `env K=V...`, as `pbox exec -e`; an argument
  (or `cwd`) of 128 KiB or more is `OSError` E2BIG, as `pbox exec`'s
  execve refuses it; past `timeout` seconds the environment is stopped
  (nothing ends a command alone) and `picobox.Timeout` raised, the limit
  `Env::exec`'s deadline (its socket's read timeout, and checked
  before each read, so a command that never stops writing ends too), on
  the caller's thread. A start's
  or (of an environment this process started) a command's `Timeout`
  says what each thread of the `pbox` serving it was doing (its state,
  kernel wait, and CPU ticks, from /proc), read before it is ended.
- Errors: `picobox.Error` (a `RuntimeError`) for a start that failed
  (`pbox`'s error), an environment not there or ended ("no such
  environment", "the command ended unfinished"), and `picobox.Timeout`
  (an `Error`); `OSError`, with its errno, for the rest of the socket's
  and files' errors, but `read`'s, `write`'s, `upload`'s, `download`'s and
  `gc`'s, which are `Error`s (a copy's with init's message). From `exec`, an `Error` (a `Timeout` too) carries
  `stdout` and `stderr`, bytes, as far as the command's had come: what
  an agent reads next.

A start spawns `pbox` (`pbox run -d`, `pbox branch`), never a fork: a
fork inside a Python process of many threads could deadlock its child
on a lock another thread held. The `pbox` is `PICOBOX_PBOX`'s, else
one beside the module, else the PATH's. Unless `detach=True`, the start
passes `--end-with` this process (`environments.md`), so a Python process's
environments, and their branches and snapshots, end when it does, a
crash inside `with picobox.run(...)` too; `restore` and `replay` pass
it as well, so their snapshots and their branches end with it; a detached one lives on, as
`pbox run -d`'s does, until it is stopped. Copies outlive what they
were copied from (a step back: branch the snapshot, then stop the old
environment) and end with the Python process too. The kernel signals a
server when the thread that spawned it ends, not the process, so every
start is spawned by one thread of the module's that never ends
(asyncio's pool threads do: the signal is what ends a server busy with
a command, which its idle wait wouldn't see); the binding waits for an
attached server once it is stopped. Everything else but `gc` and
`commit` (the store's, and the build's) is a request on the API socket,
in the calling thread, with the GIL released.

Built for Python with `uv tool run maturin build --release -m
picobox-py/Cargo.toml` (its pyproject.toml names the module `picobox`, the
Rust lib being picobox_py beside the crate `picobox-host`; a wheel in
target/wheels; `uv pip install` it
into the harness's environment; a harness can instead build it as an
artifact of its own build and put it on the PYTHONPATH, beside the tree's
`pbox`); `tests/features/python.rs` (the
features tier) builds the module as an artifact of the test and runs
each call against live environments, and a killed Python process's
end of its environments.

## Files in and out (`Env::read`, `Env::write`, `Env::upload`, `Env::download`, `pbox cp`: `picobox-host/src/env/dump.rs`)

An assistant's uploads and results go over the command channel, with no
host mount, as commands of our init's own binary, its tool modes
(`picobox-init/src/dump.rs` and `load.rs`: init sees its arguments,
where as pid 1 it has its name alone), so an image without sh, cat or
tar takes them (`files_in_and_out_without_the_image_s_tools`): `dump
<path>` writes the path's files to its stdout, `load <dir>` reads them
from its stdin into the directory, each an ordinary EXEC, its
cancellation and errors an exec's. What goes in is a command's stdin,
so the journal keeps it (a large upload, a large journal); what comes
out is output, not kept. The command reads its stdin straight from the
VM's, in large pieces (50 MB, 1 s in and 0.3 s out with cat). A 4 KiB
file in, `write`, takes 104 us in python:3-slim and 108 us in
busybox, where `sh -c 'cat > "$1"'` took 390 and 372 (medians of 300
interleaved rounds).

Both speak the file stream (`picobox_init::Head`, which init and the host
share), our own format, as nothing but our code reads it: an entry is a
head of 33 bytes (its kind, a byte: `f` a file, `d` a directory, `l` a
symlink, `h` a hard link, `o` a device or fifo, its path alone; its mode's
permission bits, uid and gid, u32s; its mtime in seconds, a u64, one
before 1970 as 1970; its path's length, a u32; its data's, a u64; all
little-endian), its path (no leading `/`), then its data: a file's
bytes, a symlink's target, a hard link's first name (an earlier entry's
path); a directory's or an `o`'s none. A head of zeros (kind 0) ends it
(`dump_writes_the_stream`).

`dump [--changed] <path>` writes the entries under the path, parents
first, named by their paths without the leading `/` (`dump /d` gives
`d`, `d/a`, ...; `/` itself is no entry): without `--changed`,
everything; with it, only what lacks statx's NODUMP, what the run made or
changed (`files.md`). Files, directories, symlinks, devices and fifos (their
paths alone: no reader copies one, and `pbox image`'s layer, as a pulled
one's, has none), and an inode's later names as hard links to its first (by inode, in the
walk's order); sockets, xattrs and holes are left out (a hole is zeros).
/proc, /dev and /sys, the kernel's, are skipped. With `--changed`, each
changed directory's names go to stderr, for the host's deletions and
renames: its path from `/`, then a record an entry, `<inode> <d or -> <name>` (`d` for NODUMP, the image's
unchanged; the inode in decimal), every name in it (the root's proc,
dev and sys too); each record NUL-ended (a name may hold a newline),
and nothing else written there; a deleted name is in no record
(`dump_changed_writes_the_changes`). The output goes in 64 KiB writes.

`load <dir>` makes the directory and its missing parents (as `mkdir
-p`), then each entry under it: a file or a symlink replaces what is at
its path, a directory there keeps what is in it and takes the entry's
mode; each of its entry's mode (whole, past the umask) and mtime, owned
by whoever runs it, so root's unless the exec names a user (a name or
`uid:gid`, found in the image's /etc/passwd as a USER is). Any other
kind fails it. Either tool's error (a path that vanished, one past
4,096 bytes, a stream cut short, a write that fails) ends it,
`/pbox-init: <path>: errno <e>` on stderr and exit code 1; a bad usage,
code 2.

On the host, as docker cp copies but with no rule of its own for a
destination that is a directory: `Env::read(path)` is a file's bytes
(`dump <path>`'s one entry, which must be a file); `Env::write(path,
data, mode, user)` writes one (an entry of the file, `load` of its
directory); `Env::upload(local, path, user)` copies the host's file to
the file `path`, or a directory's contents into the directory `path`
(each entry's mode and mtime the host's, a symlink as a link, never
followed; a directory's own entry sent twice, first writable, so a user
who isn't root fills even a read-only one, then of its mode and mtime);
`Env::download(path, local)` the environment's file to the file
`local`, or a directory's contents into the directory `local`, made if
missing (a `path` ending in `/.` follows a symlink there to its directory) (`unpack`: modes and mtimes the entries', a directory's set once
all in it is written, so one without write permission is filled first;
symlinks and hard links as links; nothing goes outside `local`: an
entry through a symlink the stream made, or with `..`, fails the copy).
The dumps and loads run as root (uid 0, so an image with no
/etc/passwd takes them) unless a user is named. A device or fifo is
skipped either way (on upload a socket too), an error naming it once the
rest is copied; a socket in the environment is left out of the dump, as
any is; a host's hard link is uploaded as a copy.
`pbox cp <name>:<path> <dest>` is `download`, into `<dest>` under the
path's own name if `<dest>` is a directory (but a `<path>/.`'s contents
into it), as `docker cp` out of a container.

## An image of an environment (`Env::image`, `pbox image`)

`pbox image <name> <image>` is as `docker commit`: it names `<image>` an
image of the environment's files, its image with one layer more, of
what its run changed, and prints its digest; `pbox run <image>` runs it.
It branches the environment and runs `dump --changed /` in the copy,
which writes only what lacks NODUMP (`files.md`: what the run made or
changed), and on stderr each changed directory's names, with their
inode numbers and NODUMP; the copy stops after, and the environment goes
on untouched. The host (`oci::changes`) makes the layer of them
(`images.md`): whiteouts for the image's names gone from a changed
directory, and, from its own copy of the image, what a rename or a move
put at a new path (a renamed inode keeps NODUMP, so the dump has none of
it): a file's data, or a directory and all the image has in it. The base
image is the one the environment's record names (`pbox ps`'s), resolved
when the image is made.

## Building an image (`pbox build`, `picobox-host/src/build.rs`)

`pbox build [-t <image>] [-f <Dockerfile>] [--build-arg K=V]...
[--no-cache] [-m <size>] <context>` makes an image from a Dockerfile as `docker
build` does, in pbox, with no docker. It prints the image's
digest (its RUNs' output goes to stderr) and names it `<image>` if `-t`
gives one; the Dockerfile is the context's unless `-f` names one. It
takes the instructions and forms the benchmarks' Dockerfiles use (all
345 of Aider Polyglot's and TUA-Bench's parse; multi-stage ones too)
and refuses the rest with a message. `build/dockerfile.rs`
reads a logical line an instruction (continuations joined, comments
dropped), its words split at whitespace outside quotes (`'...'` as it
is; `"..."` and a bare word with `$NAME` and `${NAME}` substituted from
the ARGs, the config's ENV over them); a RUN's heredocs after its
command (`cat > f <<'EOF'`) go to the shell with it, a `<<` in quotes
opening none (`python3 -c "print(1<<8)"`; `<<-`, which strips tabs, is
refused: none of them uses it). In order:

- `FROM <image> [AS <name>]` (only ARGs before the first; a name used
  twice is refused, as BuildKit's): each FROM
  starts a stage, numbered from 0, a build of its own (its image so
  far, ARGs and WORKDIRs), the last one the image. `<image>` is an
  earlier stage's name (`AS` in any case, a name compared lowercased, as
  docker's), whose image is the base; `scratch`, no layers and an empty
  config; or else an image from the store, pulled if missing (as `pbox
  run` finds one), whose line, reference and resolved digest go in the
  record (`from`), refused if its config has ONBUILD triggers (docker
  runs them). At the next FROM a stage's image is stored and converted;
  each stage's image so far is named `localhost/pbox-build/<build>-<n>`
  (below) until the build ends, so only `-t` names an image the build
  made. Every stage is built, as docker's legacy builder does (BuildKit
  skips those the last doesn't need); `--target` and BuildKit's platform
  ARGs (`TARGETARCH`, ...) wait for a task that needs them.
- `RUN <command>` (the shell form by `/bin/sh -c`, or the exec form):
  the image so far is stored and converted (as a pull's) and started as
  an environment, the command run in it by an exec with the ARGs and the
  config's environment, in WORKDIR (init makes it if missing), as the
  Dockerfile's USER so far (the exec's user), with `-m`'s RAM (`pbox
  run`'s; its default without), which holds the files it writes too: so
  a RUN that writes more than it fails with ENOSPC, as TUA-Bench's
  apt-get installs did in 2 GiB (`a_build_takes_its_runs_memory`); the
  size is not in the cache's key, as BuildKit's isn't. A command that fails
  ends the build, its exit code in the message, its journal named there:
  the build's record is kept as `builds/failed/<build>/`, so the journal
  replays (`pbox replay`), running the command that failed again
  (`a_failing_run_keeps_its_journal`). Its changes are then the
  next layer, as `pbox image`'s (`Env::changed`, `oci::changes`), its
  files' times the build's own, as docker's. The environment stops; its
  journal, `<line>.journal`, is the build's record. (`env::start` forks,
  so no thread of the build's is left running: its execs have no
  input, and `Env::exec` makes a thread only for input.)
  A RUN is cached by BuildKit's rule: its key is the image so far (its
  manifest's digest: every layer before it, a COPY's files among them,
  and the config, so ENV, USER and WORKDIR), the command and its
  variables (the ARGs and ENV), not what the command fetches; so, as
  docker's, a cached step isn't run again when what it downloads has
  changed upstream (`--no-cache` runs every RUN, its entries kept).
  The cache is each build of pbox's own, `builds/cache/<b>/`, `<b>` its
  kernel's and init's digests (`store::step_cache`), as they replay its
  journals: another build's entry is never read (an older journal format
  panicked a replay), so a new kernel or init runs each step again, and a
  bare `pbox gc` removes other builds' caches. The key covers the kernel
  and init, not the host's journal format: a change to that format makes
  the step cache's journals unreadable ("not a journal" when a cached
  RUN's layer is remade), so delete `builds/cache` with it, in every
  store a build of pbox with the old format wrote to: the user's data
  directory, the tests' store (`picobox-test-store` beside its real path,
  which `tests/data.sh` shares across every tree on the host), and any
  tree's own `PBOX_DATA`.
  `<b>/<key>/` holds
  `entry`, the journal index after the command and the layer's digest
  and size, and `journal`, written aside
  and renamed once the layer is stored (one there stays). A hit runs
  nothing (no guest starts): the layer is reused and the journal linked
  into the record; if the layer has left the store (a gc, a `CHANGESET`
  bump), it is made again from the journal (`replay_run`, below), the
  same digest, so the later steps' keys still match; a replay that
  fails fails the build (the cache lied): the journal is the cache, the
  layer a cache of it, so a gc that takes a layer costs only a replay. A COPY is cached
  by the image so far and its files' names, modes and contents (their
  tar with every time 0), not their times, so a new checkout of the same
  files is a hit, its layer the earlier one with the times its files had
  then, as docker's; its `entry` is the layer's digest and size alone, and
  one whose layer has left the store is made again from the context. So
  Dockerfiles that share a prefix build it once.
- `COPY <src>... <dest>`: a layer the host makes from the context
  (`oci::host_files`), no guest; more than one `<src>` needs a `<dest>`
  ending in `/`, as docker's. A directory's contents go into `<dest>`;
  a file goes to `<dest>`, or into it if it ends in `/` or `.`, or is a
  WORKDIR or a directory of the image. A relative `<dest>` is from
  WORKDIR, and is found through the image's symlinks, as docker's
  (`/bin/` where `/bin` links to `usr/bin`, as Terminal-Bench 2's uv is
  copied; a file onto a link to a file is written through it;
  `a_copy_through_a_symlink`);
  directories made for it are 0755, root's. Entries are root's,
  keep their file's mode and time, and go in name order; symlinks under
  a directory stay symlinks, and a source must resolve inside the
  context (a symlink is copied by its own name).
- `COPY --from=<source> <src>... <dest>`: the same, from `<source>`'s
  image: an earlier stage, by name or number (a number that is none is
  an error, as docker's), its image as the stage ended; or else, as
  docker treats a name that is no stage, an image from the store,
  pulled if missing, in the record's `from`. Each `<src>` is a path from
  the image's root (not its WORKDIR), its symlinks followed; the layer
  is a tar the host writes from the image's blocks and metadata
  (`oci::image_files`), each entry keeping its owner, mode and time
  there, hard links within it links, symlinks under a directory
  symlinks. A source through our layer's files (`/dev`, `/proc`, `/sys`,
  `/etc/hosts`, `/etc/resolv.conf`, `/pbox-init`, or a directory holding
  one, `/etc` or `/`) is refused, and so is one with a `..`:
  a stage's metadata has ours over the image's, where docker's has the
  image's own. Cached by the image so far, the source image's manifest
  digest (every layer of it) and what goes where, not the files'
  contents (BuildKit's key, which would read the tree twice every
  build: the digest is the same whenever the stage was itself a hit);
  its `entry` as a COPY's, its layer made again from the source image if
  the store lost it.
- `ENV K=V...`, `ARG K[=V]...` (`--build-arg`'s value, else its default,
  else empty; docker's scope: an ARG before the first FROM is global,
  seen on FROM lines, and in a stage only once it declares the name,
  given the global's value unless it has a default of its own; a
  stage's ARGs end with it), `WORKDIR`, `USER`,
  `ENTRYPOINT` (which drops the base image's CMD, as docker's does): the
  config.
- Refused with a message: FROM's flags (`--platform`), COPY's flags
  but `--from` (`--chown`, `--chmod`, `--link`, `--parents`,
  `--exclude`), wildcards in a COPY source, RUN's flags
  (`--mount`), a heredoc alone or outside RUN, `${NAME:-word}` and other
  `${...}` forms, a `.dockerignore`, and every other instruction (`ADD`,
  `CMD`, `LABEL`, `HEALTHCHECK`, ...).

As each step adds a layer, the stage's image so far (its config and
manifest, its layers not yet converted) is named
`localhost/pbox-build/<build>-<n>`, `<n>` the stage's number, so that no
`pbox gc` at once takes what the build has made; every such name is
forgotten as the build ends (the stages' manifests stay in the store,
unnamed, until a gc). The config's `created` stays the base's; no
history is written. The
record ends in `builds/<manifest hex>/` in the data directory (a build of
the same image replaces it; one that fails, `builds/failed/<build>/`):
`from`, a line for each image a FROM or COPY --from pulled or found
(`<line> <reference> sha256:<hex>`); and `runs`, every stage's steps
that `--replay` makes again, in the file's order, a line each: for a
RUN the journal index after its command, its layer's digest, and its
journal, `<line>.journal`, beside the image it ran on
(`<line>.manifest`, `<line>.config`: unnamed in the store, so `pbox gc`
may take them); for a COPY --from `copy`, its layer's digest, and its
line, beside its source image the same way and `<line>.copy`, a JSON
list of each source's path in that image and its target (layer paths,
without the root's `/`). Line numbers are unique across stages, so the
names don't collide. A build is reproduced exactly by replaying them,
whatever its commands fetched and whenever they ran: `pbox build
--replay sha256:<hex>` (`build::replay`) puts each step's image back in
the store; for a RUN (`replay_run`) starts its environment from its
journal replayed to the end of the command (`env::replay`, as `pbox
replay --at`) and dumps its changes again; for a COPY --from
(`replay_copy`) copies its files again from the source image, whose
own RUNs' layers the lines before made again; and checks each layer's
digest is the build's (`a_dockerfile_builds_and_replays`,
`builds_share_their_steps`, `a_multi_stage_build`). A layer from the
context or a base image must still be in the store. Two builds of one
Dockerfile differ in their RUNs' file times, as docker's do. `pbox gc`
keeps the records and this build's step cache; it removes other builds'
step caches (above).

## Seeing a GUI program

A GUI program's display lives in the guest: an X server and a VNC server
on it (the desktops' Xvnc, both in one, on 5900; the Wine image's Xvfb and
x11vnc, with noVNC serving that to a browser on 6080). A guest's TCP
listener is also one on the host at its environment's address
(`network.md`), which `pbox ls` shows: with 127.0.81.1 there, from a
laptop `ssh -L 5900:127.0.81.1:5900 <dev machine>` and a VNC client at
localhost:5900 show a desktop (for the Wine image, `ssh -L
6080:127.0.81.1:6080` and http://localhost:6080/vnc.html). Each `pbox run -d` and each branch takes the first address
from 127.0.81.1 to 127.0.255.255 that no live environment holds
(`env/start.rs`'s `free_address`); `pbox run -d --publish 127.x.y.z` names one, in 127/8
but not 127.0.0.0/24 (127.0.0.1 is where the host's services are, out
of a guest's reach), and no other live environment's (`hold_address`).
A UDP socket bound at its port 65535 holds an address, freed as the
environment's process ends, so a stopped environment's is free again.
With `--no-publish` an environment's servers are its own: no host
listeners, so benchmark runs on a shared host stay apart (with
`--publish` too, or either twice, `pbox run` exits 2, as for an unknown
option).
Otherwise an environment's servers are on the host's loopback, where every
local user of the host reaches them (below): on a shared machine, start
environments with `--no-publish`, a harness reaching its guest through exec.
A Wine image is such a program, Notepad++ under Wine, run with
`pbox run -d --publish`. Its command starts Xvfb, waits until it takes
connections (Notepad++ started before that exits, "nodrv_CreateWindow"),
then openbox, `x11vnc -noshm -localhost -rfbauth`, websockify on
0.0.0.0:6080, and Notepad++. Every guest listener is on the host's
loopback at the environment's address, where any local user can reach
it: x11vnc's `-localhost` keeps it to the guest's loopback, but that
listen is the host's too, so its 5900 is reached there beside noVNC's
6080. So the VNC server takes a password, which the host writes into the guest's `/root/vnc-password`
(`pbox exec -i`); x11vnc starts once it is there. A guest's randomness
is one stream from a fixed state (`time.md`), so a secret made inside a guest
(a key, a token, a password) is predictable to whoever knows the image
and the run's inputs: secrets a guest needs come in from the host. What comes in
is input, kept in the journal, so `pbox` creates journals and
checkpoints for their owner alone (0600, whatever the umask).
The window manager is for Wine: without one, winex11 waits up to 2 s
for a WM_STATE change only a window manager sends.
A Linux desktop image runs the same way: Xfce 4.18 (its
session, xfwm4, the panel, xfdesktop, on a D-Bus session bus) and
Firefox ESR opening a local page, then a site, run with `-m 4g` and
otherwise started as the Wine image is (each with an address of its own),
but for its display: TigerVNC's Xvnc, the X server and VNC server in one,
on :0 and port 5900, with no noVNC or websockify in the guest (a browser
sees it through noVNC and websockify run on the host); the password goes
in before it starts, as Xvnc takes it then. xfwm4 runs without its
compositor: one coming up after Firefox's window has Firefox reset its
renderer, after which the window stays black or empty. An Ubuntu 24.04
desktop image runs the same start script,
its `$BROWSER` Mozilla's Firefox and no `$SITE`.
Both desktops take `-e SCREEN=WxH` (1280x800 without), `-e DPI=N` (96
without: Xvnc's and Xfce's Xft/DPI, so text and widgets grow on a small
screen), and `-e VNC_PASSWORD=none`, which starts Xvnc with no
password (`-SecurityTypes None`) instead of waiting for one; but every guest listener
is on the host's loopback, and a shared host has several local
users, so a desktop without a password is open to every one of them.
The desktops' Firefox reaches the internet as it starts, unless told
not to: its background services (telemetry, updates, safe browsing)
resolve names at the image's resolver (8.8.8.8) and fetch over TLS,
tens of MB, which a recording keeps. A recorded session first points the guest's DNS at its own
loopback, where nothing answers (`echo nameserver 127.0.0.1 >
/etc/resolv.conf` before start.sh), and gives Firefox a profile
with its background services off.
A screenshot is taken in the guest and copied out:
`pbox exec <name> sh -c 'xwd -root -display :0 | xwdtopnm | pnmtopng > /tmp/shot.png'`
(the image's netpbm), then `pbox exec <name> cat /tmp/shot.png > shot.png`.
