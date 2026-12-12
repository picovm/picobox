# Journals: record and replay

A journal holds what a run took in (the calls' answers that come from
outside: stdin, the network, the host's time) and how it exited; since
the guest is deterministic, that is enough to run it again, offline.

## How journals work

A journal is the abi's messages to the guest, in order, and nothing from
it. `nook run --record FILE` writes one (`journal.rs`, whose module
comment has the bytes): a header of what ran (`H`, then the image's
manifest digest, the command and environment as resolved from its
config, the directory, the wall clock at boot, RAM's size, and what the
kernel logged); then each answer from outside, as written into the
hypercall buffer, a length and the bytes (one kind for every call's,
`Host::call`'s, `vmm.md`: stdin's receive's, a connect's, send's,
receive's, wait's, or hangup's result and bytes, and the host's time, 0
where nothing came, `time.md`). Output, frames given back, the calls'
requests, and the exit aren't recorded. It wraps the `Host`, so it sees
exactly what crosses the boundary. Output is not kept: the guest is
deterministic, so the replay makes it again. A run with no input
records only its header, a few hundred bytes however much it prints.
Without `--record`, `nook` records the run to nowhere, so both run the
same code.

`nook replay FILE` boots the same image and command at the same time,
answers each such call from the journal in order, whatever it asks,
dialing and sending nothing (so it runs offline), and checks what the
journal can (`Replay`): that the guest asks for exactly the answers
recorded, then exits by itself:

- a call when the journal has no answer left fails at once, "the
  program asked for input past its end";
- an exit while answers are left fails there, "the program exited
  early";
- an answer longer than the call's buffer fails, "a smaller buffer";
- a journal cut short inside an answer (a run killed as it wrote) fails
  where it ends.

The exit code is the replay's own result (`nook replay` exits with it,
as `nook run` does); nothing in the journal is compared with it. Who
needs the original's outcome compares it outside: the tests' `vm`
compares the replay's output, exit, and log with the run's, and the benchmark harness
replay` the trial's. A journal the harness ended (the run killed) looks
like any other: its replay goes on past its last answer until the guest
asks for one more, or, if it never does, until the benchmark harness's replay bound.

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

A journal starts at boot. An environment branched from a checkpoint
(`running.md`) isn't recorded (2026-11-12): its journal would
start at the checkpoint, and nothing needed that.

## Positions, and branching a recording

A position in a journal is a count of its answers: a VM stops only
after an answer (`vmm.md`), so a replay can stop after any of them, at
whatever call that was, mid-command too. `nook branch <journal> --at
<n>` (`branch_recording` in `main.rs`) starts a new environment as the
recorded one was after its n-th answer: its VM replays the journal
(`Replay::until`), stops after that answer, and from there serves as any
environment does, journaling to `<journal>.<id>`: the recording up to
there, then its own answers (`Record::continued`), so it replays from
the start and branches in turn. At 0 it boots and replays nothing.
`journal::answers` counts a journal's whole answers, so a harness that
takes it after each command returns has the position after that
command (the benchmark harness, the `cli` test). Replay waits for nothing
recorded (a model's thinking, the network), so reaching a position
costs only the compute before it. Connections the run had open there
are channels the guest numbered, which the VMM never dialed: in the
branch a call on one is `ECONNRESET`, as a branch's copy's are
(`running.md`), and new ones take numbers the guest isn't using. The
replay to the position is checked as any replay is (above): one that
asks past the journal's end fails, and one that exits first is "no
answer n"; one that diverged but asks as often reaches the position in
another state, and the branch starts there unnoticed (a known gap; no
state ids either).

## Design notes

A checkpoint as a point on the journal's line, so a replay or a branch
at a position starts from the last one before it:
an earlier design.
