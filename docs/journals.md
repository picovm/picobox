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

1. **Origin header:** Tagged with one of two kinds:
   - **Boot header:** The host publish setting, image manifest digest and ABI boot block handed
     to the guest ([vmm.md](vmm.md): command, environment, working
     directory, boot wall-clock time, and RAM size). The boot block’s console
     flag is zeroed so replay can choose its own console. The runtime keeps
     the encoded block for replay without rebuilding the argument and
     environment strings. Checkpoints store
     this same record after a branch header
     pointing at their journal.
   - **Branch header:** Names the parent journal, byte offset and event index (see
     [Branch journals](#branch-journals)). The image and boot parameters come
     from the root journal of the chain.
2. **Events:** Each host response written into the hypercall buffer
   (`Responder::respond`, [vmm.md](vmm.md))—for `RECV`, `DIAL`, `LISTEN`,
   `ACCEPT`, `SEND`, `POLL`, and `HANGUP`—along with the host timestamp (`0`
   when no external input arrived; [time.md](time.md)).

A few special cases keep journals compact and exact:

- **Self-timed `POLL` timeouts:** When a `POLL` times out (or a zero-timeout
  poll finds nothing ready), nothing arrived from outside. The event stores
  one `u32` with the high bit set and the channel count in the remaining
  bits. Ordinary responses use that word for their length. Replay synthesizes the
  timeout response (`live::is_timed_out`, `journal::event`).
- **Non-blocking reads:** When input is not yet available, both the `-EAGAIN`
  response and the subsequent `POLL` are recorded, preserving exact arrival
  timing on replay.
- **Omitted data:** Guest output, hypercall request arguments, exit codes, and
  host memory reclamation ([memory.md](memory.md)) are not recorded. A run with
  no external input writes only its boot header (a few hundred bytes),
  regardless of how much it prints.

### Durability, permissions, and compatibility

The recorder wraps `Responder` so it captures exactly what crosses the VM
boundary. Before returning to the guest, it writes one word for a timeout
or uses `writev` for an ordinary response (length, header and payload).
There is no user-space buffering or `fsync`. If the VMM dies, at most the
in-progress event is truncated. A host crash can lose unwritten page-cache data.

Journals and checkpoints are created with mode `0600` (owner-only, ignoring
umask) because they contain all inputs sent to the guest. Runs without
`--journal` skip encoding the header and events. The server still counts
responses for the index returned by each command.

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
`<name>.journal` beside its parent, where `name` is the new environment's
name. For example, branching `run.pbox` into `a`, then `a` into `b`, and
saving each environment as `ready` gives the following layout.

```text
run.pbox
run.pbox.checkpoints/ready
a.journal
a.journal.checkpoints/ready
b.journal
b.journal.checkpoints/ready
```

The branch file starts with a header containing:

- The parent's filename (relative, so moving a directory as a whole keeps the
  chain readable).
- The logical byte offset and event index where the branch diverged (two u64s).

Only the branch's own events follow. Because journals are append-only, the
parent can keep growing without affecting any branch's prefix. A checkpoint
starts with this same record, followed by the boot header and VM state.

After any checkpoint search, the reader walks backwards to the checkpoint
offset or the boot header. It records the byte ranges to read, skipping
generations that start at or after the requested event. Replay reads those
ranges in order with one 64 KiB buffer, opening each file as needed. The
position consumed at the last event gives the next branch its byte offset.

`pbox journal` also streams the history, printing complete events as it
reads them. Callers that need a flat copy can use `journal::read`.

A missing file in the requested range fails with its path.
A parent shorter than the required prefix fails as truncated.

### Immutability and cleanup

Journals are never overwritten: `pbox run --journal FILE` refuses an existing
file, creating the journal only if it is new, so two starts naming one file
cannot both write it (streaming to an existing FIFO is allowed, though a FIFO
recording cannot be branched or loaded with `--at`), and every branch uses a new filename.

Give each recording its own directory so it can be moved or deleted as a unit. Removing an intermediate journal can
break replay of its descendants. To remove a recording, remove the root
journal and its branches and checkpoints together. `pbox`
never deletes journals itself except the one a failed start made (never a
FIFO) and a failed branch's own file.

## Indexes and replaying to an index

A journal **index** is the count of events delivered so far. Because a VM stops
only after a hypercall response ([vmm.md](vmm.md)), replay can stop at any
event—even mid-command.

`pbox load <journal> --at <index>` (`picobox_runtime::env::snapshot`) produces a
snapshot of the environment as it stood after `<index>` events, even long after
the environment itself has stopped, and prints the snapshot's name:

1. It looks in `<journal>.checkpoints/` for this journal and each relevant
   ancestor and picks the latest checkpoint at or before
   `<index>` on this history. A branch can reuse a checkpoint of any
   ancestor up to the earliest event index where the intervening branches
   forked. This matters when a branch rewinds before its parent's fork.
   The journal named inside each checkpoint identifies its owner. If no
   checkpoint qualifies, replay starts at boot.
2. It replays events up to `<index>` (`Replay::from_events`, `Replay::until`)
   and stops as a snapshot. Index `0` boots and replays nothing.
3. Branches created from the snapshot journal to `<name>.journal`, branching
   at the exact position the VM reached, so they can be replayed and re-indexed in turn.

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

`pbox journal FILE` (`journal::show` over `journal::open`) inspects a journal
without booting a VM, one line per event, starting with its index (passing that
index to `pbox load FILE --at` stops right before that event):

- Event index
- Seconds since the first host timestamp (`-` if none)
- Call op and channel (e.g., `RECV on 0` for stdin)
- Result (`timeout` for self-timed `POLL`s; payload bytes for datagrams)
- Byte length (including datagram sender prefix, or channel words for a `POLL`
  timeout)
- First 32 payload bytes, escaped
