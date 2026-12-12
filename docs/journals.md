# Journals: record and replay

A journal holds what a run took in (the calls' responses that come from
outside: stdin, the network, the host's time), not how it exited; since
the guest is deterministic, that is enough to run it again, offline.

## How journals work

A journal is the abi's messages to the guest, in order, and nothing from
it. `nook run --record FILE` writes one (`journal.rs`, whose module
comment has the bytes): a header of what ran, a length and the bytes:
the image's manifest digest, then the boot block the guest is handed
first, in abi's encoding (`vmm.md`: the command and environment as
resolved from its config, the directory, the wall clock at boot, the
random seed, `time.md`, and RAM's size; the metadata's place and the log
flag, which aren't the run's, as 0), read back by abi's decoder, so the
journal has no encoding of its own (a checkpoint starts with the same
record); then each response from outside, as written into the
hypercall buffer, a length and the bytes (one kind for every call's,
`Host::respond`'s, `vmm.md`: stdin's receive's, a connect's, send's,
receive's, wait's, or hangup's result and bytes, and the host's time, 0
where nothing came, `time.md`). Output, pages given back (RELEASE), the calls'
requests, and the exit aren't recorded; a WAIT the host answered early
for memory back (`memory.md`) is a response as any, so a replay gives
back where the run did. It wraps the `Host`, so it sees
exactly what crosses the boundary. Output is not kept: the guest is
deterministic, so the replay makes it again. A run with no input
records only its header, a few hundred bytes however much it prints.
Without `--record`, `nook` records the run to nowhere, so both run the
same code. Journals (`--record`'s, a branch's, a replay's recording) and
checkpoints are created for their owner alone (0600, whatever the umask:
`env::private_file`), as they hold all that came in.

`nook replay FILE` boots the same image and command at the same time,
responds to each such call from the journal in order, whatever it asks,
dialing and sending nothing (so it runs offline), and checks what the
journal can (`Replay`): that the guest asks for exactly the responses
recorded, then exits by itself:

- a call when the journal has no response left fails at once, "the
  program asked for input past its end";
- a call other than the one the next response names (each response's head
  holds its call's op and channel) fails there, "position 2008: the run
  asked RECV on 5, the recording's response was WAIT on 0";
- an exit while responses are left fails there, "the program exited
  early";
- a response longer than the call's buffer fails, "a smaller buffer";
- a RECV's response with more bytes than the run's RECV asks for fails
  there, "position 9: the run asked for 2 bytes, the recording's response
  has 3" (the kernel would copy them past its buffer);
- a journal cut short inside a response (a run killed as it wrote) fails
  where it ends.

The exit code is the replay's own result (`nook replay` exits with it,
as `nook run` does); nothing in the journal is compared with it. Who
needs the original's outcome compares it outside: the tests' `vm`
compares the replay's output, exit, and log with the run's, and the benchmark harness
replay` the trial's. A journal the harness ended (the run killed) looks
like any other: its replay goes on past its last response until the guest
asks for one more, or, if it never does, until the benchmark harness's replay bound.

Nothing else is compared. A response goes to the next call only if that
call is the one it names (its op and channel), and neither the request's
arguments nor output is compared, so a replay that diverged (another
kernel, a changed image, a bug) but makes the same calls on the same
channels passes, and one that makes another call fails at the first,
not necessarily where it went wrong; but a RECV on a channel the run
listens on must find an accept's response there (the channel asked
for, and an IPv4 peer), or the replay fails at it, where a stream's
bytes recorded on that channel number would have reached the kernel as
a peer's address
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

A replay's kernel logs as `--log` asks, whatever the run's did: the log
takes no heap (`kernel.md`), so a run is the same at any level, and the
header doesn't record it. A journal recorded without the log replays
exactly with `--log` (`the_log_is_no_part_of_a_run`) and `--trace`
(`a_trace_changes_nothing`: the VMM's probes add no guest instruction).

A journal starts at boot. A checkpoint of a recorded environment
(`running.md`) carries its journal so far, streamed from the journal's
file, never read whole, so an environment branched
from it records on from there in `<checkpoint>.<id>`; one of an
environment that wasn't recorded, or read from stdin, isn't recorded.

## Positions, and branching a recording

A position in a journal is a count of its responses: a VM stops only
after a response (`vmm.md`), so a replay can stop after any of them, at
whatever call that was, mid-command too. `nook branch <journal> --at
<n>` (`branch_recording` in `main.rs`) starts a new environment as the
recorded one was after its n-th response: its VM starts from the nearest
checkpoint at or before there (a file beside the journal named
`<journal>.<anything>.checkpoint` whose journal is the start of this
one, compared a chunk at a time as it streams in, not read whole:
`checkpoint::journal_is`), or boots, replays the journal on
(`Replay::from`, `Replay::until`),
stops after that response, and from there serves as any environment
does, journaling to `<journal>.<id>`: the recording up to there, then its
own responses (`Replay::record`, which writes the journal as far as the
VM was given it: a recording can't go on from responses its VM wasn't
given), so it replays from the start and branches in turn. At 0 it boots
and replays nothing.
`journal::responses` counts a journal's whole responses, so a harness that
takes it after each command returns has the position after that
command (the benchmark harness, the `cli` test). Replay waits for nothing
recorded (a model's thinking, the network), so reaching a position
costs only the compute before it. Connections the run had open there
are channels the guest numbered, which the VMM never dialed: in the
branch a call on one is `ECONNRESET`, as a branch's copy's are
(`running.md`), and new ones take numbers the guest isn't using. The
replay to the position is checked as any replay is (above): one that
asks past the journal's end fails, and one that exits first is "no
response n" (either fails the branch, its `<journal>.<id>` removed); one
that diverged but asks as often reaches the position in
another state, and the branch starts there unnoticed (a known gap; no
state ids either).

## Reading a journal

`nook journal FILE` (`journal::show`) reads a journal without a VM: a
line per thing a person recognizes, each at its position (the
responses before it, what `--at` takes, so `nook branch FILE --at` that
number starts just before it): stdin's inputs with their text (a live
environment's commands), a stdin with none yet (where a stop or a wait
came), stdin's end ("stdin closed"), a DIAL's result, and each run of
reads on one dialed channel as one line (count, bytes, time). WAITs and
other empty responses are left out. The bytes are the responses' data as
the guest got it: a peek (`MSG_PEEK`) and the read after it both count,
and a datagram's 28-byte sender before its bytes does too. `-v` shows
them apart: every response on its own line (a peek is one, the read after
it another), with its position, seconds since the first host time (`-`
for none), its call, its result (a datagram's bytes alone) and its
length (with the sender), and its first 32 bytes escaped.
