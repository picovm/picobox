# Environments: the server, branches, snapshots, and checkpoints

This document describes how live environments work inside `pbox`: the serving
process, the API socket, and the operations that copy or persist environment
state (branch, snapshot, checkpoint, restore, and replay to an index). For CLI
usage and flags, see [running.md](running.md).

## Live environments (`picobox-runtime/src/env/`)

The CLI parses image flags in `picobox/src/bin/run.rs`. The SDK writes
one request to its child, decoded by `picobox-client/src/start.rs`.
Both enter `picobox/src/bin/launch.rs` for image preparation and file
starts. Only a missing or outdated image needs the separate OCI helper.
A foreground run connects the VM to the terminal and exits with the guest.
The launcher chooses foreground or server mode and handles forking and
readiness. Image planning only needs the optional foreground command.
The runtime boots the image or loads saved state, then serves requests
in the process it was given.

### Server lifecycle and ownership

`pbox create` and file-based `branch` and `load` fork once. The child
prepares the VM and binds `run/<name>.sock` in the data directory. Once
ready, it detaches and sends its name to the parent through a pipe. The
parent prints the name and exits. If the parent is killed between those
steps, use `pbox ps` to find the running server and `pbox stop` to end it.

The server releases the caller's terminal and locks before reporting ready.

- Its stdio is redirected to `/dev/null`.
- It runs in its own process group, so `Ctrl-C` to the caller's group does not
  signal it.
- All inherited file descriptors are closed so callers' locks (such as `flock`)
  are not held open.
- `pbox` raises its soft `RLIMIT_NOFILE` to the hard limit, since each guest
  socket uses two host file descriptors.

CLI servers run independently until stopped. The Rust client and Python
binding start and reap a direct child for image and file launches.
That child watches its parent. Copies of live environments or snapshots
inherit their source's owner, if any.

Every owned server watches its owner through a pidfd.
Owner exit wakes an idle server or one waiting for command input. At the
next control read, init sees EOF. A snapshot waits directly on its API listener and optional owner pidfd.
Only a live server creates the two epoll descriptors for idle and command waits.
A snapshot remembers whether console logging was enabled. Each live branch
opens its own log.
This is cooperative. A guest spinning without a control read, a blocked
host operation or an unfinished replay can outlive its owner.

With `--console`, kernel console output goes to `run/<name>.console`.

### Client API and command execution

Python's `picobox.run` captures the foreground `pbox run` process directly.
It creates no server or control socket. For persistent environments,
`picobox.create` uses the Rust client through PyO3.

The Rust SDK (`picobox`) and Python extension (`picobox-py`) share
`picobox-client`. The runtime uses two modules in that crate. `protocol`
defines the launch request, commands, counts and socket messages.
`registry` locates the data directory and manages server records and
socket names. The client handles child processes, handle cleanup,
command I/O and file transfers. The guest, KVM and image tools live in
separate processes. Rust callers can use `picobox-client`
directly or depend on `picobox` with `default-features = false` to skip
building those tools. The default features build both binaries.

`EnvConfig::start`, `branch(path, at)` and `load(path, at)` spawn `pbox` from
PATH as a direct child. For file starts, pass `None` for a checkpoint or
`Some(index)` for a journal. The client sends one internal request over
stdin (`picobox-client/src/start.rs`). The child becomes the server and
returns its absolute socket path on stdout when ready.

