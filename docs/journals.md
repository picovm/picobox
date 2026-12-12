# Journals: record and replay

A journal holds what a run took in (stdin, network answers) and a hash
of what it sent out; since the guest is deterministic, that is enough to
run it again, offline, and check it.

## How journals work

A journal holds what a run took in, no more: `wl run --record FILE`
writes records, each a tag and then its fields, each a u32 length and
the bytes: first `H`, what ran (the image's manifest digest; the command
and environment, as resolved from its config, each string ending in a
NUL, which none can hold; the directory; whether it had stdin; the wall
clock at boot; and RAM's size), then a record per read of stdin (`I`,
then `T`: the host's time when it came) and per network answer (`N`),
and at the end `E`, the exit (u16; 256 for a kernel panic),
and a hash (u64, FNV-1a) of all the run sent out: its output, errors,
and network requests, each tagged with its length. It wraps the `Host`, so it sees
exactly what crosses the boundary, but for kernel messages (`LOG`),
which it neither keeps nor hashes. Output is not kept: the guest is
deterministic, so the replay makes it again. A run with no input records
only its header and end, some 200 bytes however much it prints. Without
`--record`, `wl` records the run to nowhere, so both run the same code.

`wl replay FILE` boots the same image and command at the same time,
answers reads and network requests from the journal in order (so it runs
offline), and checks the exit and the hash: any difference (another
kernel, a changed image, a bug) fails the replay. A different kind of
request (a read where the journal has a network answer) fails it at once;
other differences, at the end.

## Reading one (`trace.rs`)

A journal is inputs and a hash, not readable on its own; `wl replay
--trace FILE` replays it and prints, as JSON lines, everything that
crosses the boundary: the header, each read of stdin (a live
environment's commands), each write to stdout or stderr, each network
request decoded (socket, address, the bytes, cut at 400, the answer),
and the exit.
The replay makes all of it again from the inputs, and the hash at the end
proves it is the run that was recorded: a complete, checked account of an
episode, for people or for an agent auditing another's.
