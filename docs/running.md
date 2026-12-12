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
(with `--log`, the kernel's log goes to `run/<id>.log` beside it; with
`--log=trace`, a line per syscall too: `kernel.md`).

The kernel knows nothing of this: the VM's program is a small POSIX `sh`
script, the command server, which starts the environment's own command
in the background (its output dropped, as `docker run -d` keeps it out of
`exec`'s) and then reads commands on its stdin and runs each in a
subshell, its output and errors apart, as `docker exec` keeps them (a
harness that wants them merged merges them: mini-swe-agent on its side,
our SWE-bench runner in the command, as SWE-bench's evaluator needs). A
command comes as lines (the directory, the argument count, the
arguments, with `\` and newline escaped, which the script undoes only in
those that have a `\`: undoing takes a command substitution, a fork, and
it was a third of a step, and its stdin's byte count), then those bytes,
which the script gives the command with `head -c` (none: stdin empty,
and no `head` run); after its output
the script prints a random per-environment nonce and the exit code,
which the host strips. The client side is `host::env::Env` (`open`,
`exec`, `branch`, `snapshot`, `checkpoint`, `restore`, `stop`: a request
on its socket each, `<id>.sock`, or a snapshot's, `<id>.snap`, below,
which takes all but `exec` and `snapshot`): `nook exec`, `nook branch`,
and the others are they, from the command line. `exec` sends a command and its stdin and gets
its output and errors in chunks, each tagged with its stream, in the
order the command wrote them (deterministic, as all the guest does: so
a client merging the two gets their true interleaving), then its exit
code (`nook exec`'s own); `nook exec -i` sends its own stdin, all of it
before the command runs, and `nook exec -e` runs the command under
`env`. Over the socket a step costs 0.5 ms (`true`;
the benchmarks, warm, load ~20) where a `nook exec` process costs 1.5. So a command is the VM's stdin
and its output the VM's output: `--record` journals an environment like
any run, and `nook replay` replays it with no server at all.

The environment lives until `nook stop`, whatever its own command does, as
E2B's and Modal's sandboxes do: under docker a container ends with its
main process, so harnesses give it one that waits (`sleep 2h`, `tail -f
/dev/null`). We accept that and run it, but need none: `nook run -d
python:3-slim` is enough, the image's `python3` exiting at once.

Commands run one at a time, in arrival order. While the server waits for
the next one, the whole VM waits (a read of stdin is a RECV of it,
which the host answers when input comes), so nothing in the background runs between commands and the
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
`immediate_exit`, which completes the paused RECV's `out` first.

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
record at a time, so the copy has all of it. A recorded environment can also be branched
after it is gone, from its journal at any step (`nook branch <journal>
--at <k>`, `journals.md`).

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
Those are the old 6.8 host's; on this 7.0 host (2026-11-09, loaded) the
fork takes 0.7 to 2.7 ms with 256 MB in use, the copy is ready 2.1 to
4.5 ms after the pause (its memory slot alone 1.0-1.4 ms), and a first
write about 10 us a page (the measurements, A start, a step, and a
branch on Linux 7.0).

## Snapshot and restore (`Env::snapshot`, `Env::restore`)

`snapshot` keeps an environment's state, between commands, to come back
to: what assistants (taking back a step), RL, and tree search want. The environment pauses as for a
branch, `Vm::save` reads its vCPU there, and `serve` forks the process; the
child, the snapshot, instead of resuming, keeps guest RAM and the disk (shared copy-on-write
with the environment, which goes on) and the vCPU's state, and lets the
KVM VM go (`Vm::snapshot`), so it holds no VM and runs nothing. It
serves `<id>.snap` beside the environment's socket (`keep`), not a
`.sock`. Clients open either as an `Env` (`Env::open` takes whichever
exists), but `exec` on a snapshot fails at once (it runs nothing), and
so does a restore from an environment. It answers four requests, each
but the last in a child it forks, so the snapshot stays for the next:

- **branch** (`Env::branch`, `nook branch <snapshot>`): a new environment in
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
- **checkpoint** (`Env::checkpoint`, `nook checkpoint <snapshot> <file>`):
  it writes itself to the client as a checkpoint (Checkpoint, below).
- **stop** (`Env::stop`, `nook stop <snapshot>`; never busy, so never
  killed): it ends, its memory
  freed and its journal (below) removed: the environment's up to the
  snapshot, kept only for copies to start from.

A copy made from a snapshot is the environment of a branch in all else:
host connections reset (`ECONNRESET`), and a journal of its own (with
`--record`): the snapshot's (`<file>.<snapshot>`, the environment's up to
the snapshot) copied (`new_journal`, by the process forking, before it
journals more) to `<file>.<snapshot>.<id>`, whether `<id>` is a
new environment's or the restored one's; so a restored environment's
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

Costs (a `python:3-slim` environment after a Python step, unpinned;
medians of 50, over runs; an earlier host's, to measure again here with
a branch command): a snapshot takes
0.7-0.9 ms, a restore 1.4-1.5 ms (a new KVM VM and vCPU, as a branch's
copy; the old process's exit isn't waited for), and a branch of a snapshot
1.1-1.3 ms. An idle snapshot holds 0.23 MB of its own
(anonymous and kernel memory, in a cgroup: page tables), an idle branch of
the same environment 0.63 MB (its KVM VM too).

## Checkpoint (`Env::checkpoint`, `nook checkpoint`, `nook restore`)

A checkpoint is a snapshot as a byte stream, to move an environment to
another machine or keep it past the host's life:
2026-11-09): `nook checkpoint <id> <file|->` writes an environment's or
a snapshot's to a file or stdout, and `nook restore [--record <journal>]
<file|->` starts a new environment from one and prints its id, as `nook
run -d` does. Only these explicit commands make one. A stream, written
in one pass and read in one, so anything that holds a stream holds it (a
file, a pipe, `aws s3 cp - s3://...` in theory). The format is
`checkpoint.rs`'s module comment: the run's journal header (`Header`:
the image's digest, the command, and the rest), RAM's size as the VMM
rounded it, the vCPU's state (`kernook_vmm::State`, KVM's structs as they
are), the RECV the VM is paused at, then extents of guest memory
(address, page count, bytes). The image isn't in it: the target maps its
own copy by digest, which must be in its store (`nook pull
<name>@sha256:<digest>`: the checkpoint has no repository name to pull
from). Nothing checks it came from the same build of `nook` (the user's
call: no versions between our own components, so one from another build
may misbehave), and nothing calls `fsync`.

Writing: an environment pauses as for a snapshot, and its child writes
the checkpoint to the client and exits (`serve`), so the environment
goes on after the ~1 ms a snapshot takes; a snapshot forks such a child
for each (`keep`). The child finds the pages with `PAGEMAP_SCAN` (Linux
6.7) over its own copy of guest memory, before it writes anything: pages
present or swapped out, not the shared zero page, and not the image
file's own (over the image, none: the guest never writes it, `files.md`'s
I1); of RAM's, those not all zeros (RAM is in 2 MiB host pages,
mostly zeros at first). Restoring reads the stream eagerly into a fresh
VM's memory (`checkpoint::read`; mapping the file instead would split
RAM's 2 MiB pages into 4 KiB ones on the guest's writes), a
`kernook_vmm::Snapshot`, which resumes as a branch's copy does: host
connections reset, the kernel's log as it was (`nook restore` takes no
`--log`: the kernel read its flag at boot). The stream ends in a mark
(`checkpoint::END`), which the client checks: one cut short (the writer
failed, or was killed) fails `nook checkpoint`, which removes the file.
The restored environment has a journal of its own, if `--record` names
one (`journals.md`): it starts afresh, its base the checkpoint's file,
so a checkpoint restored from stdin can't be recorded. The original's
journal stays apart, a file to keep beside the checkpoint for the whole
history.

Costs: the measurements ("Checkpoints").

## Files in and out

An assistant's uploads and results go over the command channel, with no
host mount, as commands: a file in is `cat > path` with the bytes as its
stdin (`nook exec -i`), and out, `cat path`; a directory, `tar -x` and
`tar -c` (Harbor's environment). Stdin is copied with
`head -c` in large pieces (an argument goes through the shell's `read`,
a byte at a time, 17 us a byte, so 300 KB as `printf` arguments took 19
s, and takes 12 ms as stdin; 50 MB, 1 s in and 0.3 s out). The script
drains what a command left of its stdin, so the next command is read
where it starts (an image with a shell but no `head`, which we haven't
met, would lose that). A missing path fails with the shell's message on
stderr. What goes in is input, so the journal keeps it (a large upload,
a large journal); what comes out is output, only hashed.
