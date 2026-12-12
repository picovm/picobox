# Journals: record and replay

A journal records what an environment took in from outside: stdin, the
network, and the host's time. Each input is an **event**, the response
to one of the guest's calls, and has its own **index** in the journal.
The journal holds no output, and not how the run exited. Since the
guest is deterministic, its inputs are enough to run it again, offline.

## How journals work

A journal is the abi's messages to the guest, in order, and nothing from
it. `pbox run --journal FILE` writes one (`record.rs`; replay is
`replay.rs`, and the format `journal.rs`, whose module comment has the
bytes): a header of where it starts, a length and the bytes, one of
two kinds (`Origin`), a tag byte first. A run's from boot holds what
ran: the image's manifest digest, then the boot block the guest is
handed first, in abi's encoding ([vmm.md](vmm.md): the command and environment
as resolved from its config, the directory, the wall clock at boot, and
RAM's size; the program's path and the console flag, which aren't the run's, as
empty or 0: a replay finds the path in the image again), read back by
abi's decoder, so the journal has no encoding of its own (a checkpoint
holds the same record, after a branch's header pointing at its journal). A branch's holds only its parent (below):
its image and run are its chain's first journal's, so a branch can't
name others;
then the events: each response from outside, as written into the
hypercall buffer, a length and the bytes (one kind for every call's,
`Responder::respond`'s, [vmm.md](vmm.md): a RECV's (on CONTROL or a dialed channel), a
DIAL's, LISTEN's, ACCEPT's, SEND's, POLL's, or HANGUP's result and bytes, and the host's time, 0
where nothing came, [time.md](time.md)). A POLL's own timeout (it waited out
its timeout, or a zero one looked, and nothing was ready) brings nothing
from outside: the guest could predict it, so its response carries no
host time and its event holds only the count of channels it awaited,
a u32, shorter than any response's head (`live::is_timed_out`,
`journal::timeout_channels`); a replay, at a POLL, makes that
response again (the timeout passed, nothing ready on that many
channels), and a POLL awaiting another count fails there as a response
that doesn't fit its call (below). It keeps its event, so indexes count
it as before: 8 bytes with its length, not 28 and a word a channel, so
a desktop's journal is about a quarter smaller.
An input not there yet when the guest reads it is recorded as such
(-EAGAIN, then the POLL that waited for it), so a journal's events
depend on when its input came, as for any channel's, and its replay is
exact either way.
Output, the calls' requests, and the exit aren't recorded, nor the
host's give-backs, which the guest never sees ([memory.md](memory.md)). A journal
replays under the build that recorded it: nothing marks a journal's
build, and none is kept working across a change to the calls. It wraps the `Responder`, so it sees
exactly what crosses the boundary. Each response is one writev (its
length, head, and data, the data not copied; a timeout's, its
length and channel count), made before the guest is
handed it; nothing buffers or fsyncs a journal, so a VMM that dies loses
no response its guest had (at most the one it was writing, cut short),
and a host that crashes loses what writeback hadn't reached the disk. Output is not kept: the guest is
deterministic, so the replay makes it again. A run with no input
records only its header, a few hundred bytes however much it prints.
Without `--journal`, `pbox` records the run to nowhere, so both run the
same code. Journals (`--journal`'s, a branch's, a replay's recording) and
checkpoints are created for their owner alone (0600, whatever the umask:
env/mod.rs's `private_file`), as they hold all that came in.

`pbox replay FILE` boots the same image and command at the same time,
responds to each such call from the journal in order, whatever it asks,
dialing and sending nothing (so it runs offline), and checks what the
journal can (`Replay`): that the guest asks for exactly the responses
recorded, then exits by itself:

- a call when the journal has no response left fails at once, "the
  program asked for input past its end";
- a call other than the one the next response names (each response's head
  holds its call's op and channel) fails there, "event 2008: the run
  asked RECV on 5, the recording's response was POLL on 0" (an empty
  event names a POLL on 0);
- an exit while responses are left fails there, "the program exited
  early";
- a response longer than the call's buffer fails, "a smaller buffer";
- a response that doesn't fit its call (replay's `fits`: a RECV's count
  past what it asked, which the kernel would copy past its buffer, an
  accept onto another channel than it named, a POLL's words not one a
  pair, the host's time on a call that brings no input) fails there,
  "event 9: a response to Recv { channel: Channel(0), most: 2, peek:
  false } the guest can't be handed: ..." (a diverged run's, or a corrupted journal's);
- a recording whose live response didn't fit its call (the host's bug,
  which the VMM, trusting the host, writes as it comes) fails at that
  response with the same error: `record.rs` writes each response as it is
  given, so the replay fails there, not past its end;
