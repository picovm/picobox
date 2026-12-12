# Journals: record and replay

A journal holds what a run took in (stdin, network answers) and a hash
of what it sent out; since the guest is deterministic, that is enough to
run it again, offline, and check it.

## How journals work

A journal holds what a run took in, no more: `wl run --record FILE`
writes a JSON header line with what ran (the image's manifest digest, the
command, environment, and directory as resolved from its config, whether
it had stdin, and the wall clock at boot), then a record per read of
stdin (`I`) and per network answer (`N`), each a tag, a u32 length, and
the bytes, and at the end `E`, the exit (u16; 256 for a kernel panic),
and a hash (u64, FNV-1a) of all the run sent out: its output and network
requests, each tagged with its length. It wraps the `Host`, so it sees
exactly what crosses the boundary, but for kernel messages (`LOG`),
which it neither keeps nor hashes. Output is not kept: the guest is
deterministic, so the replay makes it again. A run with no input records
only its header and end, some 400 bytes however much it prints.

`wl replay FILE` boots the same image and command at the same time,
answers reads and network requests from the journal in order (so it runs
offline), and checks the exit and the hash: any difference (another
kernel, a changed image, a bug) fails the replay. A different kind of
request (a read where the journal has a network answer) fails it at once;
other differences, at the end.
