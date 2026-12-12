# Environments: the server, branches, snapshots, and checkpoints

This document is about how a live environment works inside `pbox`. It
covers the process that serves the environment, the API socket that
clients reach it on, and the ways its state is copied or kept: a branch,
a snapshot, a checkpoint, a restore, and a replay to an index. How to
run images and environments is in [running.md](running.md).

## Live environments (`picobox-host/src/env/`)

Agent harnesses start a container and run many commands in it, as
`docker run -d` and `docker exec` do, so `pbox` takes the same arguments
(`run -d --name -w -e --rm`, `exec -w -e`, `stop`, `rm -f`). `pbox run -d`
forks a process that boots the VM and serves the environment on its API
socket, `run/<name>.sock` in the data directory (below), and prints the
name once the VM is up. That process lets go of the terminal at once,
since harnesses read `docker run -d`'s output until it closes: its stdio
/dev/null, in a process group of its own (a Ctrl-C to its starter's
group misses it), and every other fd it inherited closed (a caller's
flock'd lock would stay held as long as the environment lived). With
`--end-with <pid>` (the Python binding's start) that process is the
environment's owner: the environment, and every branch and snapshot of
it, ends once the owner does, mid-command too; so a copy outlives what
it was copied from, and ends with the owner. A build's RUN has the build
as its owner, so a build killed mid-RUN leaves no VM behind. `pbox
replay <journal> --at` and `pbox restore <file>` take `--end-with` too;
without it, a snapshot lives until it is stopped. With `--console`, the
kernel's console goes to `run/<name>.console`; `--trace` and `--stat`
are refused with `-d` (replay its journal with them instead:
[running.md](running.md#a-line-per-syscall---trace)). Each guest socket
is two host fds, so `pbox` raises its soft `RLIMIT_NOFILE` to the hard
limit, as docker and Go do.

The client side is `picobox_host::env`'s: an `Env` (`Env::open`,
`<name>.sock`) runs commands (`exec`), copies (`branch`, an `Env`;
`snapshot`, a `Snapshot`, below), and stops, a request on the API socket
each, and checkpoints (through a snapshot of it); a `Snapshot`
(`Snapshot::open`, `<name>.snap`) branches, checkpoints, and stops.
`pbox exec`, `pbox branch`, and the others are they, from the command
line (`pbox branch <name>`, `pbox checkpoint <name> <checkpoint>`, and
`pbox stop <name>` take either kind's name); a snapshot is no `Env`, so
`pbox exec` of its name says no such environment. `exec` sends a command
and its stdin, and gets its output and errors in chunks, each tagged
with its stream, in the order the command wrote them (deterministic, as
all the guest does: so a client merging the two gets their true
interleaving), then its exit code (`pbox exec`'s own) and the journal
index after the command, so `pbox replay <journal> --at` that index is a
snapshot of the environment as the command left it
([journals.md](journals.md)). `pbox exec`'s flags are
[running.md](running.md#commands-in-an-environment-pbox-exec)'s. A
harness that keeps one connection, as the Python binding does, saves
`pbox`'s own exec each step over one that runs `pbox exec` per step. So
a command is the VM's stdin and its output the VM's output: `--journal`
journals an environment like any run, and `pbox replay` replays it with
no server at all.

The environment lives until `pbox stop`, whatever its own command does, as
E2B's and Modal's sandboxes do: under docker a container ends with its
main process, so harnesses give it one that waits (`sleep 2h`, `tail -f
/dev/null`). We accept that and run it, but need none: `pbox run -d
python:3-slim` is enough, the image's `python3` exiting at once.

Commands run one at a time, in arrival order. While the server waits for
the next one, the guest runs on: init's read of CONTROL finds no
command yet (the RECV's -EAGAIN) and waits as a host socket's read does,
the idle wait's POLL awaiting CONTROL (the server's listening socket) and
taking real time to the soonest deadline, so a job in the background
(an entrypoint's setup, a pane's command under tmux, a daemon's timer)
runs while the model thinks, its sleeps taking real time; with nothing
in the background the VM sleeps in that one POLL, and 1 s into it
with no command the host takes its free memory back ([memory.md](memory.md)).
`pbox run -i` waits for its stdin in the same POLL, so an
interactive run left idle gives its memory back too. A busy job is no bar:
every 10 ms of virtual time (1,000 syscalls), a thread's or threads' that hand the CPU
to each other (a pipeline's ends), the scheduler looks at the awaited
channels (a POLL with a timeout of 0, a journal event each while a
busy job runs beside the wait). A job that makes no syscalls holds out
the next command, a branch, a snapshot, a checkpoint, and a stop's
request, until `pbox stop` kills it. What a background job
writes to the console between commands goes to the next command's output. A command a
client gave up on (a harness's timeout) is cancelled (init, below); one whose
client waits and that never ends (a server,
a loop) would hold the environment, so `pbox stop` gives an environment ten
seconds to take its request (`TAKEN_WITHIN`) and then kills its process (the socket's
owner, as a pidfd from `SO_PEERPIDFD`, so the kill can't reach another
process that took its pid; the serving process binds it, not the `pbox run
-d` that exits once it is up): a harness that times out a step can
always stop the environment, which ends the command with the process
serving it, and start another, or branch a snapshot taken before the
step (below) to go on in its place. One that takes the request answers
at once (`reply::TAKEN`), and `pbox stop` then waits, however long (a journal's
end slow to write), for `reply::STOPPED`, sent once its journal is whole and
its API socket gone, so a harness can replay the journal, or start another
environment of the same name, as soon as stop returns; one that ends
without it (its journal unwritable) fails the stop, its journal cut short;
one killed for not taking it (a command too busy, or its journal's reader
stalled before the stop's own response was written) fails too, its journal
may be cut short. A server killed
(SIGKILL, as an `--end-with` server's end, or the OOM killer) can't
remove its API socket or its record (below): the next request on
it, refused, removes both and fails as one for a name that isn't there
("no such environment"); `pbox ps` removes them too, and a bare `pbox
gc` sweeps those ([images.md](images.md)); its console stays, the
evidence of what killed it. The VM's teardown
(KVM's, some milliseconds) comes after the answer, as `pbox run` exits before
it: for those milliseconds the stopped VM's memory is still the host's
(no other VM's: each is its own process's). So stop's answer means the name is free, the socket gone and the journal
whole, not that the process has exited: a caller that needs that waits on
its pid.

## init

Picobox's init serves the commands (`picobox-init`): a small static
program of ours, a file of the init layer over every image, `/pbox-init`
([images.md](images.md); an image's own is hidden), which the kernel
boots as pid 1 with no arguments (an orphan's new parent, which it
reaps). Its fds are the VM's channels from boot, as sockets: 0 CONTROL,
close-on-exec, and 1 and 2 stdout and stderr. CONTROL carries **the exec
protocol** (the third of [design.md](design.md)'s three interfaces) both
ways, the host's messages in and init's out (a type byte, a u32 length,
the payload; `picobox-init/src/lib.rs`).

The host's first message is the entrypoint's `EXEC`: its flags
(`BACKGROUND` for `pbox run -d`), the command, its environment (the
image's Config Env with `-e`'s), its directory and its user (the image's
USER, as docker's `--user`; empty, root). Init finds the user as runc
does, in /etc/passwd and /etc/group, a number not found there taken as
it is; a name not found fails the start with docker's words (`unable to find
user nosuch: no matching entries in passwd file`) and 125, as
`docker run`. A command takes its user's gid (its primary group alone)
and uid just before its exec; init itself stays root. Init adds Docker's
defaults for any variable the environment lacks: `PATH`, `HOME` (its
user's home) and `HOSTNAME` (`picobox`). In the foreground, init execs
the program in its own place, pid 1 as under docker, the rest of CONTROL
its stdin (read-only: a write to fd 0 fails with EBADF, as to a pipe's
read end). In the background, it starts the environment's own command
as its child, its stdio /dev/null (its output dropped, as `docker run
-d` keeps it out of `exec`'s), and serves, the environment living on
whatever that command does, until it is stopped.

Serving, init reads an `EXEC` message for each command: its flags (none,
or `TERMINAL`), its arguments, its directory and user (each empty: the
environment's), and the variables to add, each NUL-ended, the message's
length their bound: no escaping, as no shell parses it (a NUL in an
argument is EINVAL at the client, as execve can't pass one). No command
waits for the image's. Each command is a vfork'd child in a session and
process group of its own, its fds 1 and 2 the stdout and stderr
channels, its output and errors apart, as `docker exec` keeps them. Its
stdin is a pipe of its own, which init fills from `STDIN` messages as
the command reads, an empty one its end, so a job an earlier command
left holding its stdin reads its end, never a later command's. Init
acknowledges each STDIN once the pipe has it all, and the server sends
the next only then, so a command that reads slowly holds back its client
while init still reads CONTROL, and a hung-up client's SIGKILL never
waits behind stdin. A command with `TERMINAL` runs on a pseudo-terminal
init opens, 24x80 and never resized, its controlling terminal (a typed
^C is its SIGINT); its STDIN messages are what is typed, and what the
terminal shows goes out on stdout.

A command runs in the directory asked for, with the environment's
variables, found down PATH as execvp finds it. One that can't start ends
with Docker's codes: 2 for a directory missing, 127 for a program not
found, 126 for one that can't run (no /bin/sh retry for a file without
`#!`, as runc's; and E2BIG's). When it ends (128 + the signal for one
killed, as a shell reports it), init sends an `EXITED` message with its
code on CONTROL, out of band: no output can forge it, as a marker in the
output could be. A `SIGNAL` message's signal goes to the command's
process group. A command whose client hangs up (a harness's timeout, a
killed `pbox exec`) is killed: the server, watching the client while the
command runs, gives init a `SIGNAL` of SIGKILL; the environment goes on.
At CONTROL's end (a stop) init exits at once, which ends the VM, as
`docker kill` does, not `docker stop`: nothing in the environment
survives a stop, and the host's server completes the journal, so no
program's cleanup has anything to save.

## The API socket (`run/<name>.sock`)

Every client reaches a live environment's server over its API
socket (Firecracker's term), `run/<name>.sock` in the data directory, a Unix
stream socket the serving process binds; a snapshot's is `<name>.snap`.
What it speaks is **the VM API**, the second of the three interfaces
([design.md](design.md)): a client to the environment's server; the third, **the
exec protocol**, is the server's to init on CONTROL (above), and the
first, the hypercalls, [vmm.md](vmm.md)'s.
The clients are `picobox_host::env`'s (`Env`, `Snapshot`: `pbox exec`, `pbox
branch`, and the others; the Python binding's). The VM API on it takes init's message
format (above: a type byte, a u32 length, the payload, little-endian),
a request's type a `request` byte, a reply's a `reply` byte (both in
`env/protocol.rs`). A connection carries one request, its first
message, then reads the reply until the server closes:

| Request | Messages | Reply |
|---|---|---|
| exec | init's `EXEC` (`x`), then `STDIN` messages (`i`), at most `MOST_STDIN` (64 KiB) each, an empty one last, and any `SIGNAL` (`k`) | messages `o` (output) or `e` (errors), the bytes, in the order the command wrote them; then `x`, the exit code (i32) and the journal index (u64), and with `--stat` (the EXEC's flag `COUNTED`) the counts, the instructions' then the branches': each a tag byte, 0 then the count (u64), 1 unavailable, 2 multiplexed |
| branch | `b`, how many branches (u32) | each branch's name, a line each, once all have answered (a branch's socket `<name>.sock`); fewer if a fork or a branch failed |
| snapshot | `k` | the snapshot's name, a line (its socket `<name>.snap`); nothing if it failed |
| checkpoint | `c`, the checkpoint's name (a file name) | `t` and the path of the file once the snapshot's child has made it, `<journal>.<name>.checkpoint` beside the journal (its owner's alone); then `w` once it has written the checkpoint (`checkpoint.rs`) into it; else `e` and why: refused (unrecorded, the name taken, or no file name) or failed (the client removes the file `t` named whenever no `w` comes) |
| stop | `s` | `t` once the server takes it (a server that doesn't within ten seconds is killed, and the stop fails: above), then `s` once the journal is whole and the socket gone |

A request whose next bytes take past 10 s to come (`ASK_WITHIN`, each
read's wait: a client stopped between its connect and its message) is
let go with no reply, on a live environment's socket, whose VM waits
with its server meanwhile, and on a snapshot's alike.

A snapshot's socket takes `b`, `c`, and `s` alone; a request the
server doesn't know closes with no reply.

Beside each socket is its server's record, `run/<name>.json`, which no
request asks for: written once by the server, before it binds the
socket (aside, then hard-linked into place, so no reader sees part of
one, and a name taken fails the link as the socket's does), and
removed with the socket when the server ends (`write_record`, `remove_with_record`):
`{"name", "image", "pid", "pid_start", "started", "parent", "addr", "unreachable", "memory", "doing"}`, the image's
reference as `pbox run` was given it, the server's pid and when that
process started (`/proc/<pid>/stat`'s ticks since boot), its start in
seconds since 1970, and a copy's (a branch's or a snapshot's)
`parent`, `{"name", "index"}`, its source and the index it was
copied at, or null, and `addr`, where its servers are on the host
([running.md](running.md)'s "Seeing a GUI program"), or null (`--no-publish`, a snapshot), and
`unreachable`, a branch's listeners the host couldn't take at its
address, a line each saying why ([network.md](network.md); `pbox branch` prints
them on stderr), empty for any other, and `memory` 0 and `doing` null
(each read as it is listed, below). A branch of a snapshot names the snapshot; an
environment replayed `--at` or restored has no parent and names
its image `sha256:<digest>`, all the journal or checkpoint holds. If a
start fails, the process that wrote the record removes it and the
socket (the starter doesn't: the name may be another start's that won
it). `picobox_host::env::list` (`pbox ps`, `picobox.list()`) reads them from
/proc alone: one is listed if its pid is a process that started at its
`pid_start` (a pid reused since has another) and isn't a zombie, its
VmRSS read as `memory` (guest RAM touched, what copies share counted
in each); one whose socket isn't bound yet, its server starting, is
listed too. Any other is removed with its socket, as a refused
request's are, and `pbox run -d --name` frees a gone one's name so.
Listing must not touch a guest's journal, which is why there is no
status request on the API socket, and the listing never connects
to one: a connect wakes a waiting guest and writes to its journal
(two responses for each listing, which would move its indexes). `pbox ps` (`ls`
too) prints them oldest first, a line each: its name, image, memory,
and address, and a copy's `from <source> at <index>`, its source there
or gone; `pbox ps --json` prints a record a line,
with its `memory` in bytes and its `doing` (below).

What an environment has run is `recordings/<name>.doing` in the data
directory (`env/mod.rs`'s `doing_of`), for people to see (`pbox ps
--json`'s `doing`), never the guest's: JSON lines, appended
as it goes, the owner's alone (0600: arguments can hold what a journal
does). The first is `{"journal"}`, its journal's full path or null,
written as the server starts serving (a copy's: its own journal, the
branch of its original's, and its own commands from there); then each
command's start, `{"argv", "started", "at"}`, its arguments (init's
EXEC's, lib.rs's `argv`), when it started in seconds since 1970, and
the journal index then, as the server gives it to init; and its end,
`{"code", "ended", "after"}`, its exit code, when, and the index after
it (its `x` reply's). `read_doing` folds them, a last line cut short
left out, into `{"journal", "running", "done"}`: the command running or
null, and every one that ended, oldest first. `remove_with_record` removes the
file with the record unless the environment was recorded: a
recording's stays once it is gone, a record of a recording
with no live environment (`ps_shows_what_an_environment_runs`). It is a
file and not a request: reading a
file perturbs nothing, where a request would wake the guest into its
journal (above), and one sent while a command runs would wait for it to
end (the server accepts no other client meanwhile). A snapshot has
none: it runs nothing.

## Branch (`Env::branch`, `pbox branch`)

A new environment comes from an image (`pbox run -d`) or from a
snapshot, by `pbox branch`, which prints its name as `pbox run -d`
does: of a snapshot (Snapshot, below), or of a live environment, the
copy made between commands (here). A checkpoint (Restore, below) and a
recording at an index (Replay to an index, below) each give a snapshot,
branched as often as wanted; `pbox branch <file>` and `pbox branch
<journal> --at <index>` are the two steps as one, the snapshot stopped
once it is branched; with `--end-with <pid>`, as `pbox restore`'s and
`pbox replay --at`'s, the branch ends with that process. A name is
random hex, or `pbox run -d --name`'s, refused if it holds a '/' (its
socket and record would be outside `run/`).
There is no restore in place (Snapshot's branch, below).
Branches of one point draw the same random stream ([time.md](time.md), Randomness);
a write to each branch's `/dev/urandom` gives each its own:
`pbox exec <branch> sh -c 'echo N >/dev/urandom'`.

`pbox branch <name>` copies a live environment between commands: the branch is a
new environment, with a new name and socket, in the state the original was
in, and the two go on apart. The environment stops at init's read
of its next request: its `Server` responds to it with -EAGAIN, nothing yet, and
stops the VM (its `stdin`'s `None`), so each side goes on waiting for a
command, the journal holding that response as any.
Asked for while a busy job runs, the request wakes init's read at
the next look, as a command does (above), and the read runs once the
threads ahead of it have had their turns: up to a slice of 10 ms of
virtual time (1,000 syscalls) each. `serve` reads the vCPU's state (`Vm::save_cpu`) and forks the host process:
the copy's guest RAM is the host's copy-on-write copy, so branching copies
nothing, and a page is copied when either side writes it. KVM keeps a VM
to the process that made it, so the copy makes its own KVM VM over that
RAM and a vCPU in the original's state (`VmState::resume`): registers,
segment and control registers, the `xsave` area, XCR0, and the syscall
MSRs. They are read after one more `KVM_RUN` with
`immediate_exit`, which first completes the `out` of the RECV on STDIN just responded to.

What lives outside the VM is the copy's to sort out. Host sockets stay
the original's, since a connection can't be in two places: the copy's
`Net` responds with `ECONNRESET` for them, and a wait finds them ready at once.
Its listeners are its own again, at an address of its own, before it
resumes ([network.md](network.md); with `--no-publish`, the original has none on the host).
This is what every
other branching or snapshot system does (Firecracker, E2B, and Modal drop
connections; DMTCP checkpoints both ends): a program
that wants the network again reconnects, so a branch point should sit
between commands, not inside a download.
With `--journal`, the copy journals to `<file>.<name>`, a branch of the
original's journal at the stop, so it replays from the start
([journals.md](journals.md)).

`Env::branches` (and a snapshot's `Snapshot::branches`, `.branches(n)`
in Python) makes n copies at one pause: `serve` saves the
vCPU once and forks n times in a loop, then goes on; each child sets
itself up (its KVM VM, its socket and record, its journal) in its own
process while the next is forked, so on several cores they do so at
once, and each writes its name, a line, to the one connection the
client reads to its end. Each copy is a branch as above, its journal a
branch of the original's at the same index. If fewer names come than
were asked for (a fork failed, which ends the loop, or a copy did), the
client stops those that came, and the branch fails; none asked for is
refused before the ask. Of each copy only its fork is the original's;
the pause and the resume are once a batch, so the copies' setup runs
on as many cores as there are.

Costs: the original's `fork` copies
page tables (guest RAM is in 2 MiB pages, so they are few), and the copy
is a new KVM VM and vCPU, ready in milliseconds. The price comes
after: the first write to a shared page copies it, 4 KiB at a time, in
the original as in the copy; reading costs nothing extra. So a copy
costs what it writes, and an original that only serves as a template,
never run again, costs nothing.

## Snapshot (`Env::snapshot`, `pbox snapshot`)

`snapshot` keeps an environment's state, between commands, to come back
to: what assistants (taking back a step), RL, and tree search want. A
snapshot is the hub of a state's forms ([design.md](design.md)): a
checkpoint is written from one and restored to one, and a recording
replayed to one. The environment stops as for a
branch, `Vm::save_cpu` reads its vCPU there, and `serve` forks the process; the
child, the snapshot, instead of resuming, keeps guest RAM and the image (shared copy-on-write
with the environment, which goes on) and the vCPU's state, and lets the
KVM VM go (`Vm::into_state`), so it holds no VM and runs nothing. It
serves `<name>.snap` beside the environment's API socket (`snapshot_child`), not a
`.sock`, and drops a command (it runs nothing; above). A restore's or a
replay's is the same server (`serve_snapshot`), started on its own (`start.rs`'s
`resume`) with no environment it came from. It answers three requests,
a branch and a checkpoint each in a child it forks, so the snapshot
stays for the next:

- **branch** (`Snapshot::branch`, `pbox branch <snapshot>`): a new environment in
  its state, as `pbox branch` of the environment would have made then
  (of a restore's or a replay's, as the checkpoint or the index left it).
  Taking a step back is this and a stop: the environment the step broke
  (or that runs a command that never ends) is stopped (a busy one killed
  after `stop`'s ten seconds),
  and a branch of the snapshot before the step goes on in its place,
  with a new name. Not a restore in place, keeping the name.
- **checkpoint** (`Snapshot::checkpoint`, `pbox checkpoint <snapshot>
  <checkpoint>`): its state in a file beside its journal (Checkpoint,
  below), a recorded environment's snapshot's alone.
- **stop** (`Snapshot::stop`, `pbox stop <snapshot>`; never busy, so never
  killed): it ends, its memory freed.

A copy made from a snapshot is a branch in all else: host connections
reset (`ECONNRESET`), and its journal (with `--journal`) a branch of the
environment's at the snapshot ([journals.md](journals.md)), so it
replays from the start without the commands the environment ran after,
and the snapshot costs the same whatever the journal's size.

Costs: a snapshot of a 4 GiB environment takes milliseconds and about
120 kB of its own when taken, then what the environment rewrites after
it; a recorded environment's journal is shared, not copied. The first
request to a new environment, whatever it is, takes longer (hundreds of
milliseconds) when the image's files are cold in the host's page cache:
the guest is still booting to its first wait for a request, reading the
image's pages from disk (it is mapped in place).

## Checkpoint (`Env::checkpoint`, `pbox checkpoint`)

A checkpoint is a snapshot as a file, to move an environment to
another machine or keep it past the host's life: `pbox checkpoint <name> <checkpoint>` writes a snapshot's (of a
recorded environment) to a new file beside its journal,
`<journal>.<checkpoint>.checkpoint`, and prints its path (a name taken,
or one that is no file name, is refused), and `pbox restore
<file>` makes a snapshot of one again (Restore, below). Of a live
environment, it is its snapshot's, the snapshot then stopped
(`Env::checkpoint`): one writer. Only
these explicit commands make one. Files only, and always pointing at a
journal (no pipe through stdin and stdout, and no checkpoint of an
unrecorded environment); an
unrecorded environment's, or its snapshot's, is refused, leaving no file.
Written in one pass; the format is `checkpoint.rs`'s module comment.
A truncated checkpoint fails its read; one cut short under a live
restore ends that VM's process (SIGBUS) at the first touch past its end.
The journal isn't in it: a checkpoint of
a recorded environment needs its journal beside it, there or on
another machine, since its branches' journals point at it (their
directory moves whole, `a_checkpoint_moves_with_its_journal`); the restore
doesn't read it, but fails naming it if it isn't there. The image isn't in it: the target maps its
own copy by digest, which must be in its store (`pbox pull
<name>@sha256:<digest>`: the checkpoint has no repository name to pull
from). Nothing checks it came from the same build of `pbox` (no versions
between our own components, so one from another build may misbehave), and nothing calls `fsync`.

Writing: the snapshot's child makes the file beside the journal it
points at, new (`O_EXCL`; its owner's alone, as a journal; a name is
written once), never one there: a checkpoint once written is never
written into or cut, as a restore kept for branching maps its pages
(Restore, below), and one removed lives on for those restores. The
child answers `t` and its path, writes the checkpoint into it, answers
`w`, and exits (`write_checkpoint`), so
the bytes go once, from the snapshot's memory to the file; and an
environment checkpointed goes on after the millisecond or so its snapshot takes.
A checkpoint without its `w` (refused, the writer failed, saying why, or
it was killed) fails `pbox checkpoint`, and leaves no file: the client
removes the one its `t` named.

Costs: a checkpoint is about the size of the memory the guest has
written and takes milliseconds to about a tenth of a second to write; a
mapped restore takes milliseconds.

## Restore (`picobox_host::env::restore`, `pbox restore <file>`)

`pbox restore <file>` makes a snapshot of a checkpoint, its image
already pulled, and prints its name. A state kept for branching is
mapped, so its branches share it: `pbox restore` (and `pbox replay
--at`) maps the file copy-on-write and reads nothing, so every restore
of one file shares its clean pages in the host's page cache. A state
that becomes one environment is read: `pbox branch <checkpoint>` (and
`pbox branch <journal> --at`), whose snapshot ends with the call, reads
the pages into the branch's own memory ([memory.md](memory.md)). The
restore reads no journal, only checks it is there, beside the checkpoint
by the file name it holds: the checkpoint holds its index and its
journal's end, all a branch's journal needs.
Each branch of it resumes as a
branch's copy does: host connections reset, the kernel's console as it
was (no `--console`: the kernel read its flag at boot); and records on
from the checkpoint's journal, a branch of it in `<journal>.<name>`
beside it, so it replays from boot ([journals.md](journals.md)). With `--end-with
<pid>` the snapshot and its branches end with that process (above);
without, it lives until it is stopped.

## Replay to an index (`picobox_host::env::replay`, `pbox replay <journal> --at <index>`)

`pbox replay <journal> --at <index>` has a recorded environment again at
any event of its journal, even once it is gone, as a snapshot, and
prints its name ([journals.md](journals.md), "Indexes, and replaying to
one"). A harness takes the index after a command from `pbox exec
--index`. `--end-with`, as for Restore.
