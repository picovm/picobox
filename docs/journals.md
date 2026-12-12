# Journals: record and replay

A journal holds what a run took in (the calls' answers that come from
outside: stdin, the network, the host's time) and how it exited; since
the guest is deterministic, that is enough to run it again, offline.

## How journals work

`nook run --record FILE` writes a journal (`journal.rs`, whose module
comment has the bytes): a header of what ran (the image's manifest digest,
the command and environment as resolved from its config, the directory,
the wall clock at boot, RAM's size, what the kernel logged, and its
base, below); then a record per answer from outside (`R`, one kind for every call's,
`Host::call`'s, `vmm.md`: stdin's receive's, a connect's,
send's, receive's, wait's, or hangup's result and bytes, and the host's
time, 0 where nothing came (`time.md`); output, frames given
back, and the calls' requests aren't recorded), and in a recorded
live environment a mark (`C`, with no fields) where each wait for a
command begins (below); and at the end, a record like the others (`E`)
of the exit (the code, or the abi's `EXIT_PANIC` for a kernel panic). It
wraps the `Host`, so it sees exactly what crosses the boundary. Output
is not kept: the guest is deterministic, so the replay makes it again.
A run with no input records only its header and end, a few hundred
bytes however much it prints. Without `--record`, `nook` records the run to nowhere, so both
run the same code.

`nook replay FILE` boots the same image and command at the same time,
answers each such call from the journal in order, whatever it asks,
dialing and sending nothing (so it runs offline), and checks what the
journal can (`Replay`):

- a call when the journal has no answer left (its next record is the
  end) fails at once, "the program asked for input past its end";
- an exit while answers are left fails there, "the program exited
  early";
- an answer longer than the call's buffer fails, "a smaller buffer";
- the exit must be the recorded one (a kernel panic as one), "another
  exit code";
- a journal cut short (a run killed as it wrote) fails where it ends.

Nothing else is compared. An answer goes to whichever call comes next,
whatever its kind or request (an `R` holds the answer alone), and
output is not compared, so a replay that diverged (another kernel, a
changed image, a bug) but asks as often and exits as the run did passes,
and one that fails says when it ran out, not where it went wrong
(a known gap; an earlier change removed the hashes that
compared it).

A replay on another machine should run the same: the guest's CPUID is a fixed table, not the host's (`vmm.md`),
so programs pick the same code there (no second kind of CPU has
replayed a journal yet).
The table is fixed per `nook` build, so the journal doesn't name it.

The tests hold every run in the VM to more: each is recorded and
replayed, and the two must match, output, exit, and kernel log (`vm` in
`tests/src/lib.rs`, which keeps both outputs to compare). Two live runs
needn't: the network brings in the host's time and which socket is
ready first. Headless Chromium's `--dump-dom`
asks Google's servers for updates on its own, and when its DNS answers
came in another order, its threads read /proc in another.

A replay's kernel logs as the run's did, or as `--log` asks if that is
more (`host::start`), and shows the log only if asked: the kernel's log
takes its heap (each missing path kept, to log it once), so a run that
ran out of memory, replayed with less logging, ran out elsewhere and
diverged (filter-js-from-html's journal, recorded with `--log` as
Harbor's runs are, replayed without it). A replay asking more than the
run logged (`--log=trace` of an unlogged run) can still diverge so where
the run ran out of memory.

A journal starts where its run starts: at boot, or, for an environment
branched from a checkpoint (`running.md`), at that checkpoint, which its
header names by its file's path (`Header::base`; empty for a boot). Its
replay loads the checkpoint (`host::start`) and goes on from there, so
it replays the commands since the checkpoint, not those before (the
original's journal, if kept, has those), and `nook branch <journal> --at
<k>` branches it the same way. The kernel logs as it did when the
checkpoint was taken: `--log` doesn't change it, as the kernel read its
log flag at boot. A checkpoint is not checked
against the journal (no digest, as no versions:
2026-11-09): another file at that path replays to a divergence.

## Steps, and branching a recording

A recorded live environment marks each step in its journal: a `C`
record where each wait for a command begins: `Record::call` writes it
at a RECV of stdin the host says waits for one (`Host::waits`), before
answering it, and once though the RECV comes again after a pause there.
So the first is the wait for the first command and the k+1-th the wait
after the k-th. A replay counts them as it passes them (`Replay::call`).
`nook branch <journal> --at <k>` (`branch_recording` in `main.rs`)
starts a new environment as the recorded one was after its k-th
command: its VM replays the journal (`Replay::until`), pauses at the
k+1-th mark, and from there serves as any environment does, journaling
to `<journal>.<id>`: the recording up to the mark, then its own records
(`Record::continued`), so it replays from the start and branches in
turn. Replay waits for nothing
recorded (a model's thinking, the network), so reaching step k costs
only the compute of the first k commands. Connections the run made before
the mark are channels the guest numbered, which the VMM never dialed: in
the branch a call on one is `ECONNRESET`, as a branch's
copy's are (`running.md`), and new ones take numbers the guest isn't
using. The replay
to the mark is checked as any replay is (above): one that asks past the
journal's end fails, and one that ends first is "no step k"; one that
reaches the mark at a call other than a RECV of stdin fails there
("another call at a step"), not pauses at it; one that
diverged but asks as often reaches the mark in another state, and the
branch starts there unnoticed (a known gap; no state ids either: the
user, 2026-11-11).

## Design notes

A checkpoint as a point on the journal's line, so a replay or a branch
at step k starts from the last one before it:
an earlier design.