- a journal cut short inside a response (a run killed as it wrote) fails
  where it ends.

The exit code is the replay's own result (`pbox replay` exits with it,
as `pbox run` does); nothing in the journal is compared with it. Who
needs the original's outcome compares it outside: the tests' `vm`
compares the replay's output, exit, and console with the run's. A journal the harness ended (the run killed) looks
like any other: its replay goes on past its last response until the guest
asks for one more, or, if it never does, until the harness's bound.

Nothing else is compared. A response goes to the next call only if that
call is the one it names (its op and channel), and neither the request's
arguments nor output is compared, so a replay that diverged (another
kernel, a changed image, a bug) but makes the same calls on the same
channels passes, and one that makes another call fails at the first,
not necessarily where it went wrong; but a response must fit its call
(replay's `fits`, above: an ACCEPT's the channel it named), or the
replay fails at it (the journal holds no hash of the output to compare).

A replay on another machine should run the same: the guest's CPUID is a fixed table, not the host's ([vmm.md](vmm.md)),
so programs pick the same code there (untested on a second kind of
CPU).
The table is fixed per `pbox` build, so the journal doesn't name it.

The tests hold every run in the VM to more: each is recorded and
replayed, and the two must match, output, exit, and kernel console (`vm` in
`tests/src/lib.rs`, which keeps both outputs to compare). Two live runs
needn't: the network brings in the host's time and which socket is
ready first. Headless Chromium's `--dump-dom`
asks Google's servers for updates on its own, and when its DNS answers
came in another order, its threads read /proc in another.

