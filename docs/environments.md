# Environments: the server, branches, snapshots, and checkpoints

This document describes how live environments work inside `pbox`: the serving
process, the API socket, and the operations that copy or persist environment
state (branch, snapshot, checkpoint, restore, and replay to an index). For CLI
usage and flags, see [running.md](running.md).

## Live environments (`picobox-runtime/src/env/`)

Agent harnesses typically start a long-lived container and run a sequence of
commands in it, much like `docker run -d` and `docker exec`. `pbox` mirrors
those flags (`run -d --name -w -e --rm`, `exec -w -e`, `stop`, `rm -f`).

`pbox run`, `pbox run -d` and API run requests share image lookup, pull on demand and command preparation in `picobox/src/bin/run.rs`. The CLI checks flag combinations before image lookup. A foreground run connects the VM to the terminal and exits with the guest. Detached and API launches share the server startup path in `picobox-runtime/src/env/start.rs`.

### Server lifecycle and ownership

`pbox run -d` forks a serving process that boots the VM, binds its API socket
at `run/<name>.sock` in the data directory, and prints the environment name
once the VM is ready. The server detaches immediately so callers reading
`pbox run -d`'s stdout see EOF right away:

- Its stdio is redirected to `/dev/null`.
- It runs in its own process group, so `Ctrl-C` to the caller's group does not
  signal it.
- All inherited file descriptors are closed so callers' locks (such as `flock`)
  are not held open.
- `pbox` raises its soft `RLIMIT_NOFILE` to the hard limit, since each guest
  socket uses two host file descriptors.

Passing `--end-with <pid>` (used by the Python binding and `pbox build` `RUN`
steps) ties an environment—and every branch and snapshot derived from it—to
that owner process. Every server watches the same process through a pidfd.
Owner exit wakes an idle server or one waiting for command input. At the
next control read, init sees EOF. A snapshot exits at its request wait.
This is cooperative. A guest spinning without a control read, a blocked
host operation or an unfinished replay can outlive its owner. `pbox replay <journal> --at`,
`pbox branch <journal> --at` or `<file>`, and `pbox restore <file>` accept
`--end-with` as well; without it, a snapshot lives until explicitly stopped.

With `--console`, kernel console output goes to `run/<name>.console`.

### Client API and command execution

The Rust SDK (`picobox`) and Python extension (`picobox-py`) share
`picobox-client`. It owns socket handles, framing, command I/O, file
transfers and the registry of local servers. The guest, KVM and image
tools live in separate processes. Rust callers can use `picobox-client`
directly or depend on `picobox` with `default-features = false` to skip
building those tools. The default features build both binaries.

`Run::start`, `branch(path, at)` and `snapshot(path, at)` start servers
via `pbox api` on PATH with this process as owner. Pass `None` for a
checkpoint or `Some(index)` for a journal.

