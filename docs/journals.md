# Journals: record and replay

A journal holds what a run took in (RECV's answers: stdin, the network,
the host's time) and a hash of what it sent out; since the guest is deterministic, that is enough to
run it again, offline, and check it.

## How journals work

`nook run --record FILE` writes a journal (`journal.rs`, whose module
comment has the bytes): a header of what ran (the image's manifest digest,
the command and environment as resolved from its config, the directory,
whether it had stdin, the wall clock at boot, and RAM's size); then a
record per RECV the host answers (`R`: everything that comes in, by the
one call that brings anything, `vmm.md`: stdin's bytes, the network's
bytes and events, how long the host waited, and its time; a RECV listing
no channel only gives frames back, and isn't recorded), and in a recorded
live environment a mark where each wait for a command begins (below);
and at the end, the exit and a hash (FNV-1a) of all the run sent out:
its output, errors, and network calls (DIAL, SEND, HANGUP). It wraps the
`Host`, so it sees exactly what crosses the boundary, but for kernel
messages (`LOG`), which it neither keeps nor hashes. Output is not kept:
the guest is deterministic, so the replay makes it again. A run with no
input records only its header and end, a few hundred bytes however much
it prints. Without `--record`, `nook` records the run to nowhere, so both
run the same code.

`nook replay FILE` boots the same image and command at the same time,
answers each RECV from the journal in order, dialing and sending
nothing (so it runs offline), and checks the exit and the hash: any
difference (another kernel, a changed image, a bug) fails the replay, at
the end, or at once if the run asks for more than the journal has (what
the guest asks of RECV, its timeout and channels, isn't checked: a
difference there shows in what it sends after). A replay on another machine should run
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

## Steps, and branching a recording

A recorded live environment marks each step in its journal: a `C`
record, with no fields, where each wait for a command begins (the
server pauses there, `Server::read`, and `serve` writes it,
`Record::mark`), so the first is the wait for the first command and
the k+1-th the wait after the k-th. A replay passes them by.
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
the branch RECV says they are `RESET` (`ECONNRESET`), as a branch's
copy's are (`running.md`), and new ones take numbers the guest isn't
using. Nothing
checks the replay against the recording before the mark: the hash is
checked only at a journal's end, which a branch never reaches; a replay
that asked for input past the journal's end fails at once.

## Reading one (`trace.rs`)

A journal is inputs and a hash, not readable on its own; `nook replay
--trace FILE` replays it and prints, as JSON lines, everything that
crosses the boundary: the header, each write to stdout or stderr, each
network call decoded (DIAL's channel and address, SEND's bytes, cut at
400, HANGUP), each RECV's messages (stdin's bytes, a live environment's
commands; a channel's bytes, connect, refusal, end, reset, and room to
send), and the exit (with `--log`, the kernel's log goes to stderr, as without
`--trace`).
The replay makes all of it again from the inputs, and the hash at the end
proves it is the run that was recorded: a complete, checked account of an
episode, for people or for an agent auditing another's.