A replay's kernel logs as `--console` asks, whatever the run's did: the console
takes no heap ([kernel.md](kernel.md)), so a run is the same at any level, and the
header doesn't record it. A journal recorded without the console replays
exactly with `--console` (`the_console_is_no_part_of_a_run`) and `--trace`
(`a_trace_changes_nothing`: the VMM's probes add no guest instruction).

A journal starts at boot. A checkpoint of a recorded environment
([environments.md](environments.md)) points at its journal so far and holds its index there,
so an environment branched
from it records on from there, a branch of that journal; an
environment that wasn't recorded has no checkpoint.

## A branch's journal points at its parent's

Nothing is copied. A branch's journal (a live branch's, a snapshot's copy's, `--at`'s,
a restored environment's) is the file `<parent>.<name>` beside its parent's
journal, its header naming the parent (by its file name, so a directory
moved whole still reads) and the parent's end: the byte offset in the
parent's journal, read whole, where the branch's starts, and nothing
of the run; then only its own responses. A checkpoint starts with the
same header, pointing at its journal by its file name, then the run's: a
checkpoint is the file
`<journal>.<name>.checkpoint` beside it. The parent
may go on growing (a live environment appends after a branch), and the
prefix up to the end never changes, since a journal only appends. A
branch's journal doesn't store the response count: it is the reading's
(`journal::events`); a checkpoint does, its index.

One reader, `journal::read`, gives a journal's bytes as one file
holding it all would: the parent's, read so in turn (a branch of a
branch, and so on), up to its end, then the file's own responses; and
`Replay` replays those, so a chain replays exactly the bytes a copy
would have held (`a_branch_reads_as_its_copy`,
`branches_point_at_their_parents`), starting with its chain's boot
header, so what needs a branch's image or run reads it so
(`a_branch_holds_its_parent_alone`). `pbox replay`, `--at`, and `pbox
journal` read through it (a restore reads no journal, nor `--at` a
checkpoint's own index: the checkpoint holds its index and the
journal's end there). A branch moves with its parents: their directory
moves whole. A parent missing fails at the read, naming its path;
nothing compares the files (no validation between files pbox itself
wrote), so a parent found shorter than the end is "cut short".

A journal is never written over: `pbox run --journal FILE` refuses a
FILE that exists ("exists: a journal is recorded to a new name",
`picobox_host::env::plan`; a FIFO can be recorded to, as it holds nothing to point
at, but a journal recorded to one can't be branched), and a branch's journal takes a new name. So what points at a
journal, a branch or a checkpoint beside it, finds its prefix
as it was for as long as the journal is there
(`a_journal_is_never_recorded_over`). Removed, its branches and
checkpoints no longer read, so whoever removes a journal removes its
branches (`<journal>.*`, beside it) with it; pbox removes no journal but a branch's own whose start failed.
A live environment's journal is named in full (from `pbox run -d
--journal`'s and `--at`'s paths), as a checkpoint names it.

## Indexes, and replaying to one

An index in a journal is a count of its events: a VM stops only
after a response ([vmm.md](vmm.md)), so a replay can stop after any of them, at
whatever call that was, mid-command too. `pbox replay <journal> --at
<index>` (`picobox_host::env::replay`) makes a snapshot of the recorded
environment as it was after that many events: its VM starts from the nearest
checkpoint at or before there (by the index each holds; a file beside the journal named
`<journal>.<anything>.checkpoint` pointing at this journal: one of
another, a branch's named so, is passed over), or boots, replays the
journal on (`Replay::starting_at`, `Replay::until`),
stops after that event, and is kept there; each branch of it journals to
`<journal>.<name>`: a branch of the recording there, then its own events
(as far as the VM was given it, `Replay::end`, or a checkpoint's at its own index: a
recording can't go on from events its VM wasn't given), so it replays
from the start and can be replayed `--at` in turn. At 0 it boots and
replays nothing.
`pbox exec --index <file>` reports the index after its command
(the events the VM had been given when the kernel sent the command's
exit code on CONTROL: [environments.md](environments.md)),
which a harness keeps for `--at` (the `cli` test does); a
journal read after the command may hold more (the idle guest's waits),
and a checkpoint or branch taken after it is always past it (the stop is
a response), so `--at` that index starts from an earlier checkpoint. Replay waits for nothing
recorded (a model's thinking, the network), so reaching an index
costs only the compute before it. Connections the run had open there
are channels the guest numbered, which the VMM never dialed: in the
new environment a call on one is `ECONNRESET`, as a branch's copy's are
([environments.md](environments.md)), and new ones take numbers the guest isn't using. The
replay to the index is checked as any replay is (above): one that
asks past the journal's end fails, and one that exits first is "no
event n" (either fails the start, its `<journal>.<name>` removed); one
that diverged but asks as often reaches the index in
another state, and the new environment starts there unnoticed (not fixed; no
state ids either).

## Reading a journal

`pbox journal FILE` (`journal::show` of `journal::read`) reads a journal without a VM: a
line per thing a person recognizes, each at its index (the
events before it, what `--at` takes, so `pbox replay FILE --at` that
index is just before it): stdin's inputs with their text (a live
environment's commands), a stdin with none yet (where a stop or a wait
came), stdin's end ("stdin closed"), a DIAL's or LISTEN's result, and each run of
reads on one dialed channel as one line (count, bytes, time). POLLs and
other responses with no data are left out. The bytes are the responses' data as
the guest got it: a peek (`MSG_PEEK`) and the read after it both count,
and a datagram's 28-byte sender before its bytes does too. `-v` shows
them apart: every event on its own line (a peek is one, the read after
it another), with its index, seconds since the first host time (`-`
for none), its call (its op and channel: a read of stdin is "RECV on 0"), its result (a datagram's bytes alone) and its
length (with the sender), and its first 32 bytes escaped; a POLL's own
timeout shows "timeout" for its result, and its channels' words for its
length.
`journal::commands` reads a journal's commands alone, for a
timeline of them: each RECV on CONTROL (the kernel's, for
init's read, at most `MAX_RECV` bytes) that begins with an EXEC
message, at its index, with its arguments. The server gives one message
at a time, so a RECV starts at one; an EXEC longer than `MAX_RECV`
spans two, its arguments cut short (not fixed).