A handle knows whether its process made the server. One from a start, a
branch or a snapshot stops it when dropped (an `Env`'s last clone), killing
it if it doesn't take the stop, and reaping it if it is a child. A process forked
from the maker borrows the handle, as does a caller of `Env::open`.
Dropping a borrowed handle or calling Python's `stop()` on it leaves the
server running. Rust's explicit `Source::stop` also stops borrowed servers.

A new branch or snapshot exits if it cannot send its name to the client.
Once the client receives it, `pbox branch` and `pbox snapshot` hold the handle until
they print its name. A failed write returns an error and drops the handle,
stopping the copy. On success the CLI exits without dropping the handle.
The copy continues watching its original owner, if any. SDK callers keep
their handles for as long as they need the servers.

The calling thread spawns the server directly and can return or exit
while the environment runs. The client kills and reaps the child on
startup timeout or interruption, including during replay.

- `run` (`pbox create`) starts an `Env`. The client and runtime share a
  `Saved` source, a checkpoint path or a journal path with a 64-bit event
  index. `env::branch` starts a live copy and `env::snapshot` keeps a frozen
  server for repeated branches.
- `Env::open` connects to either server by name on `run/<name>.sock`.
  Live environments accept commands and can make snapshots. A frozen
  server rejects both operations. Python handles come from creation,
  branching, taking a snapshot or loading one.
- `Source` is the trait of both: `name`, `branch` and `branches` (returning
  `Env`s), `save`, and `stop`.

A handle holds the socket's file open (`O_PATH`) and connects through
`/proc/self/fd`, so it reaches the server it was opened to or, once that has
gone, none: never a later one of the same name. It costs the client one fd.

`pbox exec`, `pbox branch`, `pbox save`, and `pbox stop` are CLI
wrappers around these requests (`branch`, `save`, and `stop` accept
either an environment or snapshot name). Python opens a connection per request through its held socket file.

A live server accepts one request at a time. It returns to idle after a
command exits or before forking a copy, so neither side inherits a pending
request. A stop holds its connection until the socket name is free.

An `exec` request sends the command and reads output while feeding stdin.
The client tries a nonblocking vectored write of the request and
`Stdin::Bytes`. After a short write the caller polls the socket for both
input and output until it finishes sending or the command exits. Only
`Stdin::Stream` needs a sender thread, since reading from an external
source can block even after the command has exited.
GET and PUT use the same EXEC envelope. Both streams are records ending
in an END record: a file alone is one FILE record with an empty path, a
directory its records from its own (`.`). Each record's length lets the
receiver detect a short stream. The client consumes GET replies as a reader, checking the
exit status even when the reader stops early. PUT sends its buffered input on the calling thread,
so a build copy can stream directly from GET to PUT. On failure the server
shuts down its read side before sending diagnostics to unblock the writer.
The server and init decode the same flags byte. The server watches
for client input throughout PUT, never during GET, and only while EXEC
can accept a stdin chunk. Disconnects and owner exit still wake the
server. It forwards the complete EXEC frame after clearing the
host-only counting flag. For ordinary commands, init closes the input writer
at launch with `EMPTY_STDIN`. For other command stdin the server reads
raw bytes directly into the guest response buffer after the `STDIN` header.
A socket write half-close ends
the input stream. The server can still send output and the exit status.
For output it writes the client header and guest bytes together without
copying the payload. The header length comes from the actual byte count.
For EXEC, init acknowledges each nonempty chunk before the server reads again.
The reply carries stdout and stderr chunks in deterministic write order,
followed by the exit code and the post-command journal index. Because commands arrive over
VM stdin and return over VM output, `--journal` records live environments like
any other run, and `pbox replay` replays them without a server
([journals.md](journals.md)).

### Idle behavior, background jobs, and stopping

`pbox create` and `picobox.create` start only init. A command can leave
a background job running, for example by starting a service in a shell
and redirecting its standard streams.

Commands execute one at a time in arrival order:

- **Between commands:** Init reads `CONTROL`, gets `-EAGAIN`, and waits in
  `POLL`. Background jobs (tmux panes, daemons) continue running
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

Init starts with three open [channel descriptors](files.md).

- `fd 0`: `CONTROL` (close-on-exec)
- `fd 1`: `stdout` (write-only)
- `fd 2`: `stderr` (write-only)

`CONTROL` carries **the exec protocol** (the third of
[design.md](design.md)'s three interfaces). Requests to init are a byte
stream framed with a type byte and a little-endian `u32` payload length.
A PUT request switches to raw input until the transfer ends.
Init replies with a type byte and payload in one write. Each reply fits
one `SEND` hypercall (at most 64 KiB against a 256 KiB limit), so the
hypercall supplies the length.

### Startup

The first message on `CONTROL` is an `EXEC` with flags set to zero, the
command, resolved environment variables, working directory and user (`USER`
or `--user`, empty for root). An empty argument list starts init as a command
server (`pbox create`). The host writes the message with
`control::Command::message`. Both init and the journal
reader use `control::Command::read` to decode the flags into an `Operation`,
read the argument and environment counts, and borrow the remaining bytes.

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
- **Server (`pbox create`):** The initial EXEC has no arguments. Init
  keeps the image defaults and waits for the first command.

### Serving commands

In server mode, the first byte of each `EXEC` payload selects a command,
`GET` or `PUT`. A command can request a `TERMINAL` and carries arguments,
directory, user and additional environment variables. Strings are
NUL-delimited with no shell parsing. The client rejects an embedded NUL
before boot or a later request with `InvalidInput`.

The client encodes a file request's
paths directly into the EXEC frame. Init uses the argument
strings for a path relative to `/` and, for Dockerfile COPY into a
directory, a basename. A `GET` reads that path as root. A `GET` without a
path exports layer records as root, including removals. A `PUT` unpacks
its records as root, a file alone at the path itself.

For directory uploads and Dockerfile COPY, the client sorts each directory's
entry names and closes it before descending into its children.

Init does each file request itself, from `/`, with stdout and stderr
closed meanwhile. An error returns to its loop, the fds the transfer
opened closed after it (`close_range`) and the pages GET's tables
touched dropped (`madvise`). GET writes through init's stdin chunk.
PUT reads on demand without a pipe
or acknowledgements. Each read takes a whole server reply (up to 64 KiB)
so an early end leaves no prefetched bytes for init's next request. Premature EOF
fails the transfer. A fault in transfer code ends init, and so the
environment. GET reads only the size statx gave, so it always
ends; a cancelled one runs on with its output dropped. Init writes each data or diagnostic frame to
CONTROL in one write. The server forwards these as `o` and `r` replies and ignores ordinary
stdout and stderr during either transfer. A file error on `r` carries the
errno (little-endian `u32`) followed by the failing path. The client
formats the diagnostic. Replay repeats the request without printing
its private response to the terminal.
The client reads file data from the socket into the caller’s buffer.
It tracks the bytes left in the current frame and drains remaining output
on success before checking the exit status. Commands reuse one buffer for
stdout and stderr and poll between frames.
Rust `read` reserves up to 64 MiB from the reported size and grows as data arrives.
Python fills its final bytes directly up to the same limit.

Each ordinary command runs as a `vfork`'d child in its own session and process group:

- **Pipes (default):** `stdout` and `stderr` map to channels 1 and 2, keeping
  the two streams separate. Each command gets its own stdin pipe.
  With `EMPTY_STDIN`, init closes the writer at launch. Otherwise init
  acknowledges each nonempty `STDIN` chunk (up to 64 KiB) once written or
  discarded because the reader closed. An empty chunk ends the stream.
  Init can handle cancellation even when the pipe is full.
- **Pseudo-terminal (`TERMINAL`):** Init opens a 24×80 PTY (not resized) as
  the child's controlling terminal. `STDIN` messages act as typed input (`^C`
  sends `SIGINT`) and terminal output streams to `stdout`.

Commands resolve via `PATH` like `execvp` (with no `/bin/sh` fallback for
scripts lacking `#!`). Startup failures use Docker's exit codes: `2` for a
missing working directory, `127` for command not found, and `126` for a binary
that cannot be executed (including `E2BIG`).

When a command finishes (exit code `128 + signal` if killed by a signal), init
sends an out-of-band `EXITED` message on `CONTROL`, preventing command output
from spoofing exit markers. When an ordinary command’s client disconnects,
the server sends `CANCEL` to init. Init sends `SIGKILL` to the command's process group
and to the command itself if it left the group. The environment continues.
When `CONTROL` closes on stop, init exits
immediately, terminating the VM like `docker kill`.

## The API socket (`run/<name>.sock`)

Clients talk to an environment or snapshot over its Unix stream socket at
`run/<name>.sock` in the data directory.
This socket speaks **the VM API**—the second of [design.md](design.md)'s three
interfaces—using the same length-prefixed framing as requests to init (`picobox-client/src/protocol.rs`).
A message type's letter means one thing in both: `x` is EXEC and `e` EXITED in
either protocol. Both use `o` and `r` for output.

Each connection carries a single request and reads replies until the server
closes the socket. Each blocking request read times out after 1 s
(`REQUEST_READ_TIMEOUT`), dropping stalled
clients. Snapshot sockets accept `branch`, `save`, and `stop`. They
reply to `exec` and `snapshot` with `f` (frozen) and an error message.
Unknown request types close with no reply.

| Request | Client messages | Server replies |
|---|---|---|
| `exec` | `EXEC` (`x`), then raw stdin until a write half-close, omitted with `EMPTY_STDIN` | `o` (stdout) and `r` (stderr) byte chunks in write order; then `EXITED` (`e`) with exit code (`i32`), journal index (`u64`), and, only for `COUNTED` (`--stat`), a JSON `Counts` object with `instructions` and `branches` |
| `branch` | `b` with branch count (`u32`) | From each branch, `m` (`MADE`) with its name (`<name>.sock`) once it is ready, or `r` with why it failed; none from a fork that failed |
| `snapshot` | `n` | `m` with the snapshot name (`<name>.sock`), or `r` with why it failed; none if the fork failed |
| `save` | `CHECKPOINT` (`c`) with checkpoint name (a filename) | `m` with the path (`<journal>.checkpoints/<name>`) once it is there, whole, or `r` with why it failed; none if the fork failed |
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
  or `null` for snapshots, `--no-publish` or a branch with no available address.
- `unreachable`: any branch listeners that could not be rebound on the host
  ([network.md](network.md)); `pbox branch` prints these to stderr.
- `memory`: `0` on disk; populated with `VmRSS` in bytes when listed.

`picobox_client::list` (`pbox ps`) reads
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

A new environment comes either from an image (`pbox create`) or from branching
a live environment, a snapshot, a checkpoint (`pbox branch <file>`), or a
journal at an index (`pbox branch <journal> --at <index>`). The last two
load the saved state directly into the new server. A branch from a
checkpoint resumes the frozen CPU. A branch that replays events keeps
the KVM VM that reached the requested index and continues recording
from there. Only a retained snapshot needs to freeze the replayed VM.

Names are random hex strings unless specified via `pbox create --name` (names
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
- **Journals:** With `--journal`, every branch writes to `<name>.journal`,
  beside the parent journal. Its header points to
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
serves `run/<name>.sock`. `pbox load` starts the same snapshot server
from a saved file or a journal position.

A snapshot handles three requests, forking a child for each branch or
checkpoint so the snapshot itself remains untouched:

- **Branch (`Snapshot::branch`, `pbox branch <snapshot>`):** Spawns a live
  environment in the snapshot's state. Undoing a bad step, even one that left
  the environment hung, means stopping it and branching a replacement from an
  earlier snapshot.
- **Save (`Snapshot::save`, `pbox save <snapshot> <name>`):**
  Writes the snapshot to its journal’s checkpoints directory (recorded environments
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

## Checkpoint (`Env::save`, `pbox save`)

A checkpoint saves a snapshot to disk so it can outlive the host or move to
another machine. `pbox save <source> <name>` writes
`<journal>.checkpoints/<name>` and prints
its path. A live environment pauses between commands and forks one writer.
The writer holds the frozen snapshot in memory and releases the parent
before writing any pages. It answers the client directly and exits without
creating a snapshot socket or a listing. An explicit snapshot forks the
same writer and stays available for further requests.

Key properties:

- **Recorded environments only:** Unrecorded environments (and their snapshots)
  cannot be checkpointed. Checkpoints are always regular files, never piped.
- **Whole or absent, and immutable once written:** The writer writes a file
  with no name (`O_TMPFILE` in the checkpoints directory, so that filesystem
  must support it) and links it to its name only once it is whole; the link
  fails if the name exists (a name taken or invalid is refused before
  writing, too). A writer that fails or is killed midway leaves nothing, so
  `pbox load <journal> --at <index>` and restores never find a partial checkpoint. Because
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
  Move the recording directory as a unit, and ensure the target host has the image digest pulled
  (`pbox pull <name>@sha256:<digest>`).
- **No cross-build validation or `fsync`:** Checkpoints assume the same `pbox`
  build and do not call `fsync`. Reading a truncated checkpoint fails;
  truncating a file underneath a live mapped restore kills that VM with
  `SIGBUS` on first touch past EOF.

**Costs:** File size is roughly the amount of memory the guest has written.
Writing takes milliseconds to ~0.1 s; mapped restores take milliseconds.

## Restore (`picobox_runtime::env::snapshot`, `pbox load <file>`)

`pbox load <file>` loads a checkpoint into a snapshot (requiring the image
to be present in the local store) and prints its name. Every restore, including a direct
`pbox branch <file>` or a replay starting at a checkpoint, maps the saved
pages copy-on-write. Clean pages can be shared through the host page cache.
Removing or replacing the file name leaves existing mappings intact. Keep
the underlying file unchanged while any snapshot or branch uses it.

Restore verifies that the companion journal file exists beside the checkpoints directory
without reading it; the checkpoint already stores the journal index and byte
offset needed for new branch journals (`<name>.journal`). Branches resume
with host connections reset and the original boot console setting (`--console`
cannot be changed after boot).

## Replay to an index (`picobox_runtime::env::snapshot`, `pbox load <journal> --at <index>`)

`picobox-runtime/src/env/restore.rs` finds the nearest usable checkpoint and replays any remaining events. In `start.rs`, `env::branch` resumes the VM and `env::snapshot` keeps it frozen for repeated branches.

Replaying a journal to an index starts a snapshot of the environment as it
stood then ([journals.md](journals.md#indexes-and-replaying-to-an-index)).
