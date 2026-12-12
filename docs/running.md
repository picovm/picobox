# Running: `pbox run`, live environments, and branches

`pbox` runs images as `docker run` does, keeps environments alive for
harnesses as `docker run -d` and `docker exec` do, and copies a live
environment, copy-on-write, between two commands.

`pbox` is two binaries of one build (picobox-cli; `cargo install`
installs both, side by side). `pbox` itself (`main.rs`) runs, drives
and reads environments: run, exec, branch, snapshot, checkpoint,
restore, replay, stop, ps, journal, report; it serves every VM.
`pbox-images` beside it (`images.rs`) has the commands of images:
pull, load, build, gc, image, cp, and ui (`args.rs` the usage and the
parsing both share). `pbox` execs it in its own
place for those, with their arguments, and `pbox run` runs `pbox-images
local` for an image not here whole (`store::local`: not named here, or
with a layer not converted), then goes on: as `store::image`, it pulls
an image not named here, else converts the layers whose blobs a load
or a build left, pulling nothing. So a start of an image here
is one exec, as before, and the process a guest talks to links no TLS,
HTTP, archive, build or UI code: 2.60 MB of text, against 5.50 MB
for the two in one, and a start and a branch no slower (
the measurements). The tests' `pbox` is the artifact
dependency's, which cargo keeps apart from `pbox-images`: both are
hard-linked into one directory (`picobox_tests::pbox`).

