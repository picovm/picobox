# Time and randomness

Time inside the VM is virtual, so runs repeat; real time enters only
with the network's responses and stdin, where it is needed (certificates,
signed package lists), and is journaled with them, so replays repeat
too. Randomness is one stream from a fixed state. Why it is done this way, and what it costs:
`design.md`.

## How time works

Time since boot (`CLOCK_MONOTONIC` and the other boot clocks) is a
counter that advances 10 µs (`time::CHARGE`) as each syscall is done
(`sched::after_syscall`, with the slice's count) and at every emulated
`rdtsc` and `rdtscp`; nothing inside a call moves it, so a clock read
and a file time set read the time before the call's own charge. A call
that waits is charged once, as it is done, however many times the
kernel ran it again meanwhile (a futex wait's or a vfork parent's retry
for a wake's answer, a pipe read's for a write), so a program's clock
doesn't depend on how it was woken (an `exit` too is charged as it is
done, as its thread ends, and a wait a signal ends with EINTR as the
handler is set up; one whose process is killed meanwhile isn't). A program's work so takes time by its own calls, the same on
every replay: loops waiting for time to pass end, a loop of syscalls
(a zero-timeout `select`, as tox's output readers spin on while its
main thread sleeps: `spin.rs`; a non-blocking read answering `EAGAIN`)
lets a sleeper beside it wake, and work raced against a timer can
lose, as on Linux (Firefox's headless screenshot needs the parent's size
update, sent on a timer tick, before its page loads: 10 µs a call lets
it come, 1 µs did not). Work between syscalls (pure compute) still takes
no time (below). A `sched_yield` with no other
thread to run lets 1 ms pass (`sched::YIELD_WAIT`, or less, to the
soonest deadline), waiting on the sockets other threads await, if any,
that long (`processes.md`): the charge alone would let 10 µs pass a
yield, and no real time for the network's answers to come in. `clock_getres` says
every clock reads to the nanosecond: asyncio fires each timer due within
the resolution, so a wrong one fires every timeout at once (a garbage
resolution made Terminal-Bench's chess-best-move time out). `rdtsc` (and `rdtscp`)
adds seeded noise to it (see Randomness below). Sleeping
(`nanosleep`, `clock_nanosleep`) and every wait with a timeout let other
threads run, and when none can, the counter jumps to the earliest
deadline: waits take no real time, but a wait for a host socket, which
takes real time, and the counter moves on by as much. A wait of 292
years or more (`sleep infinity` asks for i64::MAX seconds) has no
deadline (`time::deadline`): it waits for good, as on Linux, and time
never jumps there.

The wall clock (`CLOCK_REALTIME`) is that counter plus the boot time
(`time::Clock.boot_time`): when the guest booted, on the wall clock. Both are
virtual. The boot time starts at the image's creation (its config's `created`, but not before
2026-01-01, which a `created` missing, unreadable, or past 2554 counts as; the boot block carries it), so no file in the image is from
the future and a run with no network repeats exactly. Every response
that brings something from outside carries the host's time
(`Response::time`, only on a call that brings input: abi's `Response::to`): a POLL's (the network's, a look that doesn't wait
too) but one that ended at its own timeout (picobox-vmm's live.rs, `timed_out`), and a stdin RECV's (below) or a RECV's of a connection's bytes or its
end, or an ACCEPT's connection; the rest carry 0 (a DIAL's, SEND's, HANGUP's, a read's -errno). A POLL that waited out its timeout, or a zero one that
looked, and found nothing ready brings nothing: it carries 0, the
guest's clock moves by exactly the timeout, and the journal holds only
its channel count (`journals.md`). So the wall clock catches up to real time whenever a
POLL finds something ready or something is read (journaled with the response, so a replay
sees the same), and the boot time moves forward (never
back) so that the wall clock reads it (`catch_up_boot_time`). A blocking
connect's DIAL answers at once and carries no time (the host connects in
the background), but the connect then waits in the idle POLL, whose
response carries the host's time, so the wait moves the clock. What comes from outside has real dates (TLS certificates'
validity, signed package lists, tokens, servers checking our clock), and
by the time any of it is checked, the first DNS answer has set the clock.
Input brings it too: a RECV on CONTROL on a host that keeps real time
(`pbox run -i`, a live environment's commands) carries the host's time,
so between an agent's commands the clock moves on as real time did
(seconds of the model's thinking), and file times, `date`, and Python's
cached bytecode behave across steps as under docker. Hosts that keep no
real time (tests) give 0, and nothing moves. These responses and times
are journaled, so a replay sees the same times. Only the
wall clock steps; the boot clocks don't, so timeouts and durations in
progress are untouched (as when NTP sets a Linux clock at boot). But
between a live environment's commands the boot clocks move too: the
guest waits for the next in a POLL, which takes real time
(`environments.md`).

CPU time is not counted, only calls: a loop that makes no syscall and
no `rdtsc` takes no time, and a timer never fires around it (a known difference from Linux;
a clock of retired branches is the later option for it). There is no vDSO, so libc asks the kernel.

## Randomness

Every source a program can draw on gives the same values every run of
the same inputs:

- `getrandom`, `/dev/random`, and `/dev/urandom`: an xorshift64
  (`pseudo::random`, beside the devices it answers) from a fixed state,
  so every run, and its replay, draws the same stream, each step's
  eight bytes (a call's last step's leftover dropped). A write to
  `/dev/random` or `/dev/urandom` mixes its bytes into the state, as
  Linux's does (`pseudo::dev_write`: each byte XORed in, then a multiply
  by the golden ratio; a state left at 0 is set to 1), so writing a number there gives a running
  environment a stream of its own; the write is a program's like any
  other, so a replay mixes the same bytes.
- `AT_RANDOM`, the 16 bytes glibc takes its stack canary and pointer
  guard from: the next 16 of the same stream, so each program has its own
  (`exec.rs`).
- `rdtsc` and `rdtscp`: virtual time plus noise from a second state
  (`time::tsc`), kept apart so that how often a program reads the clock
  doesn't change what `getrandom` gives. A write to `/dev/urandom`
  doesn't reach it: its noise is the same in every run.
- `RDRAND` and `RDSEED` are absent from the pinned CPUID (`vmm.md`), and
  there is no address randomization.

The noise on `rdtsc` is a case where a steady clock is not enough. With
RDRAND hidden, aws-lc seeds itself from CPU jitter: it times its own
loops with `rdtsc` and takes the variation as entropy. Its health tests
first check that the timer isn't stuck: the first, second, and third
differences of successive readings must not be zero, and the same delta
must not repeat too often. A counter rising a fixed step per read has a constant
first difference, so every second difference is zero, and aws-lc gave up
on its only entropy source and aborted, silently: hf_xet's downloads
(Terminal-Bench's reshard-c4-data) died with it. A step that varies by a
simple pattern (1000, 1001, 1002, ...) fails the same tests a difference
later, so the steps need noise that looks random. Noise from a fixed state keeps
runs repeating (its state is in guest memory, so a branch and a replay go
on with it), and it stays under the 10 µs each read adds, so `rdtsc`
still only rises. The entropy is not real, and need not be: nothing in
the VM is unpredictable to someone holding the image and the inputs,
which is what makes a run repeat.

The cost: every environment draws the same stream, so N runs, or N
branches from one point, make the same random choices unless their
inputs differ (a branch goes on with its parent's state). A write to
`/dev/urandom`, by a run's command or in each branch (`pbox exec <copy>
sh -c 'echo N >/dev/urandom'`), gives each a stream of its own. One stream
shared by every process is no source of reward noise on the tasks
measured: shifting it by a byte changed no reward on 17 SWE-bench pytest
tasks.
