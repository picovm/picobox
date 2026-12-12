# Journals: record and replay

A journal holds what a run took in (stdin, network answers) and a hash
of what it sent out; since the guest is deterministic, that is enough to
run it again, offline, and check it.

## How journals work

`nook run --record FILE` writes a journal (`journal.rs`, whose module
comment has the bytes): a header of what ran (the image's manifest digest,
the command and environment as resolved from its config, the directory,
whether it had stdin, the wall clock at boot, and RAM's size); then a
record per read of stdin, with the host's time when it came, and per
network answer; and at the end, the exit and a hash (FNV-1a) of all the
run sent out: its output, errors, and network requests. It wraps the
`Host`, so it sees exactly what crosses the boundary, but for kernel
messages (`LOG`), which it neither keeps nor hashes. Output is not kept:
the guest is deterministic, so the replay makes it again. A run with no
input records only its header and end, a few hundred bytes however much
it prints. Without `--record`, `nook` records the run to nowhere, so both
run the same code.

`nook replay FILE` boots the same image and command at the same time,
answers reads and network requests from the journal in order (so it runs
offline), and checks the exit and the hash: any difference (another
kernel, a changed image, a bug) fails the replay. A different kind of
request (a read where the journal has a network answer) fails it at once;
other differences, at the end. A replay on another machine should run
the same: the guest's CPUID is a fixed table, not the host's (`vmm.md`),
so programs pick the same code there (no second kind of CPU has
replayed a journal yet).
The table is fixed per `nook` build, so the journal doesn't name it.

The tests hold every run in the VM to this: each is recorded and
replayed, and the two must match, kernel log and all (`vm` in
`tests/lib.rs`). Two live runs needn't: the network brings in the host's
time and which socket is ready first. Headless Chromium's `--dump-dom`
asks Google's servers for updates on its own, and when its DNS answers
came in another order, its threads read /proc in another.

## Reading one (`trace.rs`)

A journal is inputs and a hash, not readable on its own; `nook replay
--trace FILE` replays it and prints, as JSON lines, everything that
crosses the boundary: the header, each read of stdin (a live
environment's commands), each write to stdout or stderr, each network
request decoded (socket, address, the bytes, cut at 400, the answer),
and the exit (with `--log`, the kernel's log goes to stderr, as without
`--trace`).
The replay makes all of it again from the inputs, and the hash at the end
proves it is the run that was recorded: a complete, checked account of an
episode, for people or for an agent auditing another's.
