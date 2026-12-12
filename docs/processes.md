# Processes and threads

One vCPU, and threads switch only at syscalls: this is where determinism
starts. A syscall that must wait doesn't wait in the kernel: it rewinds to
the `syscall` instruction and is retried when something has happened, so
the kernel needs no threads of its own and one stack.

## Processes and threads (`task.rs`, `wait.rs`, `sched.rs`, `arch.rs`)

One vCPU and cooperative scheduling: a thread runs until a syscall blocks
or it exits. A blocking syscall (a read of an empty pipe, `wait4`, `poll`
with nothing ready, a futex wait, a sleep) doesn't wait inside the kernel:
it rewinds the program's instruction pointer to its `syscall` instruction
and marks the thread waiting; when the thread runs again, it simply
retries (a futex wait that a wake ends, and a vfork parent, take the
wake as their answer, 0 or the tid clone made, without looking again; a
wait past its deadline retries once more without waiting: a futex wait
returns ETIMEDOUT before it reads its word, a poll reports what is ready
by then, and select empties its sets). So there are no kernel threads and one kernel stack
serves all. Which waiting threads are worth retrying comes from what
they wait on: a syscall's try names the keys (`wait::Key`) of what it
looks at (`wait::wait_on`, onto `Thread.waits.keys`), a pipe's side, an
eventfd, the epoll an `epoll_wait` waits in, and a host channel (its
key from the channel awaited, `wait::await_channel` onto
`Thread.waits.channels`, one record of it) (a
file's readiness names its keys whatever it finds: `kernel.md`,
`files.md`). An anon file's key is its number (`fs::new_ino`), not
its address: a waiter on an anon file another thread closed (its wait still
live) would otherwise be woken by a new anon file the heap put in its place
(`reused` in the syscalls tier), and which anon files share a place depends
on the heap's layout. If it blocks, `after_syscall` puts the thread in each key's
list of 256, by a hash of the key (`Waiters.waiters`), under a number for
this wait (`Thread.wait_id`). A change of the anon file wakes its key
(`wait::wake`: a pipe or an eventfd written, a pipe read where a
writer may lack room, a pipe's end closed, a socket ready, an epoll's
set changed), which walks the one list and wakes the waiters on that
key, each then out of the list. Nothing is removed otherwise: as the
thread goes back to the program, its waits are forgotten
(`Thread::reset_waits`, with the awaited host channels), and an entry
is stale once its thread waits no more (its `Run` not `Waiting`) or
waits again under a new number, dropped at its list's next
walk, or when a push would grow the list (the number is 32 bits, so a
`Thread` fits 1,216 bytes: after a wrap an older entry may look live,
which costs at most a retry of another wait, as a wake takes only a
thread whose wait looks at its key now, `Thread::waits_on`); so a syscall that never
waits (a stat, a getdents) pays nothing for the lists at its end.
Nothing wakes every thread: each wait is woken by its own event, and
one that names no key only by its deadline or a signal:

| Wait | What ends it |
|---|---|
| `wait4`, `waitid` (a child not yet exited) | `Key::Process` of the waiter, named only as it blocks: a child's end (`end_process`, which wakes pid 1's too when it leaves orphans that have ended, pid 1 their new parent) |
| `accept`, or a poll of a listener | the listener's `Key::Ino`: a connect (`socket::connect_inside`) |
| `sigtimedwait` | `Key::Process` of its process, named only as it blocks: a signal sent to it (`signal::send`); its deadline |
| `pause`, `rt_sigsuspend`, a wait's mask (ppoll's, pselect6's, epoll_pwait's), or any wait a signal it doesn't block ends | that signal: `signal::send` has `wait::interrupt` queue each thread that doesn't block it |
| a sleep (`clock_nanosleep`), a poll of nothing or of always-ready files' other events | its deadline |

A thread's exit, not its process's last, wakes its joiner (its tid's
futex); nothing else waits on it.

