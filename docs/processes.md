# Processes and threads

An environment has a single vCPU, and its threads switch only at system calls.
This cooperative model is the foundation of Picobox's determinism. A blocking
system call never sleeps inside the kernel: it rewinds the thread's instruction
pointer to the `syscall` instruction and marks the thread waiting, so the call
is retried once an event arrives. As a result, the kernel needs no threads of
its own and runs on a single stack.

## Blocking and waking (`wait.rs`)

When a thread calls a blocking syscall (such as reading an empty pipe, `wait4`,
`poll` with nothing ready, a futex wait, or a sleep), the kernel rewinds its
instruction pointer to `syscall` and marks it waiting. Once woken or past its
deadline, the thread retries the syscall.

Two waits take the wake as their answer directly without re-checking:
- A futex wait returns `0` when woken (the futex word may not have changed yet)
  and `ETIMEDOUT` past its deadline.
- A `vfork` parent returns the child's TID when woken.

### Wait keys

While attempting a syscall, the kernel records the keys (`wait::Key`) of the
resources it inspects via `wait::wait_on`: pipe ends, in-guest socket sides,
eventfds, epoll instances, host channels (`wait::await_channel`), datagram
sockets awaiting their first send, file record locks (`F_SETLKW`), futexes, and
`vfork` children (`Key::Vfork`).

If the syscall blocks, the thread is attached to each recorded key's wait list.
Each list entry indexes the thread's own registration, with host channels following the ordinary keys.
A state change wakes only its own key (`wait::wake`). When a syscall returns to
userspace without blocking, its recorded keys are discarded, so non-blocking
calls pay no list overhead. Anonymous files key on their inode number
(`fs::new_ino`) rather than heap addresses, avoiding ABA reuse issues.

Nothing broadcasts to all threads. Waits that do not monitor a resource key are
woken only by their specific event, a deadline, or a signal:

| Wait | What ends it |
|---|---|
| `wait4`, `waitid` (no exited child yet) | `Key::Process` of the waiter, woken by a child's exit (`end_process`, which also wakes PID 1 when reparenting already-exited orphans) |
| `accept`, or polling a listener | Listener's `Key::Ino`, woken by a connection (`socket::connect_inside`) |
| `rt_sigtimedwait` | `Key::Process` of the process, woken by `signal::send` or its deadline |
| `pause`, `rt_sigsuspend`, masked waits (`ppoll`, `pselect6`, `epoll_pwait`), or any interruptible wait | Any unblocked signal, via `signal::send` |
| `clock_nanosleep`, or polling nothing / always-ready files for other events | Its deadline |

Any exiting thread can wake its `CLONE_CHILD_CLEARTID` futex joiner and
its `vfork` parent, even if other threads keep the process alive.

### Deadlines and idle time

Timed waits run on virtual time and keep their original deadline across retries.
The scheduler checks the cached earliest alarm before scanning alarms in
set order. When virtual time reaches `Sched.soonest`, `next_runnable` queues expired
waiters in slot order and finds the next deadline in one pass. The cached
time is a lower bound for off-CPU deadlines. Before idling, the scheduler
checks all deadlines, including the current thread's.

When no thread is runnable:
- If any blocked thread awaits a host socket or stdin, the VMM waits for host
  I/O up to the earliest deadline, advancing virtual time by the elapsed wait.
- Otherwise, virtual time jumps directly to the earliest deadline.
- If there is neither a host wait nor a deadline, every thread is permanently
  blocked; the environment exits as killed (`137`).

A lone thread calling `sched_yield` advances virtual time by up to 1 ms
(`sched::YIELD_WAIT`, capped at the earliest timeout or alarm). If another
thread is waiting on the network, the yielder waits on those host channels for
that duration so incoming replies can arrive.

## Processes, threads, and CPU state (`task.rs`, `arch.rs`)

