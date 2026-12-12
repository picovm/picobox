# Running: `pbox run`, the Python binding, files, images, and GUIs

`pbox` runs images as `docker run` does. It also keeps environments
alive for harnesses, as `docker run -d` and `docker exec` do, and
branches a live environment, copy-on-write, between two commands. This
page is how to use it. How a live environment and its branches work
inside (its server and init, the API socket, branch, snapshot,
checkpoint, restore, and replay to an index) is in
[environments.md](environments.md).

`pbox` is two binaries of one build (`cargo install --path picobox-host`
installs both, side by side): `pbox` runs, drives and reads
environments and serves every VM; `pbox-images` beside it has the
commands of images (pull, load, build, gc, image, and cp), which `pbox`
execs in its own place, as `pbox run` does for an image not here whole.
So the process a guest talks to links no TLS, HTTP, archive, or build
code. Both are linked statically and load no libraries, but
`pbox-images`' name lookup (a pull's registry) loads the host's NSS
modules, which must be of the glibc it was built with: on another host
its name lookup needs a matching glibc.

## Running an image

`pbox run` starts an image as `docker run` would: its config (read from
the data directory by `oci::config`; the kernel never sees it) gives
the entrypoint and command, which `--entrypoint` and the command line
override (`Config::argv`), and the rest of the run (`Config::run`, which
the tests use too): RAM (2 GiB, or `-m` as `512m` or `8g`; the image's files are
not in it, the files a run writes are), the
environment (the image's, each `-e K=V` setting K; init adds Docker's
defaults: [environments.md](environments.md#init)), and the working directory, which the boot block
passes to the kernel (created if missing). Destroying a VM takes
milliseconds, so `pbox run` exits first, a child tearing the VM down
after, so a harness reading the output until it closes doesn't wait out
the teardown.

The data directory's images go by `pbox gc` alone, the Nix way: `pbox
gc <image>` forgets the name, then sweeps the files no name reaches,
older format versions' among them ([images.md](images.md)).

`pbox --help` prints the commands, grouped; [environments.md](environments.md)
says what each of snapshot, branch, checkpoint, restore, and replay
makes. `pbox --version` prints the commit it was built from, `-dirty`
after it if built with uncommitted changes.

## Commands in an environment (`pbox exec`)

`pbox run -d` starts an environment and prints its name (it stays up
when its command ends; with `--idle` it runs none, not even the
image's); `pbox exec
<name> <command>...` runs a command in it, its output and errors apart,
and exits with the command's exit code (how it works:
[environments.md](environments.md)). Its flags are docker's:

- `-w <dir>`: the directory it runs in.
- `-e K=V`: runs the command under `env`, adding the variable.
- `-u <user>` (`--user`): runs it as that user, docker's syntax (`name`
  or `uid`, then `:group` or `:gid`), found in the image's /etc/passwd;
  one not found ends the command with 1 and docker's words.
- `-i`: sends `pbox exec`'s own stdin as it reads it; without, the
  command's stdin is empty.
- `-t`: runs it on a terminal of 24x80, whatever the local terminal's
  size (no workload resizes one), with TERM `xterm` unless the
  environment or an `-e` sets one (the client's TERM is never passed, as
  an image's terminfo may lack it). `-it` types on it from the local
  tty, put in raw mode (each key sent as it is typed, the guest's
  terminal echoing and making ^C a SIGINT) and restored on the way out,
  an error's, a panic's, and a SIGTERM's or SIGHUP's too (a SIGKILL's
  leaves it raw); with stdin no tty it fails as docker's, "the input
  device is not a TTY", exit 1. Keystrokes are input, journaled as any,
  so a terminal's session replays.
- `--index <file>`: writes the journal index after the command to the
  file (a decimal and a newline; nothing if pbox fails), not to the
  command's output or errors, which stay docker's; `pbox replay
  <journal> --at` that index is the environment as the command left it.
  The index counts the run's responses, so the same command from two
  clients may get different ones, each right for its journal.
- `--stat[=json]`: the guest's instructions meanwhile (below).

A command that can't start ends with Docker's codes: 2 for a directory
missing, 127 for a program not found, 126 for one that can't run. An
exec whose server went away mid-command fails, "the command ended
unfinished".

## A run's counts (`--stat`, `picobox-host/src/counts.rs`)

`pbox run --stat` and `pbox replay --stat` print, once the run is over,
what the host saw of it, on stderr (stdout is the program's), a line a
field, the value then its name, after a line `pbox stat:`, as `perf
stat` does; `--stat=json` prints the same fields as one JSON line, the
names its keys. Nothing is read from guest memory and the kernel has no
part in it. The fields, in order:

- `instructions`: the guest's, by the counter pbox opens on the vCPU's
  thread (`trace::timed_counter`, the count perf's `instructions:G`
  gives). Where it can't be opened
  (`kernel.perf_event_paranoid` above 1, no PMU, a container without
  perf events) the run is the same and it reads `unavailable` (JSON
  `null`). It leads a perf group whose one read gives `branches` too,
  and the time the group was enabled and the time it had the PMU's
  counters; it is not pinned: with more
  events on a CPU than it has counters (a host `perf stat` beside pbox)
  the kernel takes turns among them, and a count that lost its counter
  for a while reads `multiplexed` (JSON `null`, so a measurement
  fails rather than keep it), never a scaled or short number (a
  pinned one would read nothing once it lost its counter). It is opened
  only under `--stat`, as opening and reading it adds to a short run's
  time.
- `wall_us`: from the command's start (before the image is read) to
  the stat's printing (after the journal's flush).
- `started_unix_us`: that start on the host's clock (µs since the
  epoch, where other processes' logs are).
- `vm_us`: from the start to the run's own start: the image read, the
  VM made (its kernel copied in, KVM's VM, slots and vCPU), and the
  journal opened, before the counter is opened.
- `first_output_us`: from the start to the guest's first write to
  stdout (`counts::Counting`, around the host), left out if it wrote none.
- `branches`: the guest's retired branch instructions, the group's member
  (perf's `branches:G`); `unavailable` where the host has no such counter,
  and `multiplexed` with `instructions`.

Guest virtual time isn't among them: the host doesn't hold the guest's
clock. A replay counts the instructions as its run did, to about 1 ppm
(a host interrupt inside a `rep` string instruction counts it twice),
its parent's prefix too for a branch's journal, which it replays from
boot. `pbox
run -d` refuses `--stat`; `pbox exec --stat[=json]` prints the
`instructions` and `branches` lines alone, as above: the environment's
server opens the counters on its thread, the vCPU's, as it takes a counted EXEC (a flag
of the API socket's, `COUNTED`; init ignores it, and it is taken off
before the guest is given the EXEC, so a counted command's journal is
byte for byte an uncounted one's), and reads them once it has taken the
EXITED, sending them after the journal index in `EXITED`; an uncounted
exec opens none and its `EXITED` has no counts. They are the vCPU's guest
instructions and branches from just before the EXEC is handed to the guest to once
the host has taken the EXITED: everything the guest runs meanwhile, its
kernel's own instructions too (init, the entrypoint, any background
process), not the command's alone, and not the host's.

## A line per syscall (`--trace`)

`pbox run --trace` and `pbox replay --trace` print a line per syscall on
stderr, read from outside the guest: the VMM stops the guest at the
kernel's syscall entry and where it returns, and the host reads the line
from guest memory (`picobox-host/src/trace.rs`). So the kernel runs and
allocates the same traced or not: a journal recorded without it replays
the same with it. A line:

    <index> <time> <thread> <name> <arg0> <arg1> <arg2> = <result> ins <n>

- **index**: the journal's events before the syscall's entry. A syscall
  that asks the host for something (a read of stdin, a socket's) gets
  the journal's response at that index first, so a line joins its
  journal (`pbox journal -v` prints each response at its index), and
  `pbox replay <journal> --at <index>` stops just before that response.
- **time**: virtual, in ns ([time.md](time.md)).
- **thread**: the kernel's slot (its tid less one, until a slot is
  reused).
- **name**: x86-64's; a number with none prints as itself.
- **arguments**: the first three, in hex.
- **result**: in hex, an errno negative in decimal, or `wait` where the
  syscall must wait: each retry is a line of its own.
- **ins**: the guest's instructions from the entry to the line: the
  kernel's work for the call; for a line written at a switch, up to the
  switch.

A syscall that never returns (`exit_group`) has no line, and one that
blocks is printed at the switch to another thread. `pbox run -d` refuses
`--trace`: replay the environment's journal with it instead.

## Python (`picobox-py`)

`picobox` is a Python module over `picobox_host::env` (PyO3, the stable
ABI, one build for every Python from 3.9), so a Python harness drives
environments with the client `pbox` is, no protocol of its own:

- `picobox.run(image, args=[], *, memory=, publish=, journal=,
  name=, entrypoint=, console=, detach=False, timeout=None) -> Env`, `pbox
  run -d`'s flags (`memory` in bytes, or a size as `-m` takes it: `8g`;
  `publish` a free address by default, an address as `--publish` takes
  it, `False` for `--no-publish`);
  not up within `timeout` seconds, its `pbox` is killed and
  `picobox.Timeout` raised (not with `detach`, whose `pbox` forks);
  `picobox.start(image, *, ...)` the same with no command (`--idle`),
  run's keywords but `entrypoint`, up until stopped;
  `picobox.restore(path)` (`pbox restore <file>`) and
  `picobox.replay(journal, at=index)` (`pbox replay <journal>
  --at`), each a `Snapshot`, which lives until dropped or until this
  process ends;
- `Env.open(name)`, `.name`; `.exec(argv, cwd=None, env=None, stdin=b"",
  timeout=None, user=None, stat=False)` returns a `Result` (`stdout`, `stderr`, bytes;
  `exit_code`, the low byte as `pbox exec` exits with it; `index`,
  `--at`'s; `instructions`, with `stat`, `pbox exec --stat`'s count, an
  int, or None without `stat`, or where the count is unavailable or
  multiplexed); `.branch() -> Env` (a port its branch couldn't take on the host is
  served guest-only; the reason is not printed, only in its record's
  `unreachable`, as `picobox.list()` shows), `.branches(n) -> list[Env]`
  (n branches at one pause), `.snapshot() -> Snapshot`,
  `.checkpoint(name) -> path`, `.upload(local, path)`,
  `.download(path, local)`, `.write(path, data)` and `.read(path) ->
  bytes` (below, "Files in and out"), `.stop()`, and
  `with ... as env:`, which stops it; `Snapshot.branch() -> Env`, `.branches(n) -> list[Env]`, `.checkpoint(name) -> path`, `.stop()`, `.name`; `picobox.list()`,
  every environment and snapshot there is, this process's or not, a
  dict each: its record as `pbox ps --json` prints it ([environments.md](environments.md));
  `picobox.digest(image)`, the manifest digest (`sha256:<hex>`) a start
  of `image` runs, from the store's names, or None; `picobox.gc(image)
  -> int` (`pbox gc <image>`: the name forgotten and the files no name
  reaches removed, the bytes it removed; `Error` for an image not
  there); `picobox.__version__`, the package's version and the commit
  the module was built from (`pbox --version`'s) as a PEP 440 local
  label, `0.1.0+g1a2b3c4`, `.dirty` after it if built with uncommitted
  changes. `exec` with `env`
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
passes `--end-with` this process ([environments.md](environments.md)), so a Python process's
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
attached server once it is stopped. Everything else but `digest` and
`gc` (the store's) is a request on the API socket,
in the calling thread, with the GIL released.

Installed with `pip install ./picobox-py`, which builds it with maturin
(its pyproject.toml names the module `picobox`, the Rust lib being
picobox_py beside the crate `picobox-host`), into the harness's
environment; a harness can instead build it as an
artifact of its own build and put it on the PYTHONPATH, beside the tree's
`pbox`); `tests/features/python.rs` (the
features tier) builds the module as an artifact of the test and runs
each call against live environments, and a killed Python process's
end of its environments.

## Files in and out (`Env::upload`, `Env::download`, `Env::write`, `Env::read`, `pbox cp`: `picobox-host/src/env/transfer.rs`)

An assistant's uploads and results go over the command channel, with no
host mount, as commands of init's own binary, its tool modes
(`picobox-init/src/dump.rs` and `load.rs`: init sees its arguments,
where as pid 1 it has its name alone), so an image without sh, cat or
tar takes them (`files_in_and_out_without_the_image_s_tools`): `dump
<path>` writes the path's files to its stdout, `load <dir>` reads them
from its stdin into the directory, each an ordinary EXEC, its
cancellation and errors an exec's. What goes in is a command's stdin,
so the journal keeps it (a large upload, a large journal); what comes
out is output, not kept. The command reads its stdin straight from the
VM's, in large pieces; a small file in, by `write`, takes a fraction of
what `sh -c 'cat > "$1"'` does.

Both speak a stream of entries, each a head (`picobox_init::Head`), its
path, then its data, a head of zeros its end: our own format, as nothing
but our code reads it.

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
destination that is a directory: `Env::upload(local, path)` copies the host's file to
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
/etc/passwd takes them). A device or fifo is
skipped either way (on upload a socket too), an error naming it once the
rest is copied; a socket in the environment is left out of the dump, as
any is; a host's hard link is uploaded as a copy.
`Env::write(path, data)` and `Env::read(path)` are the two in memory,
with no host file: `write` loads one entry, the file `path`, root's,
0644, its mtime the host's now, replacing what is there (a symlink
too, not followed); `read` dumps
`path` and returns the file's bytes, a symlink followed (its target
dumped in turn, at most 40, Linux's limit), anything else an error (a
directory's only after its whole dump). A file of /proc or /sys reads
as `download` copies it, by the size statx gives: empty.
`pbox cp <name>:<path> <dest>` is `download`, into `<dest>` under the
path's own name if `<dest>` is a directory (but a `<path>/.`'s contents
into it), as `docker cp` out of a container.

## Building an image (`pbox build`, `picobox-host/src/oci/build.rs`)

`pbox build [-t <image>] [-f <Dockerfile>] [--build-arg K=V]...
[--no-cache] [-m <size>] <context>` makes an image from a Dockerfile as `docker
build` does, in pbox, with no docker. It prints the image's
digest (its RUNs' output goes to stderr) and names it `<image>` if `-t`
gives one; the Dockerfile is the context's unless `-f` names one. It
takes the instructions and forms agent benchmarks' Dockerfiles use
(multi-stage ones too) and refuses the rest with a message. `oci/build/dockerfile.rs`
reads a logical line an instruction (continuations joined, comments
dropped), its words split at whitespace outside quotes (`'...'` as it
is; `"..."` and a bare word with `$NAME` and `${NAME}` substituted from
the ARGs, the config's ENV over them); a RUN's heredocs after its
command (`cat > f <<'EOF'`) go to the shell with it, a `<<` in quotes
opening none (`python3 -c "print(1<<8)"`; `<<-`, which strips tabs, is
refused). In order:

- `FROM <image> [AS <name>]` (only ARGs before the first; a name used
  twice is refused, as BuildKit's): each FROM
  starts a stage, numbered from 0, a build of its own (its image so
  far, ARGs and WORKDIRs), the last one the image. `<image>` is an
  earlier stage's name (`AS` in any case, a name compared lowercased, as
  docker's), whose image is the base; `scratch`, no layers and an empty
  config; or else an image from the store, pulled if missing (as `pbox
  run` finds one), refused if its config has ONBUILD triggers (docker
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
  a RUN that writes more than it fails with ENOSPC (a large `apt-get
  install` can need more than 2 GiB: `a_build_takes_its_runs_memory`); the
  size is not in the cache's key, as BuildKit's isn't. A command that fails
  ends the build, its exit code in the message, its journal named there:
  the build's record is kept as `builds/failed/<build>/`, so the journal
  replays (`pbox replay`), running the command that failed again
  (`a_failing_run_keeps_its_journal`). Its changes are then the
  next layer (`Env::changes_then_stop`): `dump --changed /` writes only
  what lacks NODUMP ([files.md](files.md): what the run made or changed), and on
  stderr each changed directory's names, with their inode numbers and
  NODUMP; the host (`oci::changes`) makes the layer of them
  ([images.md](images.md)): whiteouts for the image's names gone from a changed
  directory, and, from its own copy of the image, what a rename or a
  move put at a new path (a renamed inode keeps NODUMP, so the dump has
  none of it): a file's data, or a directory and all the image has in
  it. Its files' times are the build's own, as docker's. The environment stops; its
  journal, `<line>.journal`, is in the build's record, a directory of
  its own under `builds/` until the build ends. (`env::start` forks,
  so no thread of the build's is left running: its execs have no
  input, and `Env::exec` makes a thread only for input.)
  A RUN is cached by BuildKit's rule: its key is the image so far (its
  manifest's digest: every layer before it, a COPY's files among them,
  and the config, so ENV, USER and WORKDIR), the command and its
  variables (the ARGs and ENV), not what the command fetches; so, as
  docker's, a cached step isn't run again when what it downloads has
  changed upstream (`--no-cache` runs every RUN, its entries kept).
  The cache is each build of pbox's own, `builds/cache/<b>/`, `<b>` its
  kernel's and init's digests, so a new kernel or init runs each step
  again, and a bare `pbox gc` removes other builds' caches.
  `<b>/<key>/` holds
  `entry`, the journal index after the command and the layer's digest
  and size, and `journal`, written aside
  and renamed once the layer is stored (one there stays). A hit runs
  nothing (no guest starts): the layer is reused and the journal linked
  into the record; if the layer has left the store (a gc, a `CHANGESET`
  bump), it is made again from the journal: the image it ran on put back
  in the store (`Building::cached`: a gc may have taken it, and a config
  changed since the last layer, by ENV or WORKDIR, was never stored),
  then its environment started from the journal replayed to the end of
  the command (`replay_run`, by `env::replay` as `pbox replay --at`) and
  its changes dumped again, the same digest, so the later steps' keys
  still match; a replay that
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
  (`/bin/` where `/bin` links to `usr/bin`, as a tool copied into
  `/bin/` is; a file onto a link to a file is written through it;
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
  symlinks. A source through the init layer's files (`/dev`, `/proc`, `/sys`,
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
history is written. Once the image is built its record goes (each RUN's
journal is the step cache's); a failed build's stays as
`builds/failed/<build>/`. Two builds of one Dockerfile differ in their
RUNs' file times, as docker's do. `pbox gc` keeps the failed records
and this build's step cache; it removes other builds' step caches
(above).

## Seeing a GUI program

A GUI program's display lives in the guest: an X server and a VNC server
on it (the desktops' Xvnc, both in one, on 5900; the Wine image's Xvfb and
x11vnc, with noVNC serving that to a browser on 6080). A guest's TCP
listener is also one on the host at its environment's address
([network.md](network.md)), which `pbox ls` shows: with 127.0.81.1 there, from a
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
The Wine image (Notepad++ under Wine) and the Linux desktops (Xfce 4.18
with Firefox ESR, and an Ubuntu 24.04 desktop with Mozilla's Firefox)
each run with `pbox run -d`, the desktops with `-m 4g`. As any local user reaches a guest's
listeners, the VNC server takes a password, which the host writes into
the guest's `/root/vnc-password` (`pbox exec -i`) before the server
starts: a guest's randomness is one stream from a fixed state
([time.md](time.md)), so a secret made inside a guest (a key, a token, a
password) is predictable to whoever knows the image and the run's
inputs, and secrets a guest needs come in from the host. What comes in
is input, kept in the journal, so `pbox` creates journals and
checkpoints for their owner alone (0600, whatever the umask). The
desktops take `-e SCREEN=WxH` (1280x800 without), `-e DPI=N` (96
without), and `-e VNC_PASSWORD=none`, which starts Xvnc with no
password, open to every local user. Their Firefox reaches the internet
as it starts (telemetry, updates, safe browsing: tens of MB, which a
recording keeps), unless the guest's DNS is first pointed at its own
loopback, where nothing answers (`echo nameserver 127.0.0.1 >
/etc/resolv.conf`).
A screenshot is taken in the guest and copied out:
`pbox exec <name> sh -c 'xwd -root -display :0 | xwdtopnm | pnmtopng > /tmp/shot.png'`
(the image's netpbm), then `pbox exec <name> cat /tmp/shot.png > shot.png`.
