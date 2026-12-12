# Journals: record and replay

A journal holds what a run took in (the calls' answers that come from
outside: stdin, the network, the host's time) and a hash of what it sent
out; since the guest is deterministic, that is enough to run it again,
offline, and check it.

## How journals work

`nook run --record FILE` writes a journal (`journal.rs`, whose module
comment has the bytes): a header of what ran (the image's manifest digest,
the command and environment as resolved from its config, the directory,
whether it had stdin, the wall clock at boot, RAM's size, what the
kernel logged, and its base, below); then a record per answer from outside (`R`, one kind for every call's,
`Host::call`'s, `vmm.md`: stdin's receive's, a connect's,
send's, receive's, wait's, or hangup's result and bytes, and the host's
time, 0 where nothing came (`time.md`); output, frames given
back, and the exit aren't recorded), and in a recorded
live environment a mark where each wait for a command begins, with the
hash so far (below);
and at the end, a record like the others (`E`) of the exit (the code,
or the abi's `EXIT_PANIC` for a kernel panic) and a hash (FNV-1a) of all
the run sent out:
its output, errors, and the requests of the calls answered from
outside. It wraps the
`Host`, so it sees exactly what crosses the boundary, but for kernel
messages (`LOG`), which it neither keeps nor hashes. Output is not kept:
the guest is deterministic, so the replay makes it again. A run with no
input records only its header and end, a few hundred bytes however much
it prints. Without `--record`, `nook` records the run to nowhere, so both
run the same code.

`nook replay FILE` boots the same image and command at the same time,
answers each such call from the journal in order, dialing and sending
nothing (so it runs offline), and checks the exit and the hash: any
difference (another kernel, a changed image, a bug) fails the replay, at
the end, or at a live environment's next step (below), or at once if the
run asks for more than the journal has (what the guest asks isn't
compared as it goes, only hashed: a difference there fails at the next
check of the hash). A replay on another machine should run
the same: the guest's CPUID is a fixed table, not the host's (`vmm.md`),
so programs pick the same code there (no second kind of CPU has
replayed a journal yet).
The table is fixed per `nook` build, so the journal doesn't name it.

The tests hold every run in the VM to this: each is recorded and
replayed, and the two must match, kernel log and all (`vm` in
`tests/src/lib.rs`). Two live runs needn't: the network brings in the host's
time and which socket is ready first. Headless Chromium's `--dump-dom`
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
record, with the hash of all the run sent out so far, where each wait
for a command begins (the server pauses there, `Server::read`, and
`serve` writes it, `Record::mark`), so the first is the wait for the
first command and the k+1-th the wait after the k-th. A replay checks
each as it passes it (`Replay::call`): both sides take the hash before
the request of stdin's RECV is added to it (the recorded call comes again after
the pause), so a run that sent out otherwise fails at the first step
after, "step k's output differs", k the commands before the mark.
`nook branch <journal> --at <k>` (`branch_recording` in `main.rs`)
starts a new environment as the recorded one was after its k-th
command: its VM replays the journal (`Replay::until`), pauses at the
k+1-th mark, and from there serves as any environment does, journaling
to `<journal>.<id>`: the recording up to the mark, then its own records,
its hash going on from the replay's (`Record::continued`), so it
replays from the start and branches in turn. Replay waits for nothing
recorded (a model's thinking, the network), so reaching step k costs
only the compute of the first k commands. Connections the run made before
the mark are channels the guest numbered, which the VMM never dialed: in
the branch a call on one is `ECONNRESET`, as a branch's
copy's are (`running.md`), and new ones take numbers the guest isn't
using. The replay
is checked to the mark: a branch at k starts only if all the run sent
out through its k-th command hashes as recorded, and a replay that asked
for input past the journal's end fails at once. It is a check of what
went out, not of the state: a change that printed nothing passes until
something it changed is printed (no state ids).

## Design notes (decided, not built)

**A checkpoint marks its point on the journal** (2026-11-12:
the journal is a line, a checkpoint a point on it kept on disk, a
snapshot one kept in memory). Checkpointing a recorded environment
writes one journal record there naming the checkpoint file; replay and
`nook branch <journal> --at k` load the last such checkpoint at or
before k and replay only what follows, the step's hash checking the
result. A journal's base becomes that record at position 0, so there is
one mechanism. When to take one (by policy) waits for a workload that
reaches a step many times, as a search does: the longest prefix so far,
build-cython-ext to step 14, replays in 79 s against a 31 ms restore
(the measurements).