Both are linked statically (Cargo.toml's picobox-cli profile: the
Python binding, a shared library, can't be) and load no
libraries as they start; only `pbox-images`' name lookup (a pull's
registry, a run's of an image not here too)
loads the host's NSS modules, which must be of the glibc it was built
with. So `pbox` runs where it was built (`cargo install` on the host);
on another host its name lookup needs a matching glibc (a known gap).

## Running an image

`pbox run` starts an image as `docker run` would: its config (read from
the data directory by `oci::config`; the kernel never sees it) gives
the entrypoint and command, which `--entrypoint` and the command line
override (`Config::argv`), and the rest of the run (`Config::run`, which
the tests use too): RAM (2 GiB, or `-m` as `512m` or `8g`; files are
not in it), the random seed (0, or `--seed N`: `time.md`), the
environment (the image's, each `-e K=V` setting K; init adds Docker's
defaults: below), and the working directory, which the boot block
passes to the kernel (created if missing). Destroying a VM takes
about 10 ms (KVM waits for RCU grace periods), so `pbox run` exits
first: a child inherits the VM and tears it down once `pbox` is gone.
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
names its keys.
Nothing is read from guest memory and the kernel has no
part in it. The fields, in order:

- `instructions`: the guest's, by the counter pbox opens on the vCPU's
  thread (`profile::timed_counter`, the count perf's `instructions:G`
  gives, and the benchmark harness's measure). Where it can't be opened
  (`kernel.perf_event_paranoid` above 1, no PMU, a container without
  perf events) the run is the same and it reads `unavailable` (JSON
  `null`). It is neither pinned nor grouped, and its read gives the
  time it was enabled and the time it had a PMU counter: with more
  events on a CPU than it has counters (a host `perf stat` beside pbox)
  the kernel takes turns among them, and a count that lost its counter
  for a while reads `multiplexed` (JSON `null`, so the benchmark harness
  check fails rather than keep it), never a scaled or short number (a
  pinned one would read nothing once it lost its counter). It is opened
  only under `--stat`: opening and reading it cost a cold `pbox run
  true` about 28 us, 1.6% of its 1.7 ms.
- `branches` and `conditional_branches`: the guest's branches retired
  (`profile::BRANCHES`, perf's `branches:G`) and its conditional ones
  (`profile::conditional_branches`, the raw event perf names
  `br_inst_retired.conditional`, only where the PMU is `skylake`, as
  sysfs's `caps/pmu_name` names it: others may encode it otherwise, or
  have none), by counters opened as the instructions' is, and
  unavailable where it is. Branches repeat exactly from run to run, the
  instructions only to about 1 ppm: a host interrupt inside a `rep`
  string instruction counts it twice, where no branch retires twice
  (eight runs of one busybox loop: the measurements, the instruction count).
- `wall_us`: from the command's start (before the image is read) to
  the stat's printing (after the journal's flush and the samples'
  write); `started_unix_us`, that start on the host's clock (µs since the
  epoch, where other processes' logs are: the benchmark harness's breakdown); `vm_us`,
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
  console's too, with `--console`; a RELEASE, the EXIT,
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

## Live environments (`picobox-host/src/env/`)

In six files: `env/mod.rs` (the module comment, and what the others
export), `protocol.rs` (the API socket's bytes, below), `server.rs`
(the server and its forked copies, snapshots, and checkpoints),
`start.rs` (starting one: booted, replayed, or restored), `client.rs`
(`Env` and `Snapshot`), and `list.rs` (the records, and `pbox ps`).

Agent harnesses start a container and run many commands in it, as
`docker run -d` and `docker exec` do, so `pbox` takes the same arguments
(`run -d --name -w -e --rm`, `exec -w -e`, `stop`, `rm -f`). `pbox run -d`
(`picobox_host::env::start`, of the run `picobox_host::env::plan` makes, as `pbox run`'s)
forks a process that boots the VM, listens on its API socket,
`run/<name>.sock` in the data directory (below, "The API socket"),
and serves the environment (`picobox_host::env::serve`); `pbox` prints the name
once the VM is up. With `--end-with <pid>` (`Options::end_with`: the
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
command ends (a known gap). `pbox replay <journal> --at` and `pbox restore
<file>` make a snapshot (Restore and Replay to an index, below), which
forks; with `--end-with <pid>` its process holds a pidfd of `<pid>` as
an owner, as a copy's, so it and its branches end once that process
does; without, it lives until it is stopped. The child lets go of the terminal at
once, since harnesses read `docker run -d`'s output until it closes,
and before booting closes every other fd it inherited (those without
close-on-exec: a caller's flock'd lock stayed held as long as the
environment lived) (with `--console`, the kernel's console goes to `run/<name>.console` beside it; `--trace`,
a line per syscall from outside the guest, is for `pbox run` and `pbox
replay`, and refused with `-d`, as `--sample` and `--stat` are: replay a daemon's journal with `--trace` instead;
`debugging.md`). Each guest socket
is two host fds (the socket and its epoll) in that process, so `pbox`
raises its soft `RLIMIT_NOFILE` to the hard limit at start, as docker
and Go do: under systemd's default soft limit of 1024 a guest ran out
at about 500 sockets. A client the server can't accept (out of fds at
the hard limit) waits while the guest runs on, not ending the
environment.

Our init serves the commands (`picobox-init`: `main.rs` its
start, `serve.rs` the background's loop, `spawn.rs` a command's
process and the default variables, `sys.rs` its syscalls, `dump.rs`
its tool mode, below in "An image of an environment"): a small static
program of ours (`picobox_host::INIT`, built for the bare-metal target as
the kernel is), a file of our layer over every image, `/pbox-init`
(`images.md`; an image's own is hidden), which the kernel boots as pid
1 with no arguments (as `ps` and /proc/1/cmdline show it; an orphan's
new parent, which it reaps). Every boot pays for init, about 30k guest
instructions
(the measurements, "Costs kept on purpose", have the parts); its memory
is in its .bss, and what a foreground entrypoint touches starts in the
page tables of its code, since that entrypoint's exec walks and frees
each page table init made, about 1.1k instructions a table. Its fds
are the VM's channels from boot, as sockets: 0
CONTROL (channel 0), close-on-exec, and 1 and 2 stdout and stderr;
/proc/<pid>/fd is the caller's alone, so no other process can reach
CONTROL. CONTROL carries **the exec protocol** (the third of
`design.md`'s three interfaces) both ways, the host's messages in and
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
`HOME` (the user's home, as runc's) and `HOSTNAME` (uname's nodename,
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
Each command is a vfork'd child (`SPAWN`; fork took more instructions)
in a session and process group of its own (setsid), its fds 1 and 2 init's, the stdout and
stderr channels, its output and errors apart, as `docker exec` keeps
them (a harness that wants them merged merges them: mini-swe-agent on
its side, our SWE-bench runner in the command, as SWE-bench's evaluator
needs). Its stdin is a pipe of its own, which init fills from `STDIN`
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
line (`pbox branch <name>`, `pbox checkpoint <name> <file>`, and `pbox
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
(`Server::at`, counted by `Source::responded` at each; a copy's goes on
from its original's, and a replayed start's from the replay's), so
`pbox replay <journal> --at` that index is a snapshot of the
environment as the command left it (`journals.md`). `pbox exec --index <file>` writes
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
replays. A request on the API socket is a step of 0.53 ms (`true`), where a
`pbox exec` process is 1.8, most of the difference pbox's own exec to
main (see the measurements): a harness that keeps one connection saves about
1.3 ms a step over one that runs `pbox exec` per step (Harbor's
`pbox.py` makes its requests through the Python binding, below:
the benchmarks). So a command is the VM's stdin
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
in the background the VM sleeps in that one POLL, after a first one of
10 s with no command that has it give its free memory back (
`memory.md`). `pbox run -i` reads its stdin in the host, so an
interactive run left idle keeps its memory: `-d` for a long-lived one. A busy job is no bar:
every 1,000 syscalls, a thread's or those of threads that hand the CPU
to each other (a pipeline's ends), the scheduler looks at the awaited
channels (a POLL with a timeout of 0, a journal event each while a
busy job runs beside the wait). A job that makes no syscalls holds out
the next command, a branch, a snapshot, a checkpoint, and a stop's
request (a known gap), until `pbox stop` kills it. What a background job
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
step (below) to go on in its place. Under Harbor a command that times
out ends its trial (the Harbor adapter, the benchmarks, "A step
past its timeout"); docker's harness would let the agent go on. One that takes the request answers
at once (`Reply::Taken`), and `pbox stop` then waits, however long (a journal's
end slow to write), for `Reply::Stopped`, sent once its journal is whole and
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
gc` sweeps those (`images.md`); its console stays, the
evidence of what killed it. The VM's teardown
(KVM's, 15-20 ms) comes after the answer, as `pbox run` exits before
it: for those milliseconds the stopped VM's memory is still the host's
(no other VM's: each is its own process's). So stop's answer means the name is free, the socket gone and the journal
whole, not that the process has exited: a caller that needs that waits on
its pid.

## The API socket (`run/<name>.sock`)

Every client reaches a live environment's server over its API
socket (Firecracker's term), `run/<name>.sock` in the data directory, a Unix
stream socket the serving process binds; a snapshot's is `<name>.snap`.
What it speaks is **the VM API**, the second of the three interfaces
(`design.md`): a client to the environment's server; the third, **the
exec protocol**, is the server's to init on CONTROL (above), and the
first, the hypercalls, `vmm.md`'s.
The clients are `picobox_host::env`'s (`Env`, `Snapshot`: `pbox exec`, `pbox
branch`, and the others; the benchmarks'; the Python binding's, below, Harbor's
`pbox.py` among its users). The VM API on it takes init's message
format (above: a type byte, a u32 length, the payload, little-endian),
an ask's type its `Ask`, a reply's its `Reply` (both in
`env/protocol.rs`). A connection carries one request, its first
message, then reads the reply until the server closes:

| Request | Messages | Reply |
|---|---|---|
| exec | init's `EXEC` (`x`), then `STDIN` messages (`i`), at most `MOST_STDIN` (64 KiB) each, an empty one last, and any `SIGNAL` (`k`) | messages `o` (output) or `e` (errors), the bytes, in the order the command wrote them; then `x`, the exit code (i32) and the journal index (u64), and with `--stat` (the EXEC's flag `COUNTED`) the count: a tag byte, 0 then the instructions (u64), 1 unavailable, 2 multiplexed |
| branch | `b`, how many copies (u32) | each copy's name, a line each, once all have answered (a copy's socket `<name>.sock`); fewer if a fork or a copy failed |
| snapshot | `k` | the snapshot's name, a line (its socket `<name>.snap`); nothing if it failed |
| checkpoint | `c` | the checkpoint's stream (`checkpoint.rs`), ending in `checkpoint::END`; cut short if refused (unrecorded) or failed |
| stop | `s` | `t` once the server takes it (a server that doesn't within ten seconds is killed, and the stop fails: below), then `s` once the journal is whole and the socket gone |

A snapshot's socket takes `b` and `s` alone. An exec's messages go to
init as they are (`Server::take_from_client`): the `EXEC` first, then each
of the rest once it has come whole (a STDIN once init has taken the one
before, above), so the client streams its stdin
(`pbox exec -i` sends it as it reads it, a thread of its own writing
while the replies come) and no exec's stdin is held whole. A message
past `MOST_STDIN` ends the command as a hangup does. The server watches
the client while its command runs (`Command`'s epoll, `watch`): for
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
removed with the socket when the server ends (`publish`, `unpublish`):
`{"name", "image", "pid", "pid_start", "started", "parent", "addr", "unreachable", "memory", "doing"}`, the image's
reference as `pbox run` was given it, the server's pid and when that
process started (`/proc/<pid>/stat`'s ticks since boot), its start in
seconds since 1970, and a copy's (a branch's or a snapshot's)
`parent`, `{"name", "index"}`, its source and the index it was
copied at, or null, and `addr`, where its servers are on the host
(Seeing a GUI program, below), or null (`--no-publish`, a snapshot), and
`unreachable`, a branch's listeners the host couldn't take at its
address, a line each saying why (`network.md`; `pbox branch` prints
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
(measured: two responses for each listing, which moved indexes and
broke the tests that fill a journal's FIFO exactly). `pbox ps` (`ls`
too) prints them as a tree by parent, oldest first: a line each, its
name, image, age (`5s`, `3m`, `2h`, `4d`), memory, and address, a copy's indented
under its source with `at <index>`, and one whose source has gone
under a `<name> (gone)` line; `pbox ps --json` prints a record a line,
with its `memory` in bytes and its `doing` (below).

What an environment has run is `recordings/<name>.doing` in the data
directory (`server.rs`'s `doing_of`), for people to see (`pbox ps
--json`'s `doing`, `pbox ui`), never the guest's: JSON lines, appended
as it goes, the owner's alone (0600: arguments can hold what a journal
does). The first is `{"journal"}`, its journal's full path or null,
written as the server starts serving (a copy's: its own journal, the
branch of its original's, and its own commands from there); then each
command's start, `{"argv", "started", "at"}`, its arguments (init's
EXEC's, `protocol::argv`), when it started in seconds since 1970, and
the journal index then, as the server gives it to init; and its end,
`{"code", "ended", "after"}`, its exit code, when, and the index after
it (its `x` reply's). `read_doing` folds them, a last line cut short
left out, into `{"journal", "running", "done"}`: the command running or
null, and every one that ended, oldest first. `unpublish` removes the
file with the record unless the environment was recorded: a
recording's stays once it is gone, how `pbox ui` finds recordings
with no live environment (`ps_shows_what_an_environment_runs`). It is a
file and not a request: reading a
file perturbs nothing, where a request would wake the guest into its
journal (above), and one sent while a command runs would wait for it to
end (the server accepts no other client meanwhile). A snapshot has
none: it runs nothing.

## pbox ui (`picobox-ui`)

`pbox ui [--listen <address>:<port>]` serves a page at 127.0.0.1:8216
(or `--listen`'s address; port 0 takes a free one) and prints where,
with a token: `pbox ui: http://127.0.0.1:8216/?token=<hex>`. It is a
client of what is above (`picobox_host` alone), with nothing of its own
in the host library, a crate of its own, `picobox-ui` (`serve(data,
listen)`, its page and assets), `pbox ui` (`pbox-images`') a call
into it, which runs `pbox replay` and `pbox branch` as the `pbox`
beside it:
an HTTP server of std's (`TcpListener`, a connection a thread, one
request a connection but for a screen's WebSocket; a request must come
within ten seconds), the page (`ui.html`, HTML and JavaScript embedded
by `include_str!`, on Preact and htm: `preact.js`, below) polling `GET
/api/history` every two seconds, each poll once the one before has
answered. It keeps no state of its own: it reads the records,
`recordings/`, the journals and `/proc`; only the frames it makes are
kept, beside their journals, and may be deleted. Every route but the page, its fonts, and
noVNC's files takes the token, as a query's `token=` or an `X-Token`
header (403 without, an unknown path too). The token is there because
the loopback is every local user's, and the actions run commands in the
environments.

| Route | Answer |
|---|---|
| `GET /` | the page |
| `GET /preact.js` | Preact and htm, htm 3.1.1's `preact/standalone.module.js` (npm's, by jsDelivr), vendored as one file by its sha256 (`picobox-ui`'s `PREACT`); no build step. The page in it is 301 lines, against 340 for the same page in plain JavaScript (2026-11-18), so it stays |
| `GET /fonts/<file>` | its two faces, IBM Plex Sans and JetBrains Mono, vendored in `picobox-ui/src/fonts/` (OFL) and embedded, so the page works offline |
| `GET /api/envs` | `pbox ps --json`'s records as an array, by start, each with `cpu` (its process's user and system time, seconds), `rss_anon` and `rss_file` (bytes, `/proc/<pid>/status`), `journal_bytes` (its `doing`'s journal's size, or null), `snapshot` (its socket is `<name>.snap`), and `screen` (the host listens at its address's port 5900, read from `/proc/net/tcp`: a connect would wake the guest into its journal) |
| `GET /api/history` | `{"host", "data", "now", "envs", "lanes"}`: the host's name, the data directory, the time (seconds since 1970), `/api/envs`'s records, and a lane for each environment (not a snapshot) and each recording with no live environment (a `recordings/*.doing` whose journal, a regular file, is still there: a FIFO's bytes are its reader's). A lane is `{"name", "live", "running", "journal", "parent", "image", "start", "end", "steps", "copies"}`, and if its journal is read, `"events"` and `"branched"` (the index a copy's own file begins at, its parent's part's end). Its steps are its own commands, from its journal (`journal::commands`, from `branched` on), each `{"argv", "at", "after", "time", "code", "ended"}`: the EXEC's index; the next one's, or for the last its end as `doing` noted it (none while it runs: a live journal's count grows), or a recording's events' count; its host time; and its exit code and end from `doing` (matched by its arguments and the server's index, one on: it counts the read that brings the command). Not recorded (or its journal unreadable), its steps are `doing`'s alone, the server's indexes, and its `journal` null: nothing to replay. Its copies are the live branches and snapshots taken from it, each `{"name", "at"}`, the index it was taken at; a live lane's `end` is null. The journals read are kept in memory by length and time, read again once they change |
| `GET /api/env?name=<name>` | the environment view's, of a live environment: `{"record", "connections", "ram", "journal"}`, its record (`/api/envs`'s), its connections as the host sees them from `/proc` alone (`/proc/<pid>/fd`'s sockets and `/proc/net/tcp`; a connect would wake the guest), each `{"kind", "local", "remote", "state"}`, a listener at its address (`listen`), or a TCP socket of its own (IPv4 or IPv6, in any state but listening: open, or opening or closing), `accepted` (on a listener's port) or `dialed`; and if recorded, its RAM (`-m`, from the journal's header) and its journal by kind: `{"file", "events", "calls", "network", "rest", "growth", "commands"}`, its own events' count, each call's count by name (a POLL's own timeout a POLL), the bytes RECVs and ACCEPTs on channels but CONTROL brought and the rest, the bytes so far at about 200 times, and its commands, each `{"time", "argv"}`; 500 for no such environment |
| `GET /api/journal?name=<name>` | the journal of a live environment or a recording, its file as it is, to download (a FIFO's refused: its bytes are its reader's). A query's values are %-decoded, as a name can be anything `--name` was given |
| `POST /api/exec` | `{"name", "command"}`: the command in `sh -c`, by `Env::exec` with no input; `{"code", "at", "stdout", "stderr"}` once it ends, its output held whole |
| `POST /api/branch`, `/api/snapshot` | `{"name"}`: the request `pbox branch` (of an environment or a snapshot) or `pbox snapshot` makes; `{"name"}` of the copy |
| `POST /api/stop` | `{"name"}`: `pbox stop`'s request, of an environment or a snapshot; `{}` |
| `POST /api/checkpoint` | `{"name"}`, a recorded environment's: its checkpoint written beside its journal, `<journal>.<seconds>.checkpoint`, where `pbox replay --at` finds it; `{"file"}` |
| `POST /api/screen` | `{"name"}`, on demand (a click): a desktop's screen, kept by step for a recorded one as a frame is (`<journal>.frames/live-<after>.xwd`, `after` its last command's end), so a second look costs nothing; else from a copy, never the environment itself, as watching must not change what is watched: a branch of it (between commands, copy-on-write: the request waits while a command runs, so the page takes none then), `xwd -root -display :0` in the branch, the branch stopped and its journal and its `recordings/<name>.doing` removed; the XWD file as it is, which the page draws. The environment's commands, its `doing` and its journal's, are as they were; the branch's request wakes it, a few reads with no input in its journal (as any request's, above) |
| `POST /api/frame` | `{"journal", "after", "kind"}`: the recording at `after` (1 to its events' count, else 500) as a picture, made once and kept beside the journal, `<journal>.frames/<after>.<kind>` (written aside under a name of its own, then renamed; one that can't be written is answered all the same), read from there after. `"txt"` (the default) is its output so far, stdout and stderr, from the journal replayed offline from its boot to `after` (as `pbox replay`, its output kept: a checkpoint holds none); `"xwd"`, a desktop's screen there: `pbox branch <journal> --at <after>` (from the nearest checkpoint, a process of its own as it forks), `xwd` in the branch, the branch stopped and its journal and its `.doing` removed, the screen taken or not |
| `POST /api/branch-at`, `/api/snapshot-at` | `{"journal", "after"}`: `pbox branch <journal> --at <after>`'s branch, kept, or `pbox replay <journal> --at <after>`'s snapshot; `{"name"}` |
| `POST /api/checkpoint-at` | `{"journal", "after"}`: the snapshot there, its checkpoint written beside the journal (`<journal>.<seconds>.checkpoint`), the snapshot stopped; `{"file"}` |
| `GET /novnc/<file>` | noVNC 1.6.0's files, a path out of its directory none (404): GitHub's archive of the tag, fetched into `<data>/novnc/` by the first such request (one at a time) and checked against its sha256 (`picobox-ui`'s `NOVNC_SHA256`); 502 if it can't be, and the next request tries again |
| `GET /vnc/<name>` | a WebSocket (RFC 6455) bridged to the environment's port 5900 at its address (a desktop's VNC server: Xvnc in the desktop images): the client's frames' bytes to it, its bytes back as binary frames, the client's first offered subprotocol answered; other control frames than a close (answered with one, the bridge then ended) dropped. 404 for an environment with no address or a request with no key, 502 with nothing on 5900 |

A failed action answers 500 with `{"error"}` (an unknown action too).
The page's design, its fonts, type scale, colours, radius and spacing,
is `picobox-ui/DESIGN.md` (impeccable.style's rules, the user's
choice, 2026-11-18).
The page is the history: every environment and recording a lane of
its steps on one time axis (left to right, each mark at its time, at
least 2% after the one before), a branch a lane leaving its source's at
the step it came after, with an elbow, in one card with its source; a
snapshot a hollow labelled mark on its source's lane, never a lane; a
live lane ending at "now". Each lane's label has its name (a recording's with its journal's last two
path parts beside it, the whole in its title) and state in
words ("running a command", "idle", "recording, ended"), where it came from
("branch of ui-agent after step 2"), its image and private memory
(RssAnon: the shared image pages aren't its own); a desktop's (`screen`)
has "Take screen", its screen taken on demand, and "Open screen", noVNC's
`vnc_lite.html` at `/vnc/<name>`. The header has the host, the data
directory (the host's first label and the directory's last two parts, the whole in its title), the counts (live, running a command, snapshots, private
memory, journal bytes), and a labelled filter (name, image, command).
Picking a mark fills the inspector: the step ("After <command>"), its
exit and time, its journal range, its output or screen there (a frame,
replayed), "Branch here", "Snapshot here", "Write checkpoint", the
copies taken there, and at a live lane, a box to run a command at its
live end, and its stop. Beside "Take screen": "Taking a screen adds
three reads with no input (~90 B) to the journal; replay is unchanged"
(a known gap); a frame replayed from a journal adds nothing to it, and
interacting through noVNC is input, so journaled. The page polls only
while it is shown. A live lane's name opens its environment view
(`#env=<name>`): "Now", its screen (taken on demand, or once "Open the
live screen here" embeds noVNC, that alone) or the command it runs; "Machine", its
private memory, shared pages, CPU (its process's, all its threads', the
rate between two reads) and limit; "Connections", as the host sees them; and
"Journal", its size against its memory, the network's bytes against the
rest, its events by kind in words, its growth over the session with its
commands marked, "Replay to a moment" (back to the history, its last
step picked) and "Download journal"; with "Branch now", "Snapshot now",
"Write checkpoint" and "Stop".
The handshake's SHA-1 is
ring's and its base64 the base64 crate's, each already in the build
(ring the host's, base64 ureq's). Tests: `the_ui_draws_history` (a
recorded environment's lane, its steps and exit codes; a branch's lane,
its own steps alone and where it branched; a snapshot a copy and no
lane; a recording once stopped; a snapshot and a checkpoint at a step;
the library served), `the_ui_shows_an_environment` (its RAM, its
listener on 5900, its journal's calls and commands, the download, the
token), `the_ui_lists_and_acts` (the
page without the token, the list refused without it or with a wrong
one, an exec through the page's POST and its record in the list, a
branch under its source, a snapshot branched, a checkpoint beside the
journal, the stops, a failed exec's 500), `the_ui_replays_a_recording_to_a_command`
(three commands' steps, the last's to the journal's end; the first's
and the second's output so far, kept beside the journal and read from
there; an index past the journal's, or 0, refused; a branch at the
second with the first two's files alone; its steps once the
environment is gone), `the_ui_serves_novncs_files_alone`
(a data directory of the test's, no fetch), and `the_ui_bridges_a_screen`
(`screen` once busybox's `nc` listens on 5900, RFC 6455's example key's
accept, 70,000 bytes back in frames of both longer heads, a close
answered).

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
random hex, or `pbox run -d --name`'s.
There is no restore in place (Snapshot's branch, below).

`pbox branch <name>` copies a live environment between commands: the copy is a
new environment, with a new name and socket, in the state the original was
in, and the two go on apart. The environment stops at init's read
of its next request: its `Server` responds to it with -EAGAIN, nothing yet, and
stops the VM (its `stdin`'s `None`), so each side goes on waiting for a
command, the journal holding that response as any.
Asked for while a busy job runs, the request wakes init's read at
the next look, as a command does (above), and the read runs once the
threads ahead of it have had their turns: up to a slice of 1,000
syscalls each (1.7 ms of busybox `echo`s). `serve` reads the vCPU's state (`Vm::save`) and forks the host process:
the copy's guest RAM is the host's copy-on-write copy, so branching copies
nothing, and a page is copied when either side writes it. KVM keeps a VM
to the process that made it, so the copy makes its own KVM VM over that
RAM and a vCPU in the original's state (`Frozen::resume`): registers,
segment and control registers, the `xsave` area, XCR0, and the syscall
MSRs. They are read after one more `KVM_RUN` with
`immediate_exit`, which first completes the `out` of the RECV on STDIN just responded to.

What lives outside the VM is the copy's to sort out. Host sockets stay
the original's, since a connection can't be in two places: the copy's
`Net` responds with `ECONNRESET` for them, and a wait finds them ready at once.
Its listeners are its own again, at an address of its own, before it
resumes (`network.md`; with `--no-publish`, the original has none on the host).
This is decided (2026-10-20), and it is what every
other branching or snapshot system does (Firecracker, E2B, and Modal drop
connections; DMTCP checkpoints both ends; related work): a program
that wants the network again reconnects, so a branch point should sit
between commands, not inside a download.
The journal (with `--journal`) isn't copied: the copy journals to
`<file>.<name>`, a branch of the original's (`journals.md`), whose
header points at `<file>` and at how far it had come at the stop (the
`Record`'s length then, which the forked copy holds), then only the
copy's own responses (and a branch of the copy points at the copy's), so
each branch's journal, read through its parents, replays from the start;
a journal is written an event at a time, so its parent has all of what
it points at. The copy writes that header once its socket is bound
(`own`), so a copy that fails before it serves leaves no journal. A
request that fails before the fork (the VM's state unread, no fork)
fails to its caller alone: the original drops its connection unanswered
and goes on serving.

`pbox branch <name> --copies <n>` (`Env::branches`, and a snapshot's
`Snapshot::branches`) makes n copies at one pause: `serve` saves the
vCPU once and forks n times in a loop, then goes on; each child sets
itself up (its KVM VM, its socket and record, its journal) in its own
process while the next is forked, so on several cores they do so at
once, and each writes its name, a line, to the one connection the
client reads to its end. Each copy is a branch as above, its journal a
branch of the original's at the same index. If fewer names come than
were asked for (a fork failed, which ends the loop, or a copy did), the
client stops those that came, and the branch fails; none asked for is
refused before the ask. Of each copy only its fork is the original's,
about 0.15 ms; the pause and the resume are once a batch: 64 copies of a warm Python
environment are ready in 14 ms on 15 cores (73 ms on one), and 1,000 in
0.33 s (2.3 s on one; the measurements).

Costs (the benchmarks; the numbers are in the measurements, A
start, a step, and a branch on Linux 7.0): the original's `fork` copies
page tables (guest RAM is in 2 MiB pages, so they are few), and the copy
is a new KVM VM and vCPU, ready in 1-3 ms. The price comes
after: the first write to a shared page copies it, 4 KiB at a time, in
the original as in the copy; reading costs nothing extra. So a copy
costs what it writes, and an original that only serves as a template,
never run again, costs nothing.

## Snapshot (`Env::snapshot`, `pbox snapshot`)

`snapshot` keeps an environment's state, between commands, to come back
to: what assistants (taking back a step), RL, and tree search want. A
snapshot is the hub of a state's forms (`design.md`): a
checkpoint is written from one and restored to one, and a recording
replayed to one. The environment stops as for a
branch, `Vm::save` reads its vCPU there, and `serve` forks the process; the
child, the snapshot, instead of resuming, keeps guest RAM and the image (shared copy-on-write
with the environment, which goes on) and the vCPU's state, and lets the
KVM VM go (`Vm::freeze`), so it holds no VM and runs nothing. It
serves `<name>.snap` beside the environment's API socket (`keep`), not a
`.sock`, and drops a command (it runs nothing; above). A restore's or a
replay's is the same server (`hold`), started on its own (`start.rs`'s
`snapshot_at`) with no environment it came from. It answers three requests,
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
  <file>`): its state as bytes (Checkpoint, below), a recorded
  environment's snapshot's alone.
- **stop** (`Snapshot::stop`, `pbox stop <snapshot>`; never busy, so never
  killed): it ends, its memory freed.

A copy made from a snapshot is the environment of a branch in all else:
host connections reset (`ECONNRESET`), and a journal of its own (with
`--journal`). A snapshot has none: it keeps the environment's journal's
(a restore's, the checkpoint's journal's; a replay's, the one replayed)
name and its length at the snapshot (in its forked `Record`), and each
copy's journal is a branch of it there (as a branch's is, `own`), in
`<file>.<name>`; so a branch of a snapshot replays from the start, without
the commands the environment ran after the snapshot, and the snapshot
costs the same whatever the journal's size. The environment only appends
to the file, stopped or killed (a step past its timeout,
the benchmark harness) included, and nothing records over a journal
(`journals.md`), so what the copies point at stays as long as the file
does. The processes that serve
environments and snapshots ignore `SIGCHLD`, so the copies they fork,
ended, leave nothing behind. Each forked child first lets go of its parent's socket
path (`disown`), so that if it fails before it has its own, it doesn't
remove the parent's on its way out. With `--console`, each copy (of an
environment or a snapshot) writes its kernel's console to its own
`run/<name>.console`; a snapshot runs nothing, so it logs nothing.

Costs: a branch of a snapshot was measured on the first host (until 2026-11-09) only, to
measure again here. A snapshot (`pbox snapshot`, from the command line)
of a Terminal-Bench image's environment, 4 GiB, takes 5 to 9 ms
(2026-11-12), 120 kB of its own when taken, then what the environment
rewrites after it. Of a recorded busybox environment with a 200 MB
journal on the old host's ext4 disk, 5.6 to 6.7 ms (2026-11-13), as with a
1 MB one (4.8 to 6.2), where copying the 200 MB journal, as a snapshot
did before, took 83 to 166 ms. The first request to a new environment,
whatever it is, takes longer when the image's files are cold in the host's page
cache: the guest is still booting to its first wait for a request, reading the
image's pages from disk (it is mapped in place). fix-git's 12 mapped
files (317 MB) evicted (`posix_fadvise` DONTNEED), a new environment's
first snapshot took 444, 858, and 960 ms, and 5 ms warm right after, in
three alternations; a first `pbox exec true` behaves the same (231 ms
cold, 6 ms warm). So the fork is not it, and Harbor's first snapshot
(0.27 to 1.06 s) was this. A fix would be `pbox run -d` returning only
once the server waits for its first command, which moves the cost into
the start, where it belongs, but doesn't remove it.

## Checkpoint (`Env::checkpoint`, `pbox checkpoint`)

A checkpoint is a snapshot as a byte stream, to move an environment to
another machine or keep it past the host's life:
`pbox checkpoint <name> <file>` writes a snapshot's (of a
recorded environment) to a file, a new one as a journal is (one there,
the environment's own journal too, is refused), and `pbox restore
<file>` makes a snapshot of one again (Restore, below). Of a live
environment, it is its snapshot's, the snapshot then stopped
(`Env::checkpoint`): one writer. Only
these explicit commands make one. Files only, and always pointing at a
journal (cut both: the pipe through stdin and
stdout, and an unrecorded environment's checkpoint, were removed); an
unrecorded environment's, or its snapshot's, is refused, leaving no file.
Written in one pass and read in one. The format is
`checkpoint.rs`'s module comment: the run's journal header (`Header`:
the image's digest, the command, and the rest, RAM's size among them),
pointing, as a branch's journal's does, at the environment's journal so
far (its full path, the checkpoint being written anywhere, and its end),
the vCPU's state (`picobox_vmm::Cpu`, KVM's structs as they
are), then extents of guest memory
(address, page count, bytes). The journal isn't in it: a checkpoint of
a recorded environment needs its journal at the same path, there or on
another machine, or its restore fails naming it; `pbox journal --flatten
<journal>` writes the journal whole (its parents' events in it), the
way to move one alone. The image isn't in it: the target maps its
own copy by digest, which must be in its store (`pbox pull
<name>@sha256:<digest>`: the checkpoint has no repository name to pull
from). Nothing checks it came from the same build of `pbox` (the user's
call: no versions between our own components, so one from another build
may misbehave), and nothing calls `fsync`.

Writing: the snapshot's child writes the checkpoint to the client and
exits (`write_checkpoint`), so an
environment checkpointed goes on after the ~1 ms its snapshot takes,
then gives back its free memory as after any snapshot (`AfterBranch`,
Branch above; a checkpoint left it alone before a later change). The child finds the pages with `PAGEMAP_SCAN` (Linux
6.7) over its own copy of guest RAM, before it writes anything: pages
present or swapped out, not the shared zero page, and not all zeros (RAM
is in 2 MiB host pages, mostly zeros at first); not the image's, which
the guest never writes (`files.md`'s I1). The stream ends in a mark
(`checkpoint::END`), which the client checks: one cut short (the writer
failed, or was killed) fails `pbox checkpoint`, which removes the file.
`checkpoint::pages` reads one's pages back without a VM, each with its
guest address (the benchmark harness diffs successive checkpoints by them).

Costs: the measurements ("Checkpoints").

## Restore (`picobox_host::env::restore`, `pbox restore <file>`)

`pbox restore <file>` makes a snapshot of a checkpoint, its image
already pulled, and prints its name. It reads the stream eagerly into a
fresh VM's memory (`checkpoint::read`; mapping the file instead would
split RAM's 2 MiB pages into 4 KiB ones on the guest's writes), a
`picobox_vmm::Frozen`, which a forked process holds as `pbox snapshot`'s
does (`snapshot_at`), opening no journal. Each branch of it resumes as a
branch's copy does: host connections reset, the kernel's console as it
was (no `--console`: the kernel read its flag at boot); and records on
from the checkpoint's journal, a branch of it in `<journal>.<name>`
beside it, so it replays from boot (`journals.md`). With `--end-with
<pid>` the snapshot and its branches end with that process (above);
without, it lives until it is stopped.

## Replay to an index (`picobox_host::env::replay`, `pbox replay <journal> --at <index>`)

A recorded environment is had again at any event of its journal, even
once it is gone: `pbox replay <journal> --at <index>` replays the events
up to the index, from the nearest checkpoint beside the journal at or
before it, and keeps the VM there as a snapshot (`snapshot_at`, as Restore's),
printing its name; each branch of it records on in `<journal>.<name>`
(`journals.md`, "Indexes, and replaying to one"). The index counts events; a harness takes the one
after a command from `pbox exec --index` (above), and `pbox journal
<journal>` lists each command and download with its index, to pick one.
Without `--at`, `pbox replay` runs the journal offline instead
(`journals.md`). `--end-with`, as for Restore.

## Python (`picobox-py`)

`picobox` is a Python module over `picobox_host::env` (PyO3, the stable
ABI, one build for every Python from 3.9), so a Python harness drives
environments with the client `pbox` is, no protocol of its own:

- `picobox.run(image, args=[], *, memory=, publish=, seed=, journal=, cwd=,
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
  `.checkpoint(path)`, `.stop()`, and `with ... as env:`, which stops
  it; `Snapshot.start() -> Env`, `.checkpoint(path)`, `.drop()`, `.name`; `picobox.list()`,
  every environment and snapshot there is, this process's or not, a
  dict each: its record as `pbox ps --json` prints it (above);
  `picobox.digest(image)`, the manifest digest (`sha256:<hex>`) a start
  of `image` runs, from the store's names, or None. `exec` with `env`
  runs the command under `env K=V...`, as `pbox exec -e`; an argument
  (or `cwd`) of 128 KiB or more is `OSError` E2BIG, as `pbox exec`'s
  execve refuses it; past `timeout` seconds the environment is stopped
  (nothing ends a command alone) and `picobox.Timeout` raised. A start's
  or (of an environment this process started) a command's `Timeout`
  says what each thread of the `pbox` serving it was doing (its state,
  kernel wait, and CPU ticks, from /proc), read before it is ended.
- Errors: `picobox.Error` (a `RuntimeError`) for a start that failed
  (`pbox`'s error), an environment not there or ended ("no such
  environment", "the command ended unfinished"), and `picobox.Timeout`
  (an `Error`); `OSError`, with its errno, for the rest of the socket's
  and files' errors. From `exec`, an `Error` (a `Timeout` too) carries
  `stdout` and `stderr`, bytes, as far as the command's had come: what
  an agent reads next.

A start spawns `pbox` (`pbox run -d`, `pbox branch`), never a fork: a
fork inside a Python process of many threads could deadlock its child
on a lock another thread held. The `pbox` is `PICOBOX_PBOX`'s, else
one beside the module, else the PATH's. Unless `detach=True`, the start
passes `--end-with` this process (above), so a Python process's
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
attached server once it is stopped. Everything else is a request on the API socket, in the
calling thread, with the GIL released: a warm `exec` of `true` is
the measurements'.

Built for Python with `uv tool run maturin build --release -m
picobox-py/Cargo.toml` (its pyproject.toml names the module `picobox`, the
Rust lib being picobox_py beside the crate `picobox-host`; a wheel in
target/wheels; `uv pip install` it
into the harness's environment: Harbor's is the benchmarks'); the benchmark harness
builds it as an artifact of its own build instead and puts it on
Harbor's PYTHONPATH (`harbor.rs`'s `python_path`), as pbox.py's PBOX is
the tree's `pbox`; `tests/features/python.rs` (the
features tier) builds the module as an artifact of the test and runs
each call against live environments, and a killed Python process's
end of its environments.

## Files in and out

An assistant's uploads and results go over the command channel, with no
host mount, as commands: a file in is `cat > path` with the bytes as its
stdin (`pbox exec -i`), and out, `cat path`; a directory, `tar -x` and
`tar -c` (Harbor's environment). The command reads its
stdin straight from the VM's, in large pieces (with the sh command
server, an argument went through the shell's `read`, a byte at a time,
17 us a byte, so 300 KB as `printf` arguments took 19 s, and 12 ms as
stdin; 50 MB, 1 s in and 0.3 s out). What a command left of its stdin
is dropped, so the next request is read where it starts. A missing path fails with the shell's message on
stderr. What goes in is input, so the journal keeps it (a large upload,
a large journal); what comes out is output, not kept.

## An image of an environment, and copies out (`Env::image`, `pbox image`; `Env::cp`, `pbox cp`: `picobox-host/src/env/dump.rs`)

Both run our init's tool mode, `/pbox-init dump [--changed] <path>`,
as an ordinary command (an EXEC), which writes a tar of the path on its
stdout (its format: "The dump's
format"; `picobox-init/src/dump.rs`: init sees its arguments, where as
pid 1 it has its name alone). Without `--changed`, everything; with it,
only what lacks statx's NODUMP, what the run made or changed
(`files.md`). Its entries are named by their paths without the leading
`/`, a directory's with a trailing one (`dump /d` gives `d/`, `d/a`,
...; `/` itself is no entry), parents first, with mode, uid, gid and
mtime (seconds; one before 1970 as 1970): files, directories, symlinks,
devices, fifos, and an inode's later names as hard links to its first
(by inode, in the walk's order); sockets, xattrs and holes are left out
(a hole is zeros). Each is a ustar header, after a pax header (`x`) when
its name or link passes ustar's 100 bytes or a number its octal (a size
of 8 GiB, a uid past 2,097,151). /proc, /dev and /sys, the kernel's,
are skipped. GNU tar and Python's tarfile read it (`dump_writes_a_tar`).
With `--changed`, each changed directory's names go to stderr, for the
host's deletions and renames: its path from `/`, then a record an
entry, `<inode> <d or -> <name>` (`d` for NODUMP, the image's
unchanged; the inode in decimal), every name in it (the root's proc,
dev and sys too); each record NUL-ended (a name may hold a newline),
and nothing else written there; a deleted name is in no record
(`dump_changed_writes_the_changes`). Any error (a path that vanished,
one past 4,096 bytes, a write that fails) ends the dump, `dump: <path>:
errno <e>` on stderr and exit code 1, its tar cut short; a bad usage,
code 2. The output goes in 64 KiB writes.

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

`pbox cp <name>:<path> <dest>` is as `docker cp` out of a container: it
runs `dump <path>` in the environment and unpacks the tar on the host
(`unpack`): a file to `<dest>`, or into it under its own name if it is
a directory; a directory as a tree at `<dest>`, or under its own name
in it. A directory's mode is set once all in it is written; nothing goes
outside `<dest>` (an entry through a symlink the tar made, or with `..`,
fails the copy).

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
command (`cat > f <<'EOF'`) go to the shell with it (`<<-`, which
strips tabs, is refused: none of them uses it). In order:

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
  so the build first waits for the last exec's stdin thread to end.)
  A RUN is cached by BuildKit's rule: its key is the image so far (its
  manifest's digest: every layer before it, a COPY's files among them,
  and the config, so ENV, USER and WORKDIR), the command and its
  variables (the ARGs and ENV), not what the command fetches; so, as
  docker's, a cached step isn't run again when what it downloads has
  changed upstream (`--no-cache` runs every RUN, its entries kept).
  `builds/cache/<key>/` holds `entry`, the journal index after the
  command and the layer's digest and size, and `journal`, written aside
  and renamed once the layer is stored (one there stays). A hit runs
  nothing (no guest starts): the layer is reused and the journal linked
  into the record; if the layer has left the store, it is made again
  from the journal (`replay_run`, below), the same digest, so the later
  steps' keys still match, and if that replay fails (a kernel since that
  runs it otherwise) the entry goes and the RUN runs. A COPY is cached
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
neither reads nor removes `builds/` (a known gap).

## Seeing a GUI program

A GUI program's display lives in the guest: an X server and a VNC server
on it (the desktops' Xvnc, both in one, on 5900; wine-gui's Xvfb and
x11vnc, with noVNC serving that to a browser on 6080). A guest's TCP
listener is also one on the host at its environment's address
(`network.md`), which `pbox ls` shows: with 127.0.81.1 there, from a
laptop `ssh -L 5900:127.0.81.1:5900 <dev machine>` and a VNC client at
localhost:5900 show a desktop (for wine-gui, `ssh -L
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
environments with `--no-publish`, as Harbor's and
the soak's are, a harness reaching its guest through exec.
the Wine image is such an image, Notepad++ under Wine (the README's
commands build, load, and run it with `pbox run -d --publish`). Its command starts Xvfb, waits until it takes
connections (Notepad++ started before that exits, "nodrv_CreateWindow"),
then openbox, `x11vnc -noshm -localhost -rfbauth`, websockify on
0.0.0.0:6080, and Notepad++. Every guest listener is on the host's
loopback at the environment's address, where any local user can reach
it: x11vnc's `-localhost` keeps it to the guest's loopback, but that
listen is the host's too, so its 5900 is reached there beside noVNC's
6080. So the VNC server takes a password, which the host writes into the guest's `/root/vnc-password`
(`pbox exec -i`); x11vnc starts once it is there. A guest's randomness
comes from its run's seed (`time.md`), so a secret made inside a guest
(a key, a token, a password) is predictable to whoever knows or guesses
the seed: secrets a guest needs come in from the host. What comes in
is input, kept in the journal, so `pbox` creates journals and
checkpoints for their owner alone (0600, whatever the umask).
The window manager is for Wine: without one, winex11 waits up to 2 s
for a WM_STATE change only a window manager sends, so typing lagged by
seconds; with openbox a key reaches the window in about 25 ms
(2026-11-14).
a benchmark image is a Linux desktop the same way: Xfce 4.18 (its
session, xfwm4, the panel, xfdesktop, on a D-Bus session bus) and
Firefox ESR opening a local page, then a site, run with `-m 4g` and
otherwise started as `wine-gui` is (each with an address of its own),
but for its display: TigerVNC's Xvnc, the X server and VNC server in one,
on :0 and port 5900, with no noVNC or websockify in the guest (a browser
sees it through noVNC and websockify run on the host:
a benchmark script, which measured Xvnc against Xvfb and x11vnc,
the measurements); the password goes in before it starts, as Xvnc takes it
then. The desktop, the pages, and typing
and clicks through VNC are as under docker, the captures the same pixels
but a scrollbar's (2026-11-14), with no kernel change. xfwm4 runs
without its compositor: one coming up after Firefox's window has Firefox
reset its renderer, after which the window stays black or empty, under
docker 1 start in 3, here every start (the schedule is the same each
time). a benchmark script runs the same start.sh on Ubuntu 24.04,
its `$BROWSER` Mozilla's Firefox and no `$SITE` (2026-11-16).
Both desktops take `-e SCREEN=WxH` (1280x800 without), `-e DPI=N` (96
without: Xvnc's and Xfce's Xft/DPI, so text and widgets grow on a small
screen), and `-e VNC_PASSWORD=none`, which starts Xvnc with no
password (`-SecurityTypes None`) instead of waiting for one; but every guest listener
is on the host's loopback, and a shared host has several local
users, so a desktop without a password is open to every one of them.
The desktops' Firefox reaches the internet as it starts, unless told
not to: its background services (telemetry, updates, safe browsing)
resolve names at the image's resolver (8.8.8.8) and fetch over TLS,
24 MB in a two-minute session (the desktop sessions, 2026-11-17, a recording discarded
for it). A measured session first points the guest's DNS at its own
loopback, where nothing answers (`echo nameserver 127.0.0.1 >
/etc/resolv.conf` before start.sh), and gives Firefox a profile
with its background services off, as a benchmark script
does.
A screenshot is taken in the guest and copied out:
`pbox exec <name> sh -c 'xwd -root -display :0 | xwdtopnm | pnmtopng > /tmp/shot.png'`
(desktop-ubuntu's netpbm), then `pbox exec <name> cat /tmp/shot.png > shot.png`;
the figure is arranged first by the benchmark harness's script
(`pbox exec -i <name> sh -s wide < figure.sh`, or
`small`, on a desktop run with `-e DPI=120`, Wikipedia's main page as
`SITE`, and `-e SCREEN=1400x420` or `720x450`: Firefox and an
xfce4-terminal's `ps` list, its pid 1 our init, and in the wide one
Xfce's About window beside them, its System tab).
