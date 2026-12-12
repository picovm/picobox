# Running: `nook run`, live environments, and branches

`nook` runs images as `docker run` does, keeps environments alive for
harnesses as `docker run -d` and `docker exec` do, and copies a live
environment, copy-on-write, between two commands.

## Running an image

`nook run` starts an image as `docker run` would: its config (read from
the data directory by `store::config`; the kernel never sees it) gives
the entrypoint and command, which `--entrypoint` and the command line
override (`Config::argv`), and the rest of the run (`Config::run`, which
the tests use too): RAM (2 GiB, or `-m` as `512m` or `8g`; files are not in it), the environment (with
Docker's default `PATH` and `HOME` when missing), and the working
directory, which the boot block passes to the kernel (created if
missing). Destroying a VM takes about 10 ms (KVM waits for RCU grace
periods), so `nook run` exits first: a child inherits the VM and tears it
down once `nook` is gone. The child shares `nook`'s memory (`CLONE_VM`; a
fork copied guest RAM's page tables, 2 ms), and `nook` closes its stdio
before making it, so a harness reading the output until it closes
doesn't wait out the teardown (`busybox echo` takes 5 ms end to end).

## Live environments (`crates/host/src/env.rs`)

Agent harnesses start a container and run many commands in it, as
`docker run -d` and `docker exec` do, so `nook` takes the same arguments
(`run -d --name -w --rm`, `exec -w -e`, `stop`, `rm -f`). `nook run -d`
forks a process that boots the VM, listens on `run/<id>.sock` in the
data directory, and serves the environment (`host::env::serve`); `nook`
prints the id once the VM is up. The child lets go of the terminal at
once, since harnesses read `docker run -d`'s output until it closes
(with `--log`, the kernel's log goes to `run/<id>.log` beside it).

The kernel knows nothing of this: the VM's program is a small POSIX `sh`
script, the command server, which starts the environment's own command
in the background (its output dropped, as `docker run -d` keeps it out of
`exec`'s) and then reads commands on its stdin and runs each in a subshell
with stdin empty and stderr merged into stdout (what mini-swe-agent and
SWE-bench's evaluator read). A command comes as lines (the directory, the
argument count, the arguments, with `\` and newline escaped, which the
script undoes only in those that have a `\`: undoing takes a command
substitution, a fork, and it was a third of a step); after its output
the script prints a random per-environment nonce and the exit code,
which the host strips. The client side is one, `host::env::Env`
(`start`, `open`, `exec`, `put`, `get`, `branch`, `snapshot`, `restore`,
`undo`, `stop`: a request on its socket or a snapshot's each, but
`start`, which runs `nook run -d`): `nook exec`, `nook branch`, and the others are it,
from the command line. `exec` sends a command and gets its output
in chunks, then its exit code (`nook exec`'s own); `nook exec -e` runs the
command under `env`. `python/kernook.py` mirrors it for trainers and
harnesses in Python (the same names, `open` being `Env(id)`; stopping
runs `nook stop`, for its fallback below, and undo `nook undo`, the simple
route for a call that is rare), and a step costs 0.5 ms (`true`;
the benchmarks, load ~20) where a `nook exec` process costs 1.5. So a command is the VM's stdin
and its output the VM's output: `--record` journals an environment like
any run, and `nook replay` replays it with no server at all.

The environment lives until `nook stop`, whatever its own command does, as
E2B's and Modal's sandboxes do: under docker a container ends with its
main process, so harnesses give it one that waits (`sleep 2h`, `tail -f
/dev/null`). We accept that and run it, but need none: `nook run -d
python:3-slim` is enough, the image's `python3` exiting at once.

Commands run one at a time, in arrival order. While the server waits for
the next one, the whole VM waits (a read of stdin is a call to the
host), so nothing in the background runs between commands and the
monotonic clock doesn't move, but the wall clock catches up to the
host's time when the next command arrives (`time.md`); a command a
client gave up on (a harness's timeout) runs to its end, its output
dropped, and the commands after it wait. One that never ends (a server,
a loop) would hold the environment, so `nook stop` gives an environment a
second to take its request and then kills its process (the socket's
owner, as a pidfd from `SO_PEERPIDFD`, so the kill can't reach another
process that took its pid; the serving process binds it, not the `nook run
-d` that exits once it is up): a harness that times out a step can
always stop the environment and start another, or restore it to a
snapshot taken before the step (below), which ends the command with
the process serving it. Ending just the command would need the host to
signal the guest while it runs, which the boundary has no way to do:
only the guest makes requests.

## Branch (`Env::branch`, `nook branch`)

`nook branch <id>` copies a live environment between commands: the copy is a
new environment, with a new id and socket, in the state the original was
in, and the two go on apart. The environment pauses at the server's read
of its next command (its `Server` answers the read with `Interrupted`), and
`serve` reads the vCPU's state (`Vm::save`) and forks the host process:
the copy's guest RAM is the host's copy-on-write copy, so branching copies
nothing, and a page is copied when either side writes it. KVM keeps a VM
to the process that made it, so the copy makes its own KVM VM over that
RAM and a vCPU in the original's state (`Snapshot::resume`): registers,
segment and control registers, the `xsave` area, XCR0, and the syscall
MSRs. They are read after one more `KVM_RUN` with
`immediate_exit`, which completes the read's MMIO write first.

What lives outside the VM is the copy's to sort out. Host sockets stay
the original's, since a connection can't be in two places: the copy's
`Net` answers `ECONNRESET` for them, and a wait finds them ready at once.
This is decided (2026-10-20), and it is what every
other branching or snapshot system does (Firecracker, E2B, and Modal drop
connections; DMTCP checkpoints both ends; related work): a program
that wants the network again reconnects, so a branch point should sit
between commands, not inside a download.
The journal (with `--record`) is copied as it stands to `<file>.<id>`,
which the copy goes on writing (and a branch of the copy copies that), so
each branch's journal replays it from the start; a journal is written a
record at a time, so the copy has all of it.

Costs (the benchmarks):
the original's `fork` takes 0.3 ms, to 0.7 ms with 256 MB of guest memory
in use (the host copies page tables; guest RAM is in 2 MiB pages, so
they are few), and the copy is ready 0.8 ms after (a new KVM VM and
vCPU). The price comes after: the first write to a shared page copies it,
4 KiB at a time, about 6.5 µs each with the exits, in the original as in
the copy. Writing 16 MB takes 9 ms before a branch and 63 ms after, and
leaves each side with about 33 MB of its own; reading costs nothing
extra. So a copy costs what it writes, and an original that only serves
as a template, never run again, costs nothing.

## Snapshot and restore (`Env::snapshot`, `Env::restore`)

`snapshot` keeps an environment's state, between commands, to come back
to: the undo RL and tree search want. The environment pauses as for a
branch, `Vm::save` reads its vCPU there, and `serve` forks the process; the
child, the snapshot, instead of resuming, keeps guest RAM and the disk (shared copy-on-write
with the environment, which goes on) and the vCPU's state, and lets the
KVM VM go (`Vm::snapshot`), so it holds no VM and runs nothing. It
serves `<id>.snap` beside the environment's socket (`keep`), not a
`.sock`, so `nook exec` doesn't find it, and answers three requests, each
but the last in a child it forks, so the snapshot stays for the next:

- **branch** (`Snapshot::branch`, `nook branch <snapshot>`): a new environment in
  its state, as `nook branch` of the environment would have made then.
- **restore** (`Env::restore`, `nook restore <id> <snapshot>`, the
  request naming the environment's id): the snapshot copies the journal
  (below) and forks; the child binds a socket beside the environment's, renames it over the
  old one, and kills the environment's process (by its pidfd, as `stop`
  does), busy or not, without waiting for it to exit (20 ms,
  for its 2 GiB of mappings) (`take_over`); so the environment is back
  in the snapshot's state in place, the same id and socket, and a
  command that never ends is ended. A restore that fails before the
  rename leaves the environment as it was. A client shouldn't stop or
  restore an environment while it is restored: a stop the old process
  took before the kill ends it, and its exit removes the socket path,
  by then the restored one's; a stop that timed out removes it too; and
  two restores that both connected before either renamed each rename
  their socket over the path, so the first's copy runs on with no socket
  (its memory held until it is killed by hand). Restoring twice, or another environment,
  from one snapshot works the same.
- **stop** (`Snapshot::stop`, `nook stop <snapshot>`): it ends, its memory
  freed and its journal (below) removed: the environment's up to the
  snapshot, kept only for copies to start from (undo's snapshots, one
  a command, would leave one each).

A copy made from a snapshot is the environment of a branch in all else:
host connections reset (`ECONNRESET`), and a journal of its own (with
`--record`): the snapshot's (`<file>.<snapshot>`, the environment's up to
the snapshot) copied (`new_journal`, by the process forking, before it
journals more) to `<file>.<snapshot>.<id>`, whether `<id>` is a
new environment's or the restored one's (an undo's, below, to the
environment's own name instead); so a restored environment's
journal replays the branch kept, from the start, and the restored one's
journal before it stays where it was (a second restore from the same
snapshot replaces the first's). The processes that serve environments
and snapshots ignore `SIGCHLD`, so the copies they fork, ended, leave
nothing behind. Each forked child first lets go of its parent's socket
path (`disown`), so that if it fails before it has its own, it doesn't
remove the parent's on its way out. With `--log`, each copy (of an
environment or a snapshot) writes its kernel's log to its own
`run/<id>.log` (a restored environment appends to its id's); a snapshot
runs nothing, so it logs nothing.

Costs (`python/kernook.py`, a `python:3-slim` environment after a
Python step, unpinned; medians of 50, over runs): a snapshot takes
0.7-0.9 ms, a restore 1.4-1.5 ms (a new KVM VM and vCPU, as a branch's
copy; the old process's exit isn't waited for), and a branch of a snapshot
1.1-1.3 ms. An idle snapshot holds 0.23 MB of its own
(anonymous and kernel memory, in a cgroup: page tables), an idle branch of
the same environment 0.63 MB (its KVM VM too).

## Undo (`Env::undo`, `nook undo`)

An assistant takes back a step as a user would: `nook undo <id> [k]` puts
the environment back as it was before its k-th last command (1 if not
given), processes included. Each command (`x`) first snapshots the
environment (`Server::read` pauses as for `k`, and the snapshot answers
the server, on a socket pair, once it serves: `Server::keep_step`), and
the server keeps the last `--undo` of them (`nook run -d --undo <n>`, 10
if not given; 0 takes none), their ids, oldest first, in `run/<id>.undo`
beside the socket; one past that is stopped, not waited for. Ten because
an assistant takes back the last step or a few, and each snapshot kept
holds the pages the environment has written since (below). The undo is
the client's: it reads the file, restores the environment to the k-th
last snapshot (as `Env::restore` does, so a command that never ends is
ended and the server need not answer, but with request `u`, whose
journal replaces the environment's own, `<file>.<snapshot>` without its
suffix: a name that grew by a snapshot's and the environment's ids with
each undo would pass NAME_MAX after nine), writes the file without the
k, and stops them; what was taken back has no redo. As with restore, a
client shouldn't undo while another sends commands: the file has two
writers, the server and the undo, and a snapshot one wrote and the
other overwrote would run on unstopped. The restored server came
from the snapshot, whose copy of the command that followed (it was
taken while the command waited to run) `disown` drops, so it isn't run
again. More than are kept is an error that says how many are (`can't
undo 3: 2 kept`). A request that changes nothing (`p`: `get`'s cat) takes no snapshot,
and `put` is one step however large.
Stopping the environment stops its snapshots (`Server`'s drop, or `stop`
when it kills a busy one; not waited for, as ten could hold up a stop
past its one second), and a snapshot stopped removes its own
journal (with `--record`, each snapshot copies the journal so far, as
any does), so a long session doesn't leave one per command. A branch of
an environment starts with none kept: its id, and file, are new; a
restore (`Env::restore`) stops those kept, the steps of the branch it
leaves.

Costs (the benchmarks with and without, python:3-slim, load
~10; the benchmarks' environments take `--undo 0`, as harnesses and trainers
take no step back): a step costs the snapshot (0.7 ms) and, after it,
a copy of each page it writes (a branch's, above): `true` over the socket
0.5 to 2.1 ms, `python3 -c 'print(1)'` 15.4 to 25.2 ms, writing a 16 MB
file 5-6 to 37 ms. With ten kept after twelve Python steps, an
environment and its snapshots hold 54 MB (Pss), not 16; after twelve
that each write 1 MB, 33 MB, not 17.

## Files in and out (`Env::put`, `Env::get`, `nook put`, `nook get`)

An assistant's uploads and results go over the command channel, with no
host mount: `nook put <id> <path>` writes its stdin to the file, and `nook
get <id> <path>` prints the file, any bytes. A put is a command of its
own kind: the path, `<` and the byte count as the argument-count line,
then the bytes, which the server copies to the file with `head -c` (read
in large pieces: an argument goes through the shell's `read`, a byte at
a time, 17 us a byte, so 300 KB as `printf` arguments took 19 s, and
takes 12 ms this way), into a reader that drains the rest if the write
fails, so the next command is read where it starts (an image with a
shell but no `head`, which we haven't met, would lose that). A get is `cat`
(request `p`). Either fails with the shell's message (a missing path:
`No such file or directory`; a put into a missing directory, `can't
create`).