A handle knows whether its process made the server. One from a start, a
branch or a snapshot stops it when dropped (an `Env`'s last clone), killing
it if it doesn't take the stop, and reaping it if it is a child. In a
process forked from the maker it stops nothing. A handle found by name
(`Env::open`) stops its server only by `Source::stop`.

`Source::keep` lets an owned in-memory branch or snapshot run after the
handle drops, as `pbox branch` and `pbox snapshot` do. It consumes the
handle and returns an error for any other source. Keep the handle itself
for a direct child (including a server started from a file) so the client
can reap it.

The calling thread spawns the server directly and can return or exit
while the environment runs. The client kills and reaps the child on
startup timeout or interruption, including during replay.

The server side lives in `picobox_runtime::env`. It boots, records,
forks and resumes VMs. A single-threaded launcher can serve the VM
itself (`ServerMode::Child`) or fork a background server
(`ServerMode::Detached`). Both print the name on readiness. Only a client
that needs a handle opens the socket by name.

- `run` (`pbox run -d`) starts an `Env`. A `Saved` identifies a checkpoint
  file or, with an index, a journal prefix. Its `branch` starts an `Env`
  directly. Its `snapshot` keeps a frozen server for repeated branches
  (`pbox restore` or `pbox replay --at`).
- `Env` (`Env::open`, `run/<name>.sock`) runs commands (`exec`) and takes
  snapshots (`snapshot`).
- `Snapshot` (`Snapshot::open`, `run/<name>.snap`) runs no command, so `pbox
  exec` on a snapshot name reports no such environment.
- `Source` is the trait of both: `name`, `branch` and `branches` (returning
  `Env`s), `checkpoint`, and `stop`.
  `open` finds either by its name.

A handle holds the socket's file open (`O_PATH`) and connects through
`/proc/self/fd`, so it reaches the server it was opened to or, once that has
gone, none: never a later one of the same name. It costs the client one fd.

`pbox exec`, `pbox branch`, `pbox checkpoint`, and `pbox stop` are CLI
wrappers around these requests (`branch`, `checkpoint`, and `stop` accept
either an environment or snapshot name). Python opens a connection per request through its held socket file.

An `exec` request sends the command and reads output while feeding stdin.
The client sends `Stdin::Bytes` up to one frame (64 KiB) with the request.
Only a partial write, larger input or `Stdin::Stream` needs a sender thread.
The server reuses one buffer for EXEC, stdin and signals. It reads the
header first, then just that message. While init feeds stdin into a pipe,
a following signal can still pass through. Another stdin payload waits for
acknowledgement. The server releases oversized buffers at command exit.
The reply carries stdout and stderr chunks in deterministic write order,
followed by the exit code and the post-command journal index. Because commands arrive over
VM stdin and return over VM output, `--journal` records live environments like
any other run, and `pbox replay` replays them without a server
([journals.md](journals.md)).

### Idle behavior, background jobs, and stopping

An environment stays alive until `pbox stop`, regardless of whether its initial
command exits. Unlike Docker, no dummy `sleep` process is needed: `pbox run -d
python:3-slim` stays up even though `python3` exits immediately. With
`--entrypoint ''` and no arguments (or a distroless image with no entrypoint),
init starts no initial command. Python's `picobox.create(image)` uses the same
`run` request with an empty entrypoint and no arguments.

Commands execute one at a time in arrival order:

- **Between commands:** Init reads `CONTROL`, gets `-EAGAIN`, and waits in
  `POLL`. Background jobs (entrypoints, tmux panes, daemons) continue running
  in real time. If the guest stays idle for 1 s with no command, the host
  reclaims its free memory ([memory.md](memory.md)). `pbox run -i` uses the
  same idle `POLL`.
- **Busy background jobs:** Every 10 ms of virtual time (1,000 syscalls), the
  scheduler polls awaited channels with a zero timeout so pending requests can
  wake init. A busy loop that makes no syscalls blocks new commands, branches,
  snapshots, checkpoints, and graceful stops until `pbox stop` kills the VM.
- **Background output:** Anything a background job writes to the console
  between commands is delivered with the next command's output.

When a client stops an environment with `pbox stop`:

1. The client waits up to 10 s (`TAKEN_WITHIN`) for the server to accept the
   request (`reply::TAKEN`). If the server does not respond in time (e.g., a
   stuck guest or stalled journal writer), `pbox stop` kills the server via
   its socket peer pidfd (`SO_PEERPIDFD`) and reports an error (the journal
   may be truncated).
2. Once accepted, `pbox stop` waits until `reply::STOPPED`, sent after the
   journal is finalized and the API socket is removed. Callers can immediately
   replay the journal or reuse the environment name.
3. The server then exits, and a child sharing its memory tears the VM down
   (KVM waits for RCU) once it has: a caller waiting on the server's pid
   (`pbox build`'s steps) waits for the answer alone.

If a server dies abruptly (`SIGKILL` or OOM killer),
its socket and record remain on disk until the next client request (which
cleans them up and returns "no such environment"), `pbox ps`, or a bare
`pbox gc` ([images.md](images.md)). Its `.console` log is left intact for
post-mortem inspection.

## init

Picobox's init (`picobox-init`) is a small static binary placed at `/pbox-init`
in the init layer over every image ([images.md](images.md)), hiding any file
at that path in the image. The kernel boots `/pbox-init` as pid 1 with no
arguments, where it also reaps orphaned processes.

Init starts with three VM channel sockets pre-opened:

- `fd 0`: `CONTROL` (close-on-exec)
- `fd 1`: `stdout`
- `fd 2`: `stderr`

`CONTROL` carries **the exec protocol** (the third of
[design.md](design.md)'s three interfaces) bidirectionally, framed as a type
byte, a little-endian `u32` length, and a payload (`picobox-abi`'s `control`
module, which init and the host both use).

### Startup

The host's first message on `CONTROL` is the entrypoint `EXEC`, carrying flags
(`BACKGROUND` for `pbox run -d`), command, resolved environment variables,
working directory, and user (`USER` or `--user`; empty means root). The
host writes it with `control::Command::message`. Both init and the journal
reader use `control::Command::read` to read the flags, argument and environment
counts, and the remaining bytes as a borrowed slice.

Init resolves the user against `/etc/passwd` and `/etc/group` (numeric IDs not
present in those files are accepted as-is; unknown names fail startup with
exit code 125). Init itself remains root and drops each command to its user's
uid and gid (the group named, else the user's primary one) immediately before
`execve`.

Every program's variables follow one rule: its own, then the environment's
that it doesn't set, then Docker's defaults that neither sets: `PATH`, its
user's `HOME`, `HOSTNAME` (`picobox`), and on a terminal `TERM=xterm`.

- **Foreground (`pbox run`):** Init execs the command directly as pid 1. The
  remainder of `CONTROL` becomes its read-only stdin (writes fail with
  `EBADF`).
- **Background (`pbox run -d`):** Init spawns the entrypoint (if any) with
  stdio redirected to `/dev/null` and enters its command-serving loop.

### Serving commands

In background mode, init loops reading `EXEC` messages containing flags (none
or `TERMINAL`), arguments, directory, user, and additional environment
variables. Fields are NUL-delimited with no shell parsing (an embedded NUL in
any field is rejected before boot or a later exec with `InvalidInput`).

Each command runs as a `vfork`'d child in its own session and process group:

- **Pipes (default):** `stdout` and `stderr` map to channels 1 and 2, keeping
  the two streams separate. `stdin` is a per-command pipe fed by `STDIN`
  messages (up to `MOST_STDIN` each, terminated by an empty message). Init
  acknowledges each chunk only after writing it to the pipe, applying
  backpressure to slow readers without blocking `CONTROL` so a client
  disconnect's `SIGKILL` is never delayed.
- **Pseudo-terminal (`TERMINAL`):** Init opens a 24×80 PTY (not resized) as
  the child's controlling terminal. `STDIN` messages act as typed input (`^C`
  sends `SIGINT`) and terminal output streams to `stdout`.

Commands resolve via `PATH` like `execvp` (with no `/bin/sh` fallback for
scripts lacking `#!`). Startup failures use Docker's exit codes: `2` for a
missing working directory, `127` for command not found, and `126` for a binary
that cannot be executed (including `E2BIG`).

When a command finishes (exit code `128 + signal` if killed by a signal), init
sends an out-of-band `EXITED` message on `CONTROL`, preventing command output
from spoofing exit markers. A `SIGNAL` message delivers a signal to the
command's process group; if the client disconnects while a command is running
(e.g., harness timeout or killed `pbox exec`), the server sends `SIGKILL` and
the environment continues. When `CONTROL` closes on stop, init exits
immediately, terminating the VM like `docker kill`.

## Starting from another language

Run `pbox api` with one UTF-8 JSON line on stdin and close the input.
The Python extension passes typed launch options to the Rust client,
which encodes them for this interface.
For example, to start a detached server and print its name:

```sh
echo '{"op":"run","image":"busybox","memory":"256m"}' | pbox api
```

Use `pbox api --end-with <pid>` with the calling parent's PID to own
the server. For `run`, `branch` and `snapshot`, that child becomes the
server. Read its name from stdout, keep the process handle and wait for
it after stopping. This also applies when restoring a checkpoint or
replaying a journal. Without `--end-with`, the launcher exits once the
detached server is ready. Standalone CLI file commands still detach
even when asked to watch another process.

| Operation | Fields | stdout |
|---|---|---|
| `run` | `image` and optionally `args`, `memory` (string), `publish`, `journal`, `name`, `entrypoint`, `workdir`, `console` | live name |
| `branch`, `snapshot` | checkpoint `path`, or journal `path` and `at` | live or snapshot name |

Replies end in a newline. On failure check the exit status and
stderr. The
request schema lives in `picobox-client/src/start.rs`. Once a server is
running, use its socket directly, including for [file transfers](running.md#files-in-and-out-pbox-cp-and-transfer-apis).

## The API socket (`run/<name>.sock`)

Clients talk to a live environment over its Unix stream socket at
`run/<name>.sock` in the data directory (or `run/<name>.snap` for a snapshot).
This socket speaks **the VM API**—the second of [design.md](design.md)'s three
interfaces—using the same length-prefixed framing as init (`picobox-client/src/protocol.rs`).
A message type's letter means one thing in both: `x` is EXEC and `e` EXITED in
either, and the API's other letters are none of init's.

Each connection carries a single request and reads replies until the server
closes the socket. Each blocking request read times out after 1 s (`ASK_WITHIN`), dropping stalled
clients. Snapshot sockets accept only `branch`, `checkpoint`, and `stop`;
unknown request types close with no reply.

| Request | Client messages | Server replies |
|---|---|---|
| `exec` | `EXEC` (`x`), then `STDIN` (`i`, up to `MOST_STDIN` = 64 KiB each, ending with an empty message), and optional `SIGNAL` (`k`) | `o` (stdout) and `r` (stderr) byte chunks in write order; then `EXITED` (`e`) with exit code (`i32`), journal index (`u64`), and, only for `COUNTED` (`--stat`), a JSON `Counts` object with `instructions` and `branches` |
| `branch` | `b` with branch count (`u32`) | From each branch, `m` (`MADE`) with its name (`<name>.sock`) once it is ready, or `r` with why it failed; none from a fork that failed |
| `snapshot` | `n` | `m` with the snapshot name (`<name>.snap`), or `r` with why it failed; none if the fork failed |
| `checkpoint` | `c` with checkpoint name (a filename) | `m` with the path (`<journal>.<name>.checkpoint`) once it is there, whole, or `r` with why it failed; none if the fork failed |
| `stop` | `s` | `t` once accepted (killed after 10 s if unaccepted), then `s` once the journal is complete and the socket is removed |

Rust callers set `ExecOptions.terminal` and `ExecOptions.stat`. The runtime
encodes the corresponding `TERMINAL` and `COUNTED` bits for the API socket.

Init sends only the four-byte exit code. The server strips `COUNTED`
before forwarding `EXEC` to init and appends the journal index and any
counts to the reply. All fixed-width integers are little-endian.

### Server records and listing

Before binding its socket, each server atomically writes a metadata record at
`run/<name>.json` (written to a temporary file and hard-linked into place so
name collisions fail cleanly) and removes it alongside the socket on exit.

Each JSON record contains:

```json
{
  "name": "...",
  "image": "...",
  "digest": "sha256:...",
  "pid": 12345,
  "pid_start": 67890,
  "started": 1700000000,
  "parent": { "name": "...", "index": 42 },
  "addr": "127.0.0.2",
  "unreachable": [],
  "memory": 0
}
```

- `image`: the image reference passed to `pbox run`, or `sha256:<digest>` for
  restored or replayed environments.
- `digest`: the manifest digest at boot when known, retained across branches and snapshots.
- `pid` / `pid_start`: server pid and process start ticks from
  `/proc/<pid>/stat` (to detect pid reuse).
- `started`: Unix timestamp in seconds.
- `parent`: `{"name", "index"}` for a branch or snapshot, or `null`. A direct branch from a file records its basename and the saved index.
- `addr`: host loopback address for published ports ([network.md](network.md)),
  or `null` for `--no-publish` and snapshots.
- `unreachable`: any branch listeners that could not be rebound on the host
  ([network.md](network.md)); `pbox branch` prints these to stderr.
- `memory`: `0` on disk; populated with `VmRSS` in bytes when listed.

`picobox_client::list` (`pbox ps`, `pbox ls`) reads
`run/*.json` and `/proc` directly without ever connecting to an API socket.
Connecting to a live socket would wake an idle guest and append events to its
journal, shifting journal indexes. Records whose pid no longer matches
`pid_start` (or is a zombie), as well as orphaned sockets, are swept
automatically.

A server makes and removes its record and socket under a lock (`run/lock`),
and whatever removes a gone server's files checks again under it that the
server is gone: the name may have been started again since.

`pbox ps` prints environments oldest first (`name`, `image`, `memory`, `addr`,
and `from <source> at <index>` for copies).

## Branch (`Env::branch`, `pbox branch`)

A new environment comes either from an image (`pbox run -d`) or from branching
a live environment, a snapshot, a checkpoint (`pbox branch <file>`), or a
journal at an index (`pbox branch <journal> --at <index>`). The last two
load the saved state directly into the new server. A branch from a
checkpoint resumes the frozen CPU. A branch that replays events keeps
the KVM VM that reached the requested index and continues recording
from there. Only a retained snapshot needs to freeze the replayed VM.

Names are random hex strings unless specified via `pbox run -d --name` (names
empty, containing `/`, or with whitespace at either end are rejected). Picobox
does not restore environments in place; instead, stop the old environment and
branch from a snapshot.

Branches from the same point share one random stream until each is reseeded
([time.md](time.md#reseeding-branches)).

### How branching from a live environment works

1. The environment pauses between commands at init's `CONTROL` read: the server
   returns `-EAGAIN` and stops the VM loop, recording that response in the
   journal. If a busy background job is running, the request wakes init on the
   next 10 ms virtual-time poll slice.
2. `Vm::prepare_fork` gives the guest's free memory back to the host,
   completes the pending hypercall output with one extra `KVM_RUN`
   (`immediate_exit`), and captures vCPU state (general, segment, and control
   registers, `xsave`, `XCR0`, and syscall MSRs).
3. The server calls `fork()`. Guest RAM is shared copy-on-write by the host
   kernel—nothing is copied upfront.
4. Because KVM VMs belong to the creating process, the child creates a fresh
   KVM VM and vCPU over its copy-on-write RAM and restores the saved CPU state
   (`VmState::resume`).
5. The original's VM runs again only once every child has sent its name
   (each closes its end of a pipe the server made before the fork), so on
   one core the copies have the core first.

State outside the VM is reconciled before the branch resumes:

- **Active host connections** belong to the original; in the branch, calls on
  them fail immediately with `ECONNRESET`. Branch points should therefore sit
  between commands rather than mid-download.
- **Listening sockets** are rebound on the branch's own host address
  ([network.md](network.md)), unless `--no-publish` is active.
- **Journals:** With `--journal`, every branch writes to `<root>.<name>`,
  where `root` is the initial journal's filename. Its header points to
  its immediate parent at the branch index
  ([journals.md](journals.md)).

### Batch branching and costs

`Env::branches` and `Snapshot::branches` (`.branches(n)` in Python) create `n`
branches from a single pause: the server saves vCPU state once and forks `n`
times in a loop so KVM and socket setup run in parallel across host cores. If
any fork or child setup fails, the client stops the branches that succeeded and
returns an error with a failed child's reason.

**Costs:** Forking copies only page tables (compact because guest RAM uses
2 MiB pages), and initializing the new KVM VM takes milliseconds. Subsequent
cost is proportional to writes: the first write to a shared page triggers a
4 KiB copy-on-write fault in whichever side writes it. Reading costs nothing
extra, so an idle template environment incurs zero ongoing copy cost.

## Snapshot (`Env::snapshot`, `pbox snapshot`)

A snapshot captures an environment's state between commands so callers can
rewind a step, branch multiple rollouts, or run tree search. It is the central
hub of Picobox's state forms ([design.md](design.md)): checkpoints are written
from and restored to snapshots, and journal replays stop as snapshots.

For many episodes of one task, run its setup once (installs, imports,
`pytest --collect-only` to warm `__pycache__`), snapshot it, and branch the
snapshot per episode. Episodes without network input repeat exactly, dates
included ([time.md](time.md)).

Taking a snapshot pauses and forks the environment just like a branch, except
the child drops its KVM VM (`Vm::into_state`) instead of resuming. It holds
only the copy-on-write guest RAM, image mappings, and saved vCPU state, and
serves `run/<name>.snap`. Restores and replays start the same snapshot server
directly.

A snapshot handles three requests, forking a child for each branch or
checkpoint so the snapshot itself remains untouched:

- **Branch (`Snapshot::branch`, `pbox branch <snapshot>`):** Spawns a live
  environment in the snapshot's state. Undoing a bad step, even one that left
  the environment hung, means stopping it and branching a replacement from an
  earlier snapshot.
- **Checkpoint (`Snapshot::checkpoint`, `pbox checkpoint <snapshot> <name>`):**
  Writes the snapshot to a file beside its journal (recorded environments
  only).
- **Stop (`Snapshot::stop`, `pbox stop <snapshot>`):** Exits immediately and
  frees its memory.

Branches created from a snapshot behave identically to live branches: active
host connections return `ECONNRESET`, and recorded environments branch their
journal at the snapshot index without copying the parent journal.

**Costs:** Snapshotting a 4 GiB environment takes milliseconds and roughly
120 kB of private memory initially, plus any pages the live environment
subsequently rewrites. The first request to a newly booted environment can take
hundreds of milliseconds if the image's files are cold in the host page cache,
since the guest finishes booting to its first command wait on demand.

## Checkpoint (`Env::checkpoint`, `pbox checkpoint`)

A checkpoint saves a snapshot to disk so it can outlive the host or move to
another machine. `pbox checkpoint <name> <checkpoint>` writes
`<journal>.<checkpoint>.checkpoint` beside the environment's journal and prints
its path. A live environment pauses between commands and forks one writer.
The writer holds the frozen snapshot in memory and releases the parent
before writing any pages. It answers the client directly and exits without
creating a snapshot socket or a listing. An explicit snapshot forks the
same writer and stays available for further requests.

Key properties:

- **Recorded environments only:** Unrecorded environments (and their snapshots)
  cannot be checkpointed. Checkpoints are always regular files, never piped.
- **Whole or absent, and immutable once written:** The writer writes a file
  with no name (`O_TMPFILE` in the journal's directory, so that filesystem
  must support it) and links it to its name only once it is whole; the link
  fails if the name exists (a name taken or invalid is refused before
  writing, too). A writer that fails or is killed midway leaves nothing, so
  `pbox replay --at` and restores never find a partial checkpoint. Because
  restores map the file directly, checkpoints are never overwritten or
  truncated in place.
- **Single-pass streaming:** The child writes the format documented
  in `picobox-runtime/src/checkpoint.rs` directly from memory to disk, then
  replies `m` with the path once the file has its final name.
- **Which pages to save:** The writer combines the host's page scan with
  the ranges mapped from a previous checkpoint. A released private mapping
  can show the old file's bytes again. Before reading RAM, the writer
  checks the same [allocation counts](memory.md) as the VMM and skips
  each 2 MiB region with no live frames. A partly used region can still
  contribute unused nonzero pages.
- **External dependencies:** Neither the journal nor the image is embedded.
  Move the journal directory as a unit so the companion journal stays beside
  the checkpoint, and ensure the target host has the image digest pulled
  (`pbox pull <name>@sha256:<digest>`).
- **No cross-build validation or `fsync`:** Checkpoints assume the same `pbox`
  build and do not call `fsync`. Reading a truncated checkpoint fails;
  truncating a file underneath a live mapped restore kills that VM with
  `SIGBUS` on first touch past EOF.

**Costs:** File size is roughly the amount of memory the guest has written.
Writing takes milliseconds to ~0.1 s; mapped restores take milliseconds.

## Restore (`picobox_runtime::env::Saved::snapshot`, `pbox restore <file>`)

`pbox restore <file>` loads a checkpoint into a snapshot (requiring the image
to be present in the local store) and prints its name. Every restore, including a direct
`pbox branch <file>` or a replay starting at a checkpoint, maps the saved
pages copy-on-write. Clean pages can be shared through the host page cache.
Removing or replacing the file name leaves existing mappings intact. Keep
the underlying file unchanged while any snapshot or branch uses it.

Restore verifies that the companion journal file exists beside the checkpoint
without reading it; the checkpoint already stores the journal index and byte
offset needed for new branch journals (`<root>.<name>`). Branches resume
with host connections reset and the original boot console setting (`--console`
cannot be changed after boot). `--end-with <pid>` binds the snapshot and its
branches to an owner process.

## Replay to an index (`picobox_runtime::env::Saved::snapshot`, `pbox replay <journal> --at <index>`)

`picobox-runtime/src/env/restore.rs` finds the nearest usable checkpoint and replays any remaining events. The launcher in `start.rs` decides whether to run the resulting VM or keep it frozen for repeated branches.

Replaying a journal to an index starts a snapshot of the environment as it
stood then ([journals.md](journals.md#indexes-and-replaying-to-an-index)).
