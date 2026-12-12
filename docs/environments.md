# Environments: the server, branches, snapshots, and checkpoints

This document is about how a live environment works inside `pbox`. It
covers the process that serves the environment, the API socket that
clients reach it on, and the ways its state is copied or kept: a branch,
a snapshot, a checkpoint, a restore, and a replay to an index. How to
run images and environments is in [running.md](running.md).

## Live environments (`picobox-host/src/env/`)

In seven files: `env/mod.rs` (the module comment, what the others
export, and the helpers they share: `name_of`, `doing_of`, `is_readable`,
`private_file`), `protocol.rs` (the API socket's bytes, below), `server.rs`
(the server, and the branches, snapshots, and checkpoints it forks),
`start.rs` (starting one: booted, replayed, or restored), `client.rs`
(`Env` and `Snapshot`), `list.rs` (the records, and `pbox ps`), and
`transfer.rs` (an environment's files out and in by init's tools: a RUN's layer,
`Env::upload`, `Env::download`).

Agent harnesses start a container and run many commands in it, as
`docker run -d` and `docker exec` do, so `pbox` takes the same arguments
(`run -d --name -w -e --rm`, `exec -w -e`, `stop`, `rm -f`). `pbox run -d`
(`picobox_host::env::start`, of the run `picobox_host::env::plan` makes, as `pbox run`'s)
forks a process that boots the VM, listens on its API socket,
`run/<name>.sock` in the data directory (below, "The API socket"),
and serves the environment (`picobox_host::env::serve`), a grandchild whose
parent ends and is reaped at once, so a starter that lives on (`pbox build`,
whose RUNs are each an environment) keeps no zombie of it; `pbox` prints the name
once the VM is up. With `--end-with <pid>` (`Owner::Pid`: the
Python binding's start, below) it doesn't fork: the `pbox` its starter
`<pid>` spawned serves the environment itself, its parent's child to
the end, and the kernel kills it once the starter ends
(`PR_SET_PDEATHSIG`, set before a check that the starter is still its
parent), mid-command too. The starter is the environment's owner: the
server holds a pidfd of it, which its branches and snapshots, forks of
the server, inherit, and each one's idle wait polls it beside the
API socket (an epoll of the two is its `stdin_fd`), ending as a stop
does once the owner has ended; so a copy outlives what it was copied
from, and ends with the owner, a copy busy with a command once that
command ends. A build's RUN's environment, forked as `pbox run -d`'s,
has the build as its owner the same way, so a
build killed or interrupted mid-RUN, whose process group the server's
is not, leaves no VM behind: the build is also the RUN's client, so
its end kills the RUN's command too, and the server, idle, ends. `pbox replay <journal> --at` and `pbox restore
<file>` make a snapshot (Restore and Replay to an index, below), which
forks; with `--end-with <pid>` its process holds a pidfd of `<pid>` as
an owner, as a copy's, so it and its branches end once that process
does; without, it lives until it is stopped. The child lets go of the terminal at
once, since harnesses read `docker run -d`'s output until it closes: its
stdio /dev/null, in a process group of its own (a Ctrl-C or a hangup to
its starter's group misses it; not a session, which with Linux's
scheduler autogroups would cost host memory for each host CPU; so the
servers one session starts share its CPU share),
and before booting closes every other fd it inherited (those without
close-on-exec: a caller's flock'd lock would stay held as long as the
environment lived) (with `--console`, the kernel's console goes to `run/<name>.console` beside it; `--trace`,
a line per syscall from outside the guest, is for `pbox run` and `pbox
replay`, and refused with `-d`, as `--stat` is: replay a daemon's journal with `--trace` instead;
[debugging.md](debugging.md)). Each guest socket
is two host fds (the socket and its epoll) in that process, so `pbox`
raises its soft `RLIMIT_NOFILE` to the hard limit at start, as docker
and Go do: under systemd's default soft limit of 1024 a guest ran out
at about 500 sockets. A client the server can't accept (out of fds at
the hard limit) waits while the guest runs on, not ending the
environment.

Picobox's init serves the commands (`picobox-init`: `main.rs` its
start, `serve.rs` the background's loop, `spawn.rs` a command's
process and the default variables, `sys.rs` its syscalls, `dump.rs` and
`load.rs` its tool modes, [running.md](running.md)'s "Files in and out"): a small static
program of ours (`picobox_host::INIT`, built for the bare-metal target as
the kernel is), a file of the init layer over every image, `/pbox-init`
([images.md](images.md); an image's own is hidden), which the kernel boots as pid
1 with no arguments (as `ps` and /proc/1/cmdline show it; an orphan's
new parent, which it reaps). Every boot pays for init, about 30k guest
instructions; its memory
is in its .bss, and what a foreground entrypoint touches starts in the
page tables of its code, since that entrypoint's exec walks and frees
each page table init made, about 1.1k instructions a table. Its fds
are the VM's channels from boot, as sockets: 0
CONTROL (channel 0), close-on-exec, and 1 and 2 stdout and stderr;
/proc/<pid>/fd is the caller's alone, so no other process can reach
CONTROL. CONTROL carries **the exec protocol** (the third of
[design.md](design.md)'s three interfaces) both ways, the host's messages in and
init's out (a type byte, a u32 length, the payload;
`picobox-init/src/lib.rs`). The host's first, the boot block's, is the
entrypoint's `EXEC`: its flags (`BACKGROUND` for `pbox run -d`,
`Run::serve`; none for `pbox run`), then the run's own command, its
environment (the image's Config Env with `-e`'s), its directory and its
user (the image's USER: `name` or `uid`, then `:group` or `:gid`, as
docker's `--user`; empty, root). Init finds the user as runc does
(`user.rs`): a name, or a uid, in /etc/passwd (its uid, gid and home;
one read, to the last whole line), else a number is that uid in group
0 with home `/`; a group by name or gid in /etc/group, else a number;
one not found fails the start with docker's words (`unable to find user
nosuch: no matching entries in passwd file`) and 125, as `docker run`.
A command takes its user's gid, then its uid, just before its exec
(its primary group alone: a known difference from Linux); serving, init itself stays
root. Init adds, after the environment's variables, Docker's defaults for
any it lacks (one there, even empty, is set): `PATH` (`DEFAULT_PATH`),
`HOME` (its user's home, as runc's) and `HOSTNAME` (uname's nodename,
`picobox`, as /etc/hosts gives it; Docker's is the container's
hostname), so every later command has them too. Init makes the
directory if missing; then, in the foreground, it execs the program in
its own place, pid 1 as under docker, the rest of CONTROL its stdin (no
messages: the bytes as they come), opened again read-only through
/proc/self/fd/0, so a write to fd 0 fails with EBADF, as to a pipe's
read end; in the background, it starts the
environment's own command as its child, found down PATH, its stdio
/dev/null (its output dropped, as `docker run -d` keeps it out of
`exec`'s), and serves, the environment living on whatever that command
does, until it is stopped. Serving, init reads an `EXEC` message for
each command: its flags (none, or `TERMINAL`: below), argv's and the variables' counts, then
the directory and the user (each empty: the environment's; a user
named is found as the entrypoint's, one not found the command's end
with 1 and docker's words, as `docker exec`'s, and its HOME is that
user's unless the image's variables or the command's set one), the
arguments and the variables to add (`pbox exec -e`'s, the binding's `env`), each
NUL-ended, the message's length their bound: no
escaping, as no shell parses it (a NUL in an argument is EINVAL at the
client, as execve can't pass one). No command waits for the image's.
Each command is a vfork'd child (`SPAWN`; a fork costs more instructions)
in a session and process group of its own (setsid), its fds 1 and 2 init's, the stdout and
stderr channels, its output and errors apart, as `docker exec` keeps
them (a harness that wants them merged merges them, on its side, as
mini-swe-agent does, or in the command). Its stdin is a pipe of its own, which init fills from `STDIN`
messages as the command reads, an empty one its end, so a job an
earlier command left holding its stdin reads its end, never a later
command's. Init says each STDIN taken (an empty STDIN of its own, on
CONTROL, once the pipe has it all), and the server gives the next only
then, so a command that reads slowly holds back its client while init
still reads CONTROL: a hung-up client's SIGKILL never waits behind
stdin the command doesn't take (without the ack the server queued it
behind more stdin, the wedge `a_hung_up_client_kills_a_command_that_reads_nothing`
catches). A command with `TERMINAL` (`pbox exec -t`) runs on a pseudo-terminal init
opens (/dev/ptmx, at the kernel's 24x80, never resized), /dev/pts/N its stdin, stdout and stderr
and its controlling terminal (TIOCSCTTY, its group the foreground one: a
typed ^C is its SIGINT); its STDIN messages are what is typed, written
to the master (through a dup of it, which an empty STDIN closes, the
terminal staying), and what the master shows goes out on fd 1, its
stdout; at its end init reads all the master still holds, until it
is empty (EAGAIN: a job may hold the terminal still) or ended (EIO), before
the EXITED: its reads never wait, so no job refills it meanwhile. It runs in the directory asked for, with the environment's
variables (Docker's: no PWD or OLDPWD of ours; busybox sh's SHLVL is
its own), found down PATH as execvp finds it. One that can't start ends
with Docker's codes, unsaid: 2 for a directory missing, 127 for a
program not found (or no command), 126 for one that can't run (a file
with no `#!` that is no program too: no /bin/sh retry, as runc's; and
E2BIG's, a command of more strings, or longer ones, than an exec takes,
and a message whose counts promise more strings than it holds, each
failing alone). When it ends (128 + the signal for one killed, as a
shell reports it), init sends an `EXITED` message with its code on
CONTROL (a SEND on it), out of band: no output can forge it, as a
marker in the output could be (the sh command server's nonce was
readable in /proc/1/cmdline). A `SIGNAL` message's signal goes to the
command's process group. A command whose client hangs up (a harness's
timeout, a killed `pbox exec`) is killed: the server, watching the
client while the command runs, gives init a `SIGNAL` of SIGKILL; the
environment goes on. At CONTROL's end (a stop) init exits at once, which ends the VM, as
`docker kill` does, not `docker stop`: nothing in the environment
survives a stop, and the host's server completes the journal, so no
program's cleanup has anything to save; and the second of grace it once
gave the image's command after a SIGTERM made a stop wait whenever that
command ignored it (one spinning on syscalls, its virtual clock never
reaching the deadline, kept the stop waiting for good). What would
bring the grace back is keeping a stopped environment's files, such as
an image made at the stop. The client side is `picobox_host::env`'s: an `Env`
(`Env::open`, `<name>.sock`) runs commands (`exec`), copies (`branch`, an
`Env`; `snapshot`, a `Snapshot`, below), and stops, a request on the API
socket each, and checkpoints (through a snapshot of it); a `Snapshot`
(`Snapshot::open`, `<name>.snap`) branches, checkpoints, and stops.
`pbox exec`, `pbox branch`, and the others are they, from the command
line (`pbox branch <name>`, `pbox checkpoint <name> <checkpoint>`, and `pbox
stop <name>` take either kind's name); a snapshot is no `Env`, so `pbox
exec` of its name says no such environment. `exec` sends a
command and its stdin (below, "The API socket"; the length tells a
request whole from one its client was killed while writing, which the
server drops, not taking the next client's bytes as its rest; a client
whose read fails is dropped too), and gets its output and errors in chunks, each tagged with its stream, in the
order the command wrote them (deterministic, as all the guest does: so
a client merging the two gets their true interleaving), then its exit
code (`pbox exec`'s own) and the journal index after the command:
the responses the VM had been given when init sent the exit
(`Server::at`, counted by `HostIo::responded` at each; a copy's goes on
from its original's, and a replayed start's from the replay's), so
`pbox replay <journal> --at` that index is a snapshot of the
environment as the command left it ([journals.md](journals.md)). `pbox exec --index <file>` writes
it to the file (a decimal and a newline; nothing if pbox fails), not to
the command's output or errors, which stay docker's; `pbox exec -i` sends its own stdin as it reads it, `pbox exec -e` runs the command under
`env`, and `pbox exec -u <user>` (`--user`, the binding's `user`) runs it as
that user, docker's syntax. `pbox exec -t` runs it on a terminal (above) of 24x80, whatever the
local terminal's size (no workload resizes one), with TERM `xterm` unless the
environment or an `-e` sets one, as docker's (init adds it; the client's
TERM is never passed, as an image's terminfo may lack it); `-it` types
on it from the local tty, put in raw mode (each key sent as it is typed,
the guest's terminal echoing and making ^C a SIGINT) and restored on the
way out, an error's, a panic's, and a SIGTERM's or SIGHUP's too (a handler
restores it, then raises the signal again, as ssh's; a SIGKILL's leaves
it raw), and
fails as docker's, "the input device is not a TTY", exit 1, with stdin
no tty. Keystrokes are
STDIN messages, journaled as any input, so a terminal's session
replays. A request on the API socket is a step of well under a
millisecond (`true`); a `pbox exec` process adds pbox's own exec to
main, so a harness that keeps one connection, as the
Python binding (below) does, saves that each step over one that
runs `pbox exec` per step. So a command is the VM's stdin
and its output the VM's output: `--journal` journals an environment like
any run, and `pbox replay` replays it with no server at all.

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
client gave up on (a harness's timeout) is cancelled (above); one whose
client waits and that never ends (a server,
a loop) would hold the environment, so `pbox stop` gives an environment ten
seconds to take its request (`TAKEN_WITHIN`: a second was missed by
healthy servers at load 23-38, their journals cut short) and then kills its process (the socket's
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

## The API socket (`run/<name>.sock`)

Every client reaches a live environment's server over its API
socket (Firecracker's term), `run/<name>.sock` in the data directory, a Unix
stream socket the serving process binds; a snapshot's is `<name>.snap`.
What it speaks is **the VM API**, the second of the three interfaces
([design.md](design.md)): a client to the environment's server; the third, **the
exec protocol**, is the server's to init on CONTROL (above), and the
first, the hypercalls, [vmm.md](vmm.md)'s.
The clients are `picobox_host::env`'s (`Env`, `Snapshot`: `pbox exec`, `pbox
branch`, and the others; the Python binding's, below). The VM API on it takes init's message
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
| stop | `s` | `t` once the server takes it (a server that doesn't within ten seconds is killed, and the stop fails: below), then `s` once the journal is whole and the socket gone |

A request whose next bytes take past 10 s to come (`ASK_WITHIN`, each
read's wait: a client stopped between its connect and its message) is
let go with no reply, on a live environment's socket, whose VM waits
with its server meanwhile, and on a snapshot's alike.

A snapshot's socket takes `b`, `c`, and `s` alone. An exec's messages go to
init as they are (`Server::take_from_client`): the `EXEC` first, then each
of the rest once it has come whole (a STDIN once init has taken the one
before, above), so the client streams its stdin
(`pbox exec -i` sends it as it reads it, a thread of its own writing
while the replies come) and no exec's stdin is held whole; an exec with
no input (`Env::exec`'s none: `pbox exec` without `-i`, the binding's
with no stdin) sends the empty STDIN with its EXEC, and makes no
thread, a large part of a short exec's cost. A message
past `MOST_STDIN` ends the command as a hangup does. Nor is it kept after: a
command whose messages, from the client or to the guest, grew a buffer
past `MOST_STDIN` (a large stdin, or a large EXEC) ends with both
buffers let go and glibc's free heap trimmed (`malloc_trim`), so an
upload leaves the server no bigger. A smaller command's buffers
stay, as a trim each time would slow the next exec. The server watches
the client while its command runs (`watch`, in the one epoll it keeps
for every command's client, `command_wait`, so an exec opens no fd): for
more while the client writes and init has taken its last STDIN, else
for its hangup alone; it accepts no other client meanwhile. A request cut short (its client
killed while writing it) is dropped, and one the server doesn't know
closes with no reply. The exit code is the command's, as init's
`EXITED` brought it, and `pbox exec` exits with its low byte, as the
Python binding returns it. The index counts the events the VM
had been given when init sent the exit (`Server::at`), what `pbox
replay <journal> --at` takes (above): a count of that run's responses,
not the same for one command sent by two clients (how the request's
bytes reach the guest, in how many POLLs and reads, can differ), but in
each client's journal where its command left the environment. An exec
reply that ends before its `x` is a server gone mid-command (`pbox
exec`: "the command ended unfinished").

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
The journal (with `--journal`) isn't copied: the copy journals to
`<file>.<name>`, a branch of the original's ([journals.md](journals.md)), whose
header points at `<file>` and at how far it had come at the stop (the
`Recorder`'s length then, which the forked copy holds), then only the
copy's own responses (and a branch of the copy points at the copy's), so
each branch's journal, read through its parents, replays from the start;
a journal is written an event at a time, so its parent has all of what
it points at. The copy writes that header once its socket is bound
(`own`), so a copy that fails before it serves leaves no journal. A
request that fails before the fork (the VM's state unread, no fork)
fails to its caller alone: the original drops its connection unanswered
and goes on serving.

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

A copy made from a snapshot is the environment of a branch in all else:
host connections reset (`ECONNRESET`), and a journal of its own (with
`--journal`). A snapshot has none: it keeps the environment's journal's
(a restore's, the checkpoint's journal's; a replay's, the one replayed)
name and its length at the snapshot (in its forked `Recorder`), and each
copy's journal is a branch of it there (as a branch's is, `own`), in
`<file>.<name>`; so a branch of a snapshot replays from the start, without
the commands the environment ran after the snapshot, and the snapshot
costs the same whatever the journal's size. The environment only appends
to the file, stopped or killed (a step past its timeout)
included, and nothing records over a journal
([journals.md](journals.md)), so what the copies point at stays as long as the file
does. The processes that serve
environments and snapshots ignore `SIGCHLD`, so the copies they fork,
ended, leave nothing behind. Each forked child first lets go of its parent's socket
path (`disown`), so that if it fails before it has its own, it doesn't
remove the parent's on its way out. With `--console`, each copy (of an
environment or a snapshot) writes its kernel's console to its own
`run/<name>.console`; a snapshot runs nothing, so it logs nothing.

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
Written in one pass. The format is
`checkpoint.rs`'s module comment: a branch's journal header, pointing
at the environment's journal so far (its file name, as a branch's
journal names its parent, and its end), then the run's as a journal
from boot holds it (`Header`: the image's digest, the command, and the
rest, RAM's size among them), a branch's environment's too, as a
restore reads no journal; its index in that journal (the events the VM had been given, as `pbox exec
--index` counts them), the vCPU's state (`picobox_vmm::Cpu`, KVM's
structs as they are), then the count of extents of guest memory, their
table (address and page count each), and from the file's next 4 KiB
on the extents' bytes, each at a page's offset, so a restore may map
them (Restore, below).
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
environment checkpointed goes on after the millisecond or so its snapshot takes,
having dropped its free memory before the fork, as for any snapshot
([memory.md](memory.md)).
The child finds the pages with `PAGEMAP_SCAN` (Linux
6.7) over its own copy of the guest's writable memory (its first GiB, the
kernel's, and RAM), before it writes anything: pages
present or swapped out, not the shared zero page nor a file's (the
kernel's slot's pages never written, still its file's, mapped again on a
restore), but every page a restore mapped from its checkpoint, touched
or not (`Memory.mapped`: one not touched is in no page table), and not all zeros (RAM
is in 2 MiB host pages, mostly zeros at first); not the image's, which
the guest never writes ([files.md](files.md)'s I1). The extents' count and table
go before them, and a restore checks the file holds them all, so a
file cut short fails its read (`checkpoint::read`). A
checkpoint without its `w` (refused, the writer failed, saying why, or
it was killed) fails `pbox checkpoint`, and leaves no file: the client
removes the one its `t` named.
`checkpoint::pages` reads one's pages back without a VM, each with its
guest address (so successive checkpoints can be diffed by them).

Costs: a checkpoint is about the size of the memory the guest has
written (busybox's under 1 MB, python holding 256 MiB 274 MB) and takes
milliseconds to about a tenth of a second to write; a mapped restore
takes milliseconds.

## Restore (`picobox_host::env::restore`, `pbox restore <file>`)

`pbox restore <file>` makes a snapshot of a checkpoint, its image
already pulled, and prints its name. The rule for a checkpoint's
pages (`checkpoint::read`'s `kept`): a state kept for branching is
mapped, so its branches share it; a state that becomes one environment
is read, so it owns its 2 MiB pages. `pbox restore` (and `pbox replay
--at`) keeps a snapshot, so it maps the file's extents copy-on-write
(`MAP_PRIVATE`, `Memory::map_file`) over a fresh VM's memory and reads
nothing: a page loads from the page cache when first touched, and every
restore of one file shares its clean pages there, written ones copied
4 KiB at a time. `pbox branch <checkpoint>` (and `pbox branch <journal>
--at`), whose snapshot ends with the call, reads them into RAM's 2 MiB pages instead, which its writes keep whole,
no other holder sharing them ([memory.md](memory.md)). Only the host touches checkpoints, and never
one written (Checkpoint, above); one cut short under a live restore
anyway ends that VM's process (SIGBUS) at the first touch past its end,
the restore's alone. Its free memory given back is the mapped pages
dropped at once (`Memory::give_back`: MADV_FREE takes anonymous memory
alone), a frame then reading the file's bytes again, which the kernel
allows of a freed frame (it zeroes one it reuses: [memory.md](memory.md)). A
`picobox_vmm::VmState`, which a forked process holds as `pbox snapshot`'s
does (`resume`), reading no journal, only checking it is there, beside
the checkpoint by the file name it holds:
the checkpoint holds its
index and its journal's end, all a branch's journal needs (so the
snapshot, however long it is held, holds no copy of the journal).
Each branch of it resumes as a
branch's copy does: host connections reset, the kernel's console as it
was (no `--console`: the kernel read its flag at boot); and records on
from the checkpoint's journal, a branch of it in `<journal>.<name>`
beside it, so it replays from boot ([journals.md](journals.md)). With `--end-with
<pid>` the snapshot and its branches end with that process (above);
without, it lives until it is stopped.

## Replay to an index (`picobox_host::env::replay`, `pbox replay <journal> --at <index>`)

A recorded environment is had again at any event of its journal, even
once it is gone: `pbox replay <journal> --at <index>` replays the events
up to the index, from the nearest checkpoint beside the journal at or
before it, and keeps the VM there as a snapshot (`resume`, as Restore's:
at a checkpoint's own index it is that restore, the journal not read),
printing its name; each branch of it records on in `<journal>.<name>`
([journals.md](journals.md), "Indexes, and replaying to one"). The index counts events; a harness takes the one
after a command from `pbox exec --index` (above), and `pbox journal
<journal>` lists each command and download with its index, to pick one.
Without `--at`, `pbox replay` runs the journal offline instead
([journals.md](journals.md)). `--end-with`, as for Restore.
