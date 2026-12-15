# Journals: record and replay

A journal records every external input an environment receives: stdin, network
traffic, and host timestamps. Each input is an **event**—the host's response to
one guest hypercall—identified by its sequential **index**.

Journals store neither guest output nor exit codes. Because guest execution is
deterministic, replaying the recorded inputs reproduces the entire run offline.

## How journals work

Recording, replay, and the binary format live in `picobox-runtime/src/record.rs`,
`picobox-runtime/src/replay.rs`, and `picobox-runtime/src/journal.rs`.

### Structure

`pbox run --journal FILE` writes a length-prefixed header followed by a stream
of events:

1. **Origin header (`Origin`):** Tagged with one of two kinds:
   - **Boot header:** The image manifest digest plus the ABI boot block handed
     to the guest ([vmm.md](vmm.md): resolved command, environment, working
     directory, boot wall-clock time, and RAM size). Host-local fields (the
     resolved binary path and console flag) are zeroed and recomputed on
     replay. Checkpoints store this same record after a branch header pointing
     at their journal.
   - **Branch header:** Points only to a parent journal and byte offset (see
     [Branch journals](#branch-journals)). The image and boot parameters come
     from the root journal of the chain.
2. **Events:** Each host response written into the hypercall buffer
   (`Responder::respond`, [vmm.md](vmm.md))—for `RECV`, `DIAL`, `LISTEN`,
   `ACCEPT`, `SEND`, `POLL`, and `HANGUP`—along with the host timestamp (`0`
   when no external input arrived; [time.md](time.md)).

A few special cases keep journals compact and exact:

- **Self-timed `POLL` timeouts:** When a `POLL` times out (or a zero-timeout
  poll finds nothing ready), nothing arrived from outside. The event stores
  only the `u32` channel count (no host time), and replay synthesizes the
  timeout response (`live::is_timed_out`, `journal::timeout_channels`).
- **Non-blocking reads:** When input is not yet available, both the `-EAGAIN`
  response and the subsequent `POLL` are recorded, preserving exact arrival
  timing on replay.
- **Omitted data:** Guest output, hypercall request arguments, exit codes, and
  host memory reclamation ([memory.md](memory.md)) are not recorded. A run with
  no external input writes only its boot header (a few hundred bytes),
  regardless of how much it prints.

### Durability, permissions, and compatibility

The recorder wraps `Responder` so it captures exactly what crosses the VM
boundary. Each event is written in a single `writev` (length, header, and
payload without copying) before returning to the guest. There is no user-space
buffering and no `fsync`: if the VMM dies, at most the in-progress event is
truncated; if the host crashes, unwritten page-cache data may be lost.

Journals and checkpoints are created with mode `0600` (owner-only, ignoring
umask) because they contain all inputs sent to the guest. Runs without
`--journal` execute the same code path targeting a no-op sink.

Journals are tied to the build that recorded them: there are no format versions
or compatibility checks across ABI changes.

### Replay verification

`pbox replay FILE` boots the recorded image and command at the recorded boot
time, feeds each event in order without touching the host network, and checks
(`Replay`) that the guest's calls match the journal:

- **Past end of journal:** A guest call after the last event fails immediately
  (`the program asked for input past its end`).
- **Call mismatch:** A call whose op or channel differs from the next recorded
  response fails at that index (e.g., `event 2008: the run asked RECV on 5, the
  recording's response was POLL on 0`).
- **Early exit:** Exiting with unread events remaining fails (`the program
  exited early`).
- **Buffer too small:** A recorded response larger than the guest's buffer
  fails (`a smaller buffer`).
- **Malformed response:** A response that violates its call's contract—such as
  a `RECV` byte count exceeding what was requested, an `ACCEPT` on the wrong
  channel, a `POLL` with mismatched word count, or a timestamp on a call that
  carries no input—fails at that event.
- **Truncated journal:** A journal cut short mid-event (e.g., from a killed
  run) fails where it ends.

`pbox replay` exits with the replayed guest's exit code. Because journals store
no output hash or request arguments, a diverged run (e.g., from a different
kernel or modified image) is only caught when a call's op, channel, or response
fit disagrees with the recording. Callers that need to verify outputs or exit
codes compare them externally.

A journal from a killed run replays until the guest requests another input
past the end (or hits an external limit). Passing `--console` or `--trace` on
replay does not alter guest instruction flow, so traced or logged replays match
the original run exactly.

## Branch journals

Branching an environment never copies its journal. A branch—whether from a live
environment, a snapshot, `--at`, or a restored checkpoint—writes to
`<parent>.<name>` beside its parent journal.

The branch file starts with a header containing:

- The parent's filename (relative, so moving a directory as a whole keeps the
  chain readable).
- The parent's `end` byte offset where the branch diverged.

Only the branch's own events follow. Because journals are append-only, the
parent can keep growing without affecting any branch's prefix. Branch journals
do not store an event count (it is computed when reading); checkpoints store
both the parent header and the exact event index.

`journal::read` stitches a chain transparently from the root boot header
through every parent prefix up to the branch's own events. `pbox replay`,
`--at`, and `pbox journal` all read through it. If a parent file is missing,
reading fails naming the missing path; if a parent is shorter than the recorded
offset, reading fails as truncated.

### Immutability and cleanup

Journals are never overwritten: `pbox run --journal FILE` refuses an existing
file (streaming to a FIFO is allowed, though a FIFO recording cannot be
branched), and every branch uses a new filename.

Deleting a parent journal breaks all branches and checkpoints that point to it,
so removing a journal should remove its `<journal>.*` siblings as well. `pbox`
never deletes journals itself except for a failed branch's own file.

## Indexes and replaying to an index

A journal **index** is the count of events delivered so far. Because a VM stops
only after a hypercall response ([vmm.md](vmm.md)), replay can stop at any
event—even mid-command.

`pbox replay <journal> --at <index>` (`picobox_runtime::env::replay`) produces a
snapshot of the environment as it stood after `<index>` events:

1. It scans beside the journal for checkpoints named
   `<journal>.<anything>.checkpoint` that point at this journal (ignoring
   checkpoints belonging to other branches) and picks the one with the highest
   index at or before `<index>`, or boots from scratch if none qualify.
2. It replays events up to `<index>` (`Replay::starting_at`, `Replay::until`)
   and stops as a snapshot. Index `0` boots and replays nothing.
3. Branches created from the snapshot journal to `<journal>.<name>`, branching
   at the exact byte offset the VM reached (`Replay::end` or the checkpoint's
   offset), so they can be replayed and re-indexed in turn.

Harnesses obtain the index after a command using `pbox exec --index <file>`,
which records the event count when init sends the command's exit code on
`CONTROL` ([environments.md](environments.md)). Note that subsequent idle waits
advance the journal further, and any snapshot or checkpoint taken after the
command sits at a higher index (since pausing is itself a response), so
replaying `--at` the command's index starts from an earlier checkpoint.

Replay skips all recorded real-time waits (model think time, network latency),
so reaching an index costs only the guest compute before it. Open network
channels from the recording are not redialed: in a branch from the snapshot,
operations on those channels fail with `ECONNRESET`
([environments.md](environments.md)), while new sockets allocate unused channel
numbers.

Replay-to-index enforces the same checks as full replay: running past the
journal's end or exiting before reaching `<index>` (`no event n`) fails startup
and removes the new branch journal.

## Reading a journal

`pbox journal FILE` (`journal::show` over `journal::read`) inspects a journal
without booting a VM.

By default, it prints one summary line per human-meaningful item along with its
event index (passing that index to `pbox replay FILE --at` stops right before
that item):

- Stdin inputs and their text (commands in live environments).
- Stdin reads with no data yet (`-EAGAIN` waits and pause points).
- Stdin close (`stdin closed`).
- `DIAL` and `LISTEN` results.
- Coalesced runs of reads on each dialed channel (count, total bytes, elapsed
  time).

`POLL` and other empty responses are omitted. Byte counts reflect what the
guest received, including `MSG_PEEK` reads and the 28-byte sender prefix on
datagrams.

With `-v`, every event prints on its own line:

- Event index
- Seconds since the first host timestamp (`-` if none)
- Call op and channel (e.g., `RECV on 0` for stdin)
- Result (`timeout` for self-timed `POLL`s; payload bytes for datagrams)
- Byte length (including datagram sender prefix, or channel words for a `POLL`
  timeout)
- First 32 payload bytes, escaped