Every wait names its keys as it looks (a futex wait its futex, a vfork
parent its child by `Key::Vfork`): a pipe's or
an in-guest socket's sides, an eventfd, a host channel (a stream's
connect and receive, a send's room, stdin), a datagram socket's
channel still to come (its key the socket's number: its first send, another
thread's, dials it), an epoll's set, a file's record locks (`F_SETLKW`'s
`Key::Ino` by the file's inode number: `files.md`). Woken (its
`Run`'s `woke`: `Woken` by a change it waits on, or `Again` at a
switch to it), or past its deadline, it retries; a futex wait and a
vfork parent take `Woken` as their answer (0; the child's tid), not
looking again (the futex word may not have changed yet). Every
`wait::wake` (not a futex's or a vfork's `wake_some`) also moves the wake count, which only says whether anything happened, for a
yield (below); epoll's edges are each file's own count (`files.md`). Waits with a timeout end when virtual time
reaches it (a retried wait keeps its first deadline): a thread waiting
past its deadline is runnable, as one woken is, and the scheduler looks
at deadlines only where it looks for a thread to run, never after a
syscall that goes on: there it looks at the waiting threads' deadlines
only once the clock has reached the soonest it knows (`Sched.soonest`,
lowered as a thread with a deadline is switched from, found again
when the clock reaches it), and those past theirs join the run queue
(below). When no thread can
run and a program waits for a socket or stdin, the VMM waits for it, up
to the earliest timeout, and time moves as far as that took; otherwise
time jumps to the earliest timeout, and with none the threads are stuck
for good: the run ends, as killed (137), as a harness's timeout would
end it (by decision, as running out of memory does). A thread that yields (`sched_yield`) while no other can run
lets a little time pass and goes on: 1 ms (`sched::YIELD_WAIT`, or less,
to the earliest timeout or alarm), so a thread spinning on `sched_yield`
until a sleeper wakes reaches its time; if a thread waits on the network,
the yielder waits for its sockets that long, as a spinner on Linux lets
the network's answers come in real time. Jumping to the earliest timeout
instead made stress-ng's link stressor, which yields in its loop, one
bogo-op under its one-day alarm (`yields.rs`: about 2,000 yields under a
2 s alarm). Looking without
waiting and then jumping timed out reads whose bytes were real
milliseconds away (a resolver's 5 s poll beside uv's spinning threads,
filter-js-from-html's lookup); waiting out the whole timeout would stall
a yielder that has work. Its cost: a thread yielding often as the only
one runnable, beside another waiting on a slow host socket, pays up to
1 ms of real time a yield (about 1,000 yields a second at most); if a
task shows it (the profiler's time mode would), the bound drops, or a
yield waits only when its last look found nothing. (A thread woken by a ready socket runs: it is
not yielding, though no other thread can run.)

A process (`Process`) is what its threads share, as Linux's
signal_struct and sighand are with the mm and files its tasks point to:
its pid (its first thread's tid), parent, group, handlers, `alarm` timer,
address space, and file table (fds, cwd, umask), which give way to its
wait status once it has exited, a zombie's until `wait4` (`State`:
`Live` or `Zombie`). Its threads hold it by a
reference-counted handle, and a table (`Tasks`) keeps every thread, in
a slot it keeps for life (an exited thread's, once out of the run
queue, is free for a new thread),
so the running thread is a slot that a switch never has to find again,
and every process, live or a zombie, in the order they were made, for
`wait4`, `kill`, and groups. A new process's space is a
reference-counted handle too: `CLONE_VM` (vfork) shares the parent's,
otherwise it gets a copy, and the last handle to go frees it (exit lets
go of it, exec of the old one). Its file table is its own, a copy of
the parent's: `CLONE_FILES` for a new process, which no program in use
asks for, is `EINVAL` and logged as missing. A new thread
(`CLONE_THREAD`) uses its process's space and files (one asking for its
own, which no program has, is logged as missing). A thread (`Thread`) holds what is its own: its tid, registers, signal mask
and pending signals, alternate stack, name (`comm`: `files.md`), and where it
is in its wait (`Run`, which only `wait.rs` reads or writes, the
scheduler asking it): ready; waiting at a syscall to retry once woken
(`woke`: by a change it waits on, or once switched to) or past its
deadline, with the deadline its retries keep (a sleep is such a wait,
with only a deadline), its kind (`wait::Wait`) saying what a signal it
doesn't block does: `Restartable`, it ends, the syscall run again after
a handler with SA_RESTART (a read, a futex wait without a timeout);
`Timed`, with the deadline if any, it ends with EINTR (a wait for an
event or a time, `wait_until`'s, and a futex wait with a timeout);
`Vfork`, nothing (a vfork parent, until its child's exec, the exit of
the thread clone made, whose tid it keeps and returns, or its process's
end); a futex wait (woken by `wait::wake_some` of its futex, in the
list of its key, so a wake looks
only at the threads of its list; a list keeps its room, so a wait
allocates nothing once warm) returns 0, past its deadline ETIMEDOUT; or
exited, its slot free once out of the run queue. The syscall entry saves all
of a thread's registers (`Regs`), in the layout an exception's
entry saves them in, so a fault's signal works on
the frame it came with, and a syscall that must leave by `iretq` does so
from its own frame; with the FPU, SSE, and AVX state
(saved by `xsave`) and the fs and gs bases (fs's the TLS pointer;
`arch_prctl` keeps them there as it sets them, so a switch only writes
them back), that is all of its CPU state, kept with a copy of its
registers while it is off the CPU (`arch::Context`, the thread's
`context`). After each syscall, a thread goes on unless it has a reason
to switch. The six reasons are this document's grouping; the code keeps
one flag for the first three, that the thread yielded (`Sched.yielded`),
beside its `Run`, the slice's start, and the signal and alarm check
(`sched::after_syscall`):

| Reason | When | Then |
|---|---|---|
| Yield | `sched_yield` | the others first; alone, it waits up to `YIELD_WAIT` (`sched::idle_until_event`) for the host channels others await, that time passing |
| Idle | a `poll`, `select` or `epoll_wait` (and their `p` forms) with a zero timeout found nothing ready, another thread queued (`sched::yield_if_others`) | as Yield. A pipe write doesn't yield to the reader it wakes, so a poller spinning for another's write ran out its slice each handoff: LMbench's `benchmp` child, polling its pipe for its parent's bytes, reran its setup 263 times a process of `lat_mem_rd 64m` against 5 natively (`handoff.rs`: up to 995 polls a handoff before, one after). A lone poller goes on, as a yield with nothing else to run would wait `YIELD_WAIT` (`handoff.rs` times 100 such polls); a thread queued that can no longer run (it exited) makes the poller wait it once |
| Handoff | it woke a futex waiter (`FUTEX_WAKE`: `wait::futex_wake`; every other wake leaves the waker running) | as Yield, the woken first: without it, a waker that computes on without syscalls kept them waiting, and node ran twice the instructions, its optimizing compiler's thread never getting to run |
| Block | it can't go on: waiting, or exited | the next that can, or `idle_until_event` until one can |
| Slice | 10 ms of virtual time (`SLICE`: 1,000 syscalls, or emulated rdtscs and rdtscps, at 10 µs each: `after_rdtsc`) since the host channels were last looked at | a look, without waiting, at the host channels blocked threads await (`sched::poll_blocked`), then the next thread, as Linux would preempt it |
| Signal | a signal it doesn't block, or an alarm, is due | it goes on, and `signal::deliver` acts |

Giving way (the first three) takes the yield path even if the thread
also can't go on (an exit wakes its `clear_child_tid` waiter); and the
slice's look is taken whenever the slice is up, a thread that yielded
at its slice's end looking too. The next thread is chosen round robin:
the threads that
can run, but the running one, wait in a run queue (`Sched.candidates`), joining its end as they come to (made, woken by a change,
sent a signal, past their deadline, or switched from while
they still could), so the scheduler takes its first, walking the table
only once a deadline has passed (above) or when no thread can run;
one that can't any more by its turn (it exited, or another thread took
its signal) is passed over, and an exited thread's slot is free only
once out of the queue. Switching to
a thread in another address space loads its page tables. Nearly always
there is no reason, and the exit path (`sched::after_syscall`, the thread
found once) sees that in a few tests; otherwise it calls `reschedule`,
kept out of line so the common case
needs none of its frame, and then `signal::deliver`, which goes on to
the next thread whenever a signal kills the current one, in a loop.

The slice is what lets a stuck reader's writer run:
tox's output readers loop on `select` of a pipe at its end, which returns
at once, and its main thread waited forever to see the command exit
(SWE-bench's sphinx tasks run their tests through tox). The look is
what lets a live environment's next command (and a branch's or a
snapshot's request) in beside a busy job, so the slice is the virtual
time since the last look, whichever threads spent it: threads
that hand the CPU to each other (`yes | cat`) still end one, though
they never let the CPU idle; and a thread switched to has what is
left of the slice, not a slice of its own. A slice starts afresh after
every idle, so time that jumps while no thread runs (to a deadline, or
a lone yielder's wait with nothing awaited) is not spent from one. Every charge is the same 10 µs, so the slice is a count of
syscalls and rdtscs (and syscalls a signal ends) read off the clock;
its length is the one that count had.

A thread that computes without syscalls keeps the CPU, the others
waiting until it makes one (a Python thread spinning while its GIL's
waiter sleeps on a timed futex: pytest's capture test): nothing stops a
program between its calls (`spinner.rs`), so a timer in the guest never
fires around such a loop either (a known difference from Linux).

`fork` creates a process with a copy of the memory; `vfork` and
`posix_spawn` (`CLONE_VM`) one sharing it, as in Linux, so the child's
writes (glibc's report of a failed exec) reach the parent, which waits
(`CLONE_VFORK`) until the thread clone made execs or exits (the
child's first thread, even while its other threads live on, or with
`CLONE_THREAD` the new thread), or the child's process ends, from any
of its threads: it never waits for good; `clone` with `CLONE_VM | CLONE_THREAD` creates a thread.
`clone3` is `clone` with its arguments in a struct (glibc's
`pthread_create` and `posix_spawn` call it first), its stack a range,
and one flag more: `CLONE_CLEAR_SIGHAND`, posix_spawn's, gives the child
the handlers exec would leave (`signal::for_new_process`); its `set_tid`,
`CLONE_INTO_CGROUP`, and a struct but of glibc's size (88 bytes: Linux
takes an older one too) are `EINVAL`, logged as missing, and so are a
namespace (`CLONE_NEW*`) and a pidfd (`CLONE_PIDFD`); `CLONE_CLEAR_SIGHAND`
for a thread is ignored, where Linux's is `EINVAL`. A child's exit sends SIGCHLD
whatever exit signal it asked for (clone's low byte, clone3's
`exit_signal`; another is logged as missing); clone's flags are 32 bits,
as Linux's. A tid is the next of a count from 2 that wraps at 4,194,304
(Linux's PID_MAX_LIMIT, what /proc/sys/kernel/pid_max says) back to 300,
past each number a live thread, a process (a zombie too), or a group
holds (`process::new_tid`).
`CLONE_SETTLS` (a base past the program's half `EPERM`, as for
`arch_prctl`), `CLONE_PARENT_SETTID`, and `CLONE_PARENT` (the child
its caller's sibling; `EINVAL` for pid 1, which has no parent) are as
Linux's;
`CLONE_CHILD_SETTID`'s tid is written when the child first runs, so it
lands in the child's memory. A futex is its address in its process,
unless it is in a shared mapping and not `FUTEX_PRIVATE_FLAG`: then its
physical address (`mm::shared_phys`), so a wake in one process reaches a
waiter in another, as Linux keys it by its page (glibc's process-shared
semaphores, which Python's multiprocessing locks are, in `/dev/shm`);
its word is read first, faulting its page in, as Linux's key finds it,
so a waker that never touched the page still has its frame
(`futexshared.rs`). A
`FUTEX_WAIT_BITSET` or `FUTEX_WAKE_BITSET` bitset is taken as
match-any, which glibc passes; any other is logged as missing.
`FUTEX_WAKE_OP` (VLC's GUI) is Linux's: it wakes on the first word,
applies its op to the second, and wakes there too if the second's old
value passes its test (a misaligned word is taken: a known difference from Linux). A
thread's exit zeroes and wakes its `CLONE_CHILD_CLEARTID` word
(pthread_join), and the last thread's exit ends the process;
`exit_group` ends them all. `execve` replaces the program after checking
it can (errors leave the old one; `exec.rs`), then ends the other
threads (a thread other than the first that execs takes the pid as its
tid), closes fds marked close-on-exec, and starts with the initial FPU
state and no TLS pointer (the process's part, `task::begin_new_exec`). An
exited process stays a zombie for `wait4` (a pid, any child for -1, a
child in the caller's group for 0 or in group g for -g, and `WNOHANG`) or `waitid` (`P_PID` or `P_ALL`, and
`WNOWAIT`, which leaves it there: asyncio's child watcher waits so before
it reaps), but when its parent ignores SIGCHLD (`SIG_IGN`, or
`SA_NOCLDWAIT`): then it is reaped at exit, as Linux does, so a daemon
that forks per request and never waits keeps no zombies, and a `wait4`
waits for the children left, then gives `ECHILD`. Its children go to
pid 1, and pid 1 is sent SIGCHLD for each that has ended already (reaped
then if pid 1 ignores SIGCHLD), as on Linux:
dumb-init reaps only on the SIGCHLD it waits for. When
pid 1 exits, the VM does, as a container does with its main process:
with its exit code, or 128 + the signal that killed it, as a shell
reports it (`end_process`). pid 1 is our init first (`picobox-init`,
`environments.md`), booted from `/pbox-init`: under `pbox run` it execs
the program in its place; in a live environment it stays, ending only
at CONTROL's end (the environment's stop, the VM exiting 0; no signal
ends it, `signal::default_kills`), the image's command and each command its
children, and it reaps whatever ends (orphans too) on each SIGCHLD. `setsid` returns the pid (there is one session; a group's leader
calls it too, where Linux's is `EPERM`), and process
groups are kept per process (`setpgid`, `getpgid`, `getpgrp`; `getpgid`
of a thread's tid is missing, `ESRCH`, as no traced program asks it; a fork's
child is in its parent's; `setsid` makes a process its own group), which
`kill` sends to (0: the caller's; -g: group g; -1, every process, is
logged as missing); `getsid` gives the group. Every process has nice 0
(`getpriority` 20), and `setpriority` changes nothing: sudo's PAM
session (`pam_limits`) fails without the three. Every thread is
`SCHED_NORMAL` at priority 0, and `sched_setscheduler` changes nothing
(ZeroMQ's threads read their policy and set it back). `ptrace(PTRACE_TRACEME)`
succeeds, there being no tracer (an anti-debugging check asks so);
tracing another process is `EPERM`, logged as missing (Wine's server
reads and writes a child's memory so).

Whom a process acts as (`task.rs`'s `Cred`): its user and group ids, each
real, effective, and saved, held by the process (Linux keeps them per
thread, but glibc and musl change every thread's at once) and copied by
`fork`; root at first. There are no supplementary groups: `getgroups`
gives none, and root's `setgroups` keeps none (logged as missing; apt
checks only that it is in no group but its own).
`setresuid` and the like change them, and only root (effective uid 0)
may take an id it doesn't already have, so a process that dropped all
three can't come back: apt drops to `_apt` and checks that. `execve` of
a set-user-ID file makes its owner the effective uid (sudo, run by a
user, checks it is root: TUA-Bench's 106), and every exec makes the
saved uid the effective one, as POSIX's exec does; a set-group-ID file's
group isn't taken (logged as missing), no program having needed it. The
new program's aux vector has the ids as exec left them, and `AT_SECURE`
when the effective ones aren't the real ones, as Linux sets it: glibc's
ld.so then ignores `LD_PRELOAD` and the like, in a set-user-ID program
only. Nothing else reads them but `getuid` and the like, a socketpair's
credentials (`process::ucred`), and no permission is checked against them: files'
modes count only for execute (`faccessat`, `execve`).

Signals (`signal.rs`, which sees the threads, as `task.rs`, `wait.rs` and `sched.rs` do) go
as far as programs have needed. `rt_sigaction` records a process's
handlers (shared by its threads, copied by `fork`, reset by `exec` but
for ignored ones, as is the alternate signal stack), with their
`sa_mask` (and the signal itself blocked while its handler runs;
`SA_NODEFER` and `SA_RESETHAND` aren't there), and `rt_sigprocmask` each
thread's mask; SIGKILL and SIGSTOP can't be caught or blocked. A child's
exit makes SIGCHLD pending on its parent if it has a handler (its
siginfo: its pid and real uid, `CLD_EXITED` and the exit code, or
`CLD_KILLED` and the signal, of the child that exited last, kept on the
parent process; waitid's and `rt_sigtimedwait`'s the same, one
`signal::siginfo` for each). A signal a program sent to a
thread names its sender, its pid and real uid, kept with it pending
(`ProcessSignals.thread_from`): `SI_TKILL` for tkill's and tgkill's
(glibc's SIGCANCEL handler acts only on `SI_TKILL` from its own process,
so pthread_cancel needs it: VLC's quit); kill's is `SI_USER` with no
sender (a known difference from Linux). A thread's own pending signals' senders are its
process's, keeping `Thread` small, so
one signal pending on two threads from two senders shows the last. The
kernel's own (an alarm's, SIGPIPE) have `SI_USER` and no sender. A signal sent to the
process (kill, a child's SIGCHLD, an alarm) is pending on the process
(`ProcessSignals.pending`, Linux's shared queue), for any of its threads
that doesn't block it, now or later (an unblock, a wait's mask, a
handler's return), to take; it outlives any thread, through exits and
exec (the dedicated-signal-thread pattern, `sigthread`). The current
thread, running and not blocking it, takes it as its syscall returns, as
Linux prefers it; else `send` has `wait::interrupt` queue each thread that doesn't block it,
the first to run takes it, and the rest are passed over; so one that
blocks it again before taking it (a ppoll that found its fd first, its
own mask back) leaves it to another (`sigshared`), as Linux's retarget
at a mask change would. No retarget at `rt_sigprocmask` is needed
because there is one CPU: a woken thread takes the signal at its next
return to the program, before its own code can change its mask, and the
design rests on that. If the kernel ever runs on more than one CPU,
this has to be revisited: a thread could then block a signal it was
woken for while another waits. One sent to a
thread (tkill, tgkill, SIGPIPE) is the thread's own
(`ThreadSignals.pending`), taken before the process's, and goes with it,
as Linux's. On the way back from any syscall, a signal the thread doesn't
block runs its handler: the kernel puts Linux's x86-64 frame on the
program's stack (the restorer to return to, a ucontext with the
registers, the old mask, and a fault's error code, trap number, and a
page fault's address, cr2, as Linux's (zeros for a signal sent: Wine
tells an access violation from an illegal instruction by them), a
siginfo, and above them, 64-byte aligned,
the FPU state: xsave's area with Linux's magic numbers, which the
sigcontext's `fpstate`, glibc's `uc_mcontext.fpregs`, points to), or on
the alternate stack (`sigaltstack`) if the handler asks (`SA_ONSTACK`:
Go's do; a stack whose end is past the address space's is taken, its
frame then unwritable: SIGSEGV; a forked child keeps its parent's, a new
thread has none). The handler starts with a fresh FPU, every exception
masked, as Linux's, so an exception the program unmasked can't trap
again in the handler's own float code; `rt_sigreturn` restores it all
from the frame, as the
handler may have changed it (an area xrstor would fault on ends the
process, SIGSEGV, as on Linux; a misaligned one is taken, as Linux takes
it; a null `fpstate` is the initial state).
`rt_sigsuspend` waits until one comes, as busybox sh's `wait` does for
SIGCHLD. `ppoll`, `pselect6`, and `epoll_pwait` wait with the mask they
are given the same way (`poll::found_or_wait`: GNU make lets SIGCHLD in
only while it waits for a job). The mask is the thread's while it
waits, so a signal it blocks neither ends the wait nor goes to it; the
old one is back after the handler, or once the call ends otherwise (it
found something, timed out, or failed when run again, its fd closed or
its timeout unmapped meanwhile: `poll::unmasked`), and a signal the wait held back is handled then. A thread the signal goes to while it
waits (in a futex, a sleep, a poll) stops waiting, for the handler (tokio's
runtime waits so while its self-pipe's reader waits for the handler);
its syscall then ends or runs again as below. One woken from a futex
wait runs its retry first, which returns 0, and the signal's handler
after it.

A fault in a program is a signal (`signal::fault`): a page fault the memory
map doesn't resolve is SIGSEGV with its address, `SEGV_MAPERR` for a page
not present (a `PROT_NONE` one too, where Linux's is `SEGV_ACCERR`) and `SEGV_ACCERR` for one
whose protection forbids the access (SIGBUS, `BUS_ADRERR`, for a
shared mapping's page the file can't be given: `memory.md`); a general protection fault
SIGSEGV with `SI_KERNEL`; `int3` (a breakpoint, as Chrome crashes)
SIGTRAP with `SI_KERNEL`, after the instruction; a stack fault (a stack pointer not
canonical, as a sigreturn may set it) SIGBUS with `SI_KERNEL`; a division by zero SIGFPE;
an x87 or SSE exception the program unmasked (`feenableexcept`, or an
MXCSR a sigreturn restores) SIGFPE with `FPE_FLTUNK` ("unknown", where
Linux's code names the first unmasked flag: a deliberate difference,
a known difference from Linux), at the faulting instruction (SSE) or the next x87 one; a step with the
trap flag set (by `popf`, or a frame `rt_sigreturn` restores) SIGTRAP,
`TRAP_TRACE`; an undefined instruction (`ud2`, a compiler's
`__builtin_trap`) SIGILL, `ILL_ILLOPN`, logged with `hypercall::missing`, as
RDRAND on Intel, where KVM traps it, must not pass unnoticed. Its handler runs if
the program has one and doesn't block the signal (the JVM reads address
0 for its null checks and moves the handler's saved rip on); otherwise
the process ends, killed by it, as Linux forces the default. Any other
exception in a program panics the kernel. The
exception entry clears the direction flag a program may have set
(`iretq` gives it back), as the syscall entry's SFMASK does: the
kernel's copies would run backwards. A
syscall returns by `iretq` when rcx and r11 must keep their own values
(`sysretq` loads rip and rflags from them), as Linux decides: back from a
handler, into one, or a new program. sysret needs a canonical rip (one
that isn't faults in the kernel, on the program's stack, on Intel), and
rip always is: a rip the program sets that isn't canonical becomes 0,
where it faults, and the program's half ends a page short of 2^47
(`mm::TASK_SIZE_MAX`), as Linux's, so the page below 2^47 can't be
mapped (`ENOMEM`) and no `syscall` returns to 2^47.

`kill` sends a signal to a process or a group (`ESRCH` when none is
there; signal 0 only checks; one past 64 is `EINVAL`), `tgkill` and
`tkill` to a thread (glibc's `raise` and `abort`). It goes to the
current thread if that is one of the process's and doesn't block it,
else to one that doesn't, and
stops a futex wait or a sleep as for SIGCHLD; with no handler, a signal
whose default is to end the process ends it when one of its threads next
runs, with that signal as its wait status (SIGKILL always does), but pid
1, which Linux spares as a namespace's init (`signal::default_kills`; a fault
ends it too, as any process with no handler for it). Nothing stops a
process: SIGSTOP, SIGTSTP, SIGTTIN, and SIGTTOU with no handler are
ignored, logged as missing. A signal the process ignores
is dropped when sent, but not one it blocks, whose handler may change
before it is unblocked; unblocked, it is dropped and the next one
waiting is taken at once, in the same mask, as Linux's `get_signal`
goes on (`sigscan.rs`); a wait's mask (`rt_sigsuspend`'s) goes back
only once none is left. `rt_sigtimedwait` takes a waiting signal of its
set, or waits for one (EAGAIN at its timeout). A write with no reader left
sends SIGPIPE to the writer (`files.md`).

A handler that comes while its thread waits in a syscall ends the
syscall, EINTR, as Linux does, after the
syscall has looked once more (a child's exit both ends `wait4` and sends
SIGCHLD: `wait4` returns the child), unless the handler asks it
restarted (`SA_RESTART`) and the wait restarts. Its wait's kind
says which (a vfork parent's, `Vfork`, isn't ended at all): a wait that returned `BLOCK` (a read, `wait4`) and a futex wait without
a timeout restart; a futex wait with one and a wait through
`wait::wait_until` (a sleep, a poll, `select`, `epoll_wait`,
`rt_sigtimedwait`, `pause` and `rt_sigsuspend`) don't, as Linux's -ERESTARTNOHAND and
-ERESTART_RESTARTBLOCK, and would wait on, or start their timeout
again, otherwise. Timers:
`setitimer`'s and `alarm`'s real-time timer is a deadline in virtual
time per process, firing once (an interval is logged as missing;
the deadlines are time.rs's, by pid (`time::set_alarm`, which never
asks for the process: its callers pass the pid), and `sched::fire_alarms`
sends SIGALRM for those due (`time::take_due`), in the order they were
set; the earliest is
kept (`time::next_alarm`), found again when one is set, fires, or its
process exits; the scheduler jumps time
to it when every thread waits; one too far off to come, past
`time::deadline`'s `NEVER`, is none, as a wait's timeout is), and
`pause` waits for a signal
(`rt_sigsuspend` with the mask it has); the timers of CPU time
(`ITIMER_VIRTUAL`, `ITIMER_PROF`) are `EINVAL`, CPU time not being
counted; `getitimer` and `timer_create` aren't there. A sleep a signal
interrupts doesn't say how much was left.