A `Process` holds state shared across its threads: PID (its first thread's TID),
parent, process group, signal handlers, address space, and file
table (`fd`, `cwd`, `umask`). Once all threads exit, this live state is replaced
by the wait status (`State::Live` to `State::Zombie`) until reaped.

Threads hold reference-counted handles to their `Process`. A central table
(`Tasks`) stores every thread in a fixed slot (reused once the thread exits and
leaves the run queue) and every live or zombie process in creation order for
`wait4`, `kill`, and process-group lookups.

Address spaces are also reference-counted:
- `fork` copies the parent's address space and file table.
- `vfork` (`CLONE_VM`) shares the parent's address space but copies the file
  table (`CLONE_FILES` for a new process returns `EINVAL` and logs missing).
- `clone` with `CLONE_THREAD` shares both the process's address space and file
  table.

The run queue, deadline bound and time slice belong to the same table as
the thread slots. Each thread owns a boxed 1 KiB CPU context. Growing the thread table moves
only its pointer, and the context fits one heap block exactly.

A `Thread` holds per-thread state: TID, saved CPU registers (`Regs`), FPU/SSE/AVX
state (saved via `xsave`), `fs`/`gs` segment bases (TLS pointer managed by
`arch_prctl`), signal mask, pending thread-directed signals, alternate signal
stack, name (`comm`, see [files.md](files.md)), and wait state (`Run`, owned by
`wait.rs`).

Each waiting thread records a wait kind (`wait::Wait`) that determines how an
unblocked signal affects it:
- `Restartable`: interrupted, or restarted if the handler has `SA_RESTART`
  (e.g., `read`, `wait4`, untimed futex wait).
- `Timed`: ends with `EINTR` (e.g., sleeps, polls, timed futex wait).
- `Vfork`: unaffected by signals until the child execs, its thread exits, or its
  process ends.

Syscall entry saves registers in the same `Regs` layout as exception entry, so
fault signals operate directly on the faulting frame and syscalls that must
preserve `rcx`/`r11` (signal entry, `rt_sigreturn`, `execve`) return via
`iretq`. Off-CPU state lives in `arch::Context`. To prevent non-canonical
`sysretq` faults on Intel CPUs, non-canonical user RIPs are clamped to `0` and
user mappings stop one page below 2^47 (`mm::TASK_SIZE_MAX`).

## Scheduling (`sched.rs`)

After every syscall, the running thread continues unless one of six conditions
applies (`sched::after_syscall`). The first three set a single yielded flag
(`Sched.yielded`) and take the yield path:

| Reason | Trigger | Action |
|---|---|---|
| **Yield** | `sched_yield` | Run other queued threads first; if alone, wait up to `YIELD_WAIT` via `sched::idle_until_event` |
| **Idle** | Zero-timeout `poll`, `select`, or `epoll_wait` (and `p` variants) found nothing ready while another thread is queued (`sched::yield_if_others`) | Yield so a spinning poller hands off immediately without burning its slice; a lone poller continues |
| **Handoff** | Woke a futex waiter (`FUTEX_WAKE`, `wait::futex_wake`) | Yield so the woken thread can run even if the waker computes without further syscalls |
| **Block** | Thread is waiting or exited | Switch to next runnable thread, or enter `sched::idle_until_event` |
| **Slice** | 10 ms of virtual time (`SLICE`: 1,000 syscalls or emulated `rdtsc`/`rdtscp` instructions at 10 µs each) elapsed since the last host poll | Poll blocked host channels without waiting (`sched::poll_blocked`), then rotate to the next thread |
| **Signal** | An unblocked signal or alarm is due | Deliver via `signal::deliver` (looping to the next thread if the signal kills the current one) |

Runnable threads other than the current one sit in a FIFO run queue
(`Sched.candidates`), giving round-robin scheduling. Switching to a thread in a
different address space loads its page tables. Stale entries in the run queue
(such as a thread that exited or whose shared signal was already taken) are
skipped.

The 10 ms slice is measured across all threads since the last host-channel poll
and resets after every idle period. Even threads that continuously hand off to
each other (such as `yes | cat`) expire the slice so the VMM can observe
incoming control, branch, or snapshot requests.

Because preemption only occurs at syscalls and emulated `rdtsc`, a thread that
computes in a tight loop without making syscalls keeps the CPU until it calls
into the kernel. Guest timers do not fire mid-loop.

## Process lifecycle

### Creation, futexes, and exec

- **`fork`, `vfork`, `clone`, `clone3`**: `clone3` accepts the standard 88-byte
  struct and supports `CLONE_CLEAR_SIGHAND` (used by `posix_spawn`). Namespaces,
  pidfds, `set_tid`, and `CLONE_INTO_CGROUP` return `EINVAL` and log missing.
  Exiting children always send `SIGCHLD`.
- **TIDs**: Allocated sequentially from `2`, wrapping at `4,194,304`
  (`/proc/sys/kernel/pid_max`) back to `300`, skipping live IDs (`task::new_tid`).
  `CLONE_CHILD_SETTID` writes the TID when the child first runs.
- **Futexes**: Keyed by virtual address within the process, or by inode and
  byte offset in the file when in a shared mapping without
  `FUTEX_PRIVATE_FLAG` (supporting process-shared semaphores). Bitsets are
  treated as match-any; `FUTEX_WAKE_OP` is supported. Exiting threads zero and
  wake their `CLONE_CHILD_CLEARTID` address.
- **`execve`** (`exec.rs`): Validates the executable before replacing the
  process image so errors leave the caller intact. On success, it terminates
  other threads (assigning the PID as the calling thread's TID), closes
  `O_CLOEXEC` file descriptors, and resets FPU state and TLS
  (`task::begin_new_exec`).

### Exit, reaping, and PID 1

An exited process remains a zombie for `wait4` or `waitid` (`P_PID`, `P_ALL`,
`WNOWAIT`) unless its parent ignores `SIGCHLD` (`SIG_IGN` or `SA_NOCLDWAIT`),
in which case it is reaped immediately. Orphaned children are reparented to
PID 1, which receives `SIGCHLD` for each orphan that has already exited.

When PID 1 exits, the VM terminates with its exit code (or `128 + signal`).
PID 1 begins as `picobox-init` ([environments.md](environments.md)): under
`pbox run` it execs the target command directly; in a live environment it stays
alive until the `CONTROL` channel closes, ignoring fatal default signals
(`signal::is_killed_by_default`) and reaping children on `SIGCHLD`.

### Groups, sessions, priority, and ptrace

- **Process groups**: Tracked per process (`setpgid`, `getpgid`, `getpgrp`) and
  targeted by `kill` (broadcasting to `-1` is logged as missing).
- **Sessions**: There is a single session; `setsid` returns the caller's PID.
- **Scheduling priority**: Every process has nice `0` and every thread runs
  `SCHED_NORMAL` at priority `0`; `setpriority` and `sched_setscheduler` succeed
  as no-ops.
- **`ptrace`**: `PTRACE_TRACEME` succeeds as a no-op; tracing another process
  returns `EPERM` and logs missing.

## Credentials (`task.rs`)

Process credentials (`Cred`) store real, effective, and saved UID/GID on the
process (starting as root and copied on `fork`). Supplementary groups are not
tracked: `getgroups` returns none and `setgroups` is a logged no-op.

- Changing IDs (`setresuid` and related calls) allows non-root processes
  (effective UID != 0) to select only IDs they already hold, so dropping
  privileges is irreversible.
- Executing a set-user-ID file sets the effective UID to the file's owner and
  sets `AT_SECURE` in the auxiliary vector when effective and real IDs differ.
  Every `execve` copies effective UID to saved UID. Set-group-ID on exec is not
  implemented (logged as missing).
- Filesystem permissions are not enforced against credentials, except execute
  bits (`faccessat(X_OK)` and `execve`). Credentials are otherwise only visible
  through `getuid`/related syscalls and Unix socket `SO_PEERCRED` (`task::ucred`).

## Signals, faults, and timers (`signal.rs`)

### Signal queues and handlers

`rt_sigaction` manages per-process handlers (copied on `fork`; reset on `execve`
except ignored dispositions, along with the alternate stack). Each handler's
`sa_mask` and the signal itself are blocked during execution (`SA_NODEFER` and
`SA_RESETHAND` are not implemented). `SIGKILL` and `SIGSTOP` cannot be caught
or blocked.

Pending signals live in two places:
- **Process queue** (`ProcessSignals.pending`): signals sent to the process
  (`kill`, child `SIGCHLD`, `alarm`). Any unblocked thread may claim them, and
  they survive individual thread exits and `execve`. If the current thread is ready, belongs
  to that process and does not block the signal, it takes it on syscall return; otherwise `signal::send`
  queues every unblocked thread and the first to run claims
  it. (Because there is only one vCPU, a woken thread claims the signal before
  user code can change its mask; a future multi-vCPU kernel would need mask
  retargeting.)
- **Thread queue** (`ThreadSignals.pending`): thread-directed signals (`tkill`,
  `tgkill`, `SIGPIPE`). Taken before process-pending signals and discarded if
  the thread exits.

Sender metadata (`SI_TKILL` with PID/UID for `tkill`/`tgkill`, `CLD_EXITED` or
`CLD_KILLED` for `SIGCHLD`, `SI_USER` for `kill` and kernel signals) is stored
on the process (`ProcessSignals.thread_from`, `signal::siginfo`).

Ignored signals are dropped when sent unless currently blocked; if unblocked
while still ignored, they are dropped and delivery immediately checks for the
next pending signal. Stop signals (`SIGSTOP`, `SIGTSTP`, `SIGTTIN`, `SIGTTOU`)
with default disposition are ignored and logged as missing.

### Delivery, frames, and syscall interruption

On return from any syscall, an unblocked pending signal with a handler pushes a
standard Linux x86-64 signal frame onto the user stack—or onto the alternate
stack (`sigaltstack`) if `SA_ONSTACK` is set. The frame contains:
1. The signal restorer return address.
2. A `ucontext` with saved registers, previous signal mask, and fault metadata
   (error code, trap number, CR2).
3. A `siginfo` struct.
4. A 64-byte-aligned `xsave` FPU area referenced by `fpstate`.

The handler begins with a clean FPU state (all exceptions masked).
`rt_sigreturn` restores the full register and FPU state from the frame (an
invalid `xrstor` area kills the process with `SIGSEGV`).

`rt_sigsuspend` installs a temporary signal mask. `ppoll`, `pselect6`, and
`epoll_pwait` use it when they block with a mask. A signal handler returns
through `rt_sigreturn` with the saved mask. On normal completion
`poll::found_or_wait` restores the mask. `poll::remasked` restores it on
errors other than `BLOCK` and `EINTR`. `rt_sigtimedwait`
synchronously dequeues a matching pending signal or waits until its deadline
(`EAGAIN`).

When a signal with a handler arrives during a blocking syscall:
1. The syscall performs one final readiness check (so e.g. `wait4` returns an
   exited child even if `SIGCHLD` arrived simultaneously).
2. If still not ready, `Restartable` waits restart automatically when
   `SA_RESTART` is set; `Timed` waits and non-`SA_RESTART` waits return `EINTR`.
   `Vfork` waits are not interrupted.

### Hardware faults

User-mode CPU exceptions are converted into signals (`signal::fault`). If the
process has an unblocked handler, it runs; otherwise the process is terminated
(including PID 1). Unrecognized exceptions panic the kernel. Exception entry
clears the CPU direction flag so kernel memory copies run forward.

| Exception | Signal | `si_code` / notes |
|---|---|---|
| Unmapped page fault (including `PROT_NONE`) | `SIGSEGV` | `SEGV_MAPERR` with faulting address |
| Permission page fault | `SIGSEGV` | `SEGV_ACCERR` with faulting address |
| Shared mapping beyond file ([memory.md](memory.md)) | `SIGBUS` | `BUS_ADRERR` with faulting address |
| General protection fault | `SIGSEGV` | `SI_KERNEL` |
| Breakpoint (`int3`) | `SIGTRAP` | `SI_KERNEL`, RIP after instruction |
| Stack fault (non-canonical RSP) | `SIGBUS` | `SI_KERNEL` |
| Division by zero | `SIGFPE` | Integer divide error |
| Unmasked x87 / SSE FP exception | `SIGFPE` | `FPE_FLTUNK` |
| Single-step (trap flag set) | `SIGTRAP` | `TRAP_TRACE` |
| Undefined instruction (`ud2`, etc.) | `SIGILL` | `ILL_ILLOPN`, logged with `hypercall::missing` |

### Timers

`alarm` and `setitimer(ITIMER_REAL)` set a single one-shot virtual-time deadline
per process, tracked by PID in `time.rs`, that sends `SIGALRM` when reached (recurring intervals are logged as
missing). When all threads are idle, the scheduler jumps virtual time to the
alarm ([time.md](time.md)). CPU-time timers (`ITIMER_VIRTUAL`, `ITIMER_PROF`)
return `EINVAL`; `getitimer` and `timer_create` are not implemented. `pause`
waits until a signal arrives. Interrupted sleeps do not write back remaining
time.
