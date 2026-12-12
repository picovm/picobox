//! Scheduling: the run queue, choosing the next thread and switching to
//! it, sleeps, and interval timers (SIGALRM at a process's deadline). What
//! a thread waits on, and the wakes that make it runnable, are wait.rs's.
//! One CPU, cooperative: a thread runs until a syscall blocks, it yields,
//! or a slice of `SLICE` syscalls is up. Virtual time (time.rs) is the
//! scheduler's: it advances time when every thread waits.
//!
//! Sections, in order:
//! - Where threads are: the scheduler's state, and whether a thread can
//!   run; the run queue (`make_runnable`) and a signal's ends of waits.
//! - Scheduling: `syscall_done`, `reschedule`, idling, and switching.
//! - Sleeps.
//! - Interval timers: a process's deadline.
//! - The one CPU.

use crate::arch::Regs;
use crate::process::{State, TASKS, Thread, current, process, processes};
use crate::time::{self, SEC};
use crate::wait::{self, BLOCK, Key, Run, wait_until};
use crate::{OneCpu, Result, Unchecked, hypercall, net, paging, signal, user};
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use core::cell::Cell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## Where threads are

/// The scheduler's own state; the threads themselves are `process::TASKS`'s.
/// Its scalars are `Cell`s and its lists `Unchecked`s of their own, so no
/// `&mut Sched` exists to be held across a call that takes it again.
struct Sched {
    /// No waiting thread, other than the running one, has a deadline before
    /// this (`None`: none has a deadline), so their deadlines are looked at
    /// only once the clock reaches it (`next_runnable`).
    soonest: Cell<Option<u64>> = Cell::new(None),
    /// The threads that may run, other than the running one, by slot, in
    /// the order they were queued (`make_runnable`, the only way in): a
    /// walk of `waiters` (`wake_waiters`) queues the threads it wakes.
    queue: Unchecked<VecDeque<usize>> = Unchecked::new(VecDeque::new()),
    /// The running thread gave the CPU away, others to go first: set by
    /// sched_yield, by a zero-timeout poll's `yield_to_others`, and by a
    /// `Wake::Handoff` that woke someone (processes.md's table of the
    /// reasons a thread switches).
    gave_way: Cell<bool> = Cell::new(false),
    /// Syscalls since the host channels were last looked at (`poll_blocked`),
    /// whichever threads made them (see `SLICE`).
    syscalls: Cell<u32> = Cell::new(0),
    /// The earliest process's alarm (`alarms_changed`).
    next_alarm: Cell<Option<u64>> = Cell::new(None),
}

static SCHED: OneCpu<Sched> = OneCpu(Sched { .. });

impl Thread {
    /// Whether it can run.
    fn runnable(&self) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's;
        // signal::act_on then ends the syscall, EINTR, or restarts it. A
        // wait past its deadline runs again to see it (a futex's ETIMEDOUT,
        // a poll's report of what is ready by now).
        let signal = self.pending() & !self.signals.mask != 0;
        let past = |deadline: Option<u64>| deadline.is_some_and(|w| w <= time::monotonic());
        match self.run {
            Run::Ready => true,
            Run::Blocked { woken, deadline, .. } => signal || woken || past(deadline),
            Run::Parked { on, deadline } => {
                let interruptible = !matches!(on, Key::Vfork(_));
                (signal && interruptible) || past(deadline)
            }
            Run::Exited => false,
        }
    }

    /// Just switched to at a syscall that blocked, and woken: it runs
    /// again first, before a signal (`signal::deliver`).
    pub(crate) fn retries(&self) -> bool {
        matches!(self.run, Run::Blocked { woken: true, .. })
    }
}

/// Thread `i` may run now, the only way into the run queue: it joins its
/// end, unless it is there or running (a switch from it queues it if it
/// can run). Whatever makes another thread runnable calls this: a thread
/// made, a wake, an unpark, a signal sent, and a deadline passed, once
/// `next_runnable` sees it.
pub(crate) fn make_runnable(i: usize) {
    let tasks = TASKS.get();
    let t = &mut tasks.threads[i];
    if i != tasks.current.get() && !t.queued {
        t.queued = true;
        SCHED.queue.get().push_back(i);
    }
}

/// A signal was sent that the threads `open` names don't block. The
/// current thread, running and open, takes it before its mask can change,
/// as Linux's prefers it. Else each open one is queued, its wait ending
/// (`Thread::runnable`); the first to run takes it and the rest are passed
/// over (`next_runnable`), so one that blocks it again first (its ppoll's
/// mask back) leaves it to another, with no retarget at a mask change as
/// Linux's.
pub(crate) fn interrupt(open: impl Fn(&Thread) -> bool) {
    let tasks = TASKS.get();
    let me = &tasks.threads[tasks.current.get()];
    if open(me) && matches!(me.run, Run::Ready) {
        return;
    }
    // Each thread looked at afresh, as `make_runnable` takes the table.
    for i in 0..TASKS.get().threads.len() {
        if open(&TASKS.get().threads[i]) {
            make_runnable(i);
        }
    }
}

/// Thread `t`'s wait, if it waits, ends for a signal's handler: true if
/// its syscall then fails, EINTR, rather than running again, which only a
/// `restart` (SA_RESTART) of a restartable wait does: a futex wait without
/// a timeout (one with would start it again), not a wait for an event or
/// a time (`wait_until`'s: a poll, a wait for a signal, a sleep).
pub(crate) fn end_for_signal(t: &mut Thread, restart: bool) -> bool {
    let restartable = match t.run {
        Run::Blocked { restartable, .. } => restartable,
        Run::Parked { deadline, .. } => deadline.is_none(),
        Run::Ready | Run::Exited => return false,
    };
    t.run = Run::Ready;
    !(restart && restartable)
}

// ## Scheduling

/// A slice: this many syscalls since the last look at the host channels,
/// of whichever threads, and a thread that never blocks lets the others
/// run, as Linux would preempt it (tox's output readers spin on a
/// `select` that returns at once). Counted as each ends, so one that
/// yielded at its slice's end and ran on is past it, not at it.
const SLICE: u32 = 1000;

/// How long a thread that yielded, with nothing else to run, waits for the
/// host sockets others await before it goes on, that time passing: as on
/// Linux, where the network's answers come while it spins.
const YIELD_WAIT: u64 = 1_000_000;

/// After a syscall: its result, or it waits (`Err(BLOCK)`) and runs again
/// later. The thread then goes on, as nearly always, unless an alarm is
/// due, a signal waits that it doesn't block, it can't go on, it yielded,
/// or its slice is up: then `reschedule`, and `signal::deliver` for the
/// thread that runs next.
pub fn syscall_done(regs: &mut Regs, ret: Result<u64>) {
    let t = match ret {
        Err(BLOCK) => {
            regs.rewind_syscall();
            let tasks = TASKS.get();
            let slot = tasks.current.get();
            match &mut tasks.threads[slot].run {
                Run::Blocked { woken, .. } => *woken = false,
                Run::Parked { .. } => {} // until unparked
                run => *run = Run::Blocked { woken: false, deadline: None, restartable: true },
            }
            wait::enlist(&mut tasks.threads, slot);
            current() // taken again, after `enlist`'s use of the table
        }
        _ => {
            let t = current();
            // A retry that ended, or one about to wait whose fault was
            // absorbed (`user::absorbing`).
            if let Run::Blocked { .. } | Run::Parked { .. } = t.run {
                t.run = Run::Ready;
            }
            regs.set_result(ret);
            t.reset_waits();
            SCHED.syscalls.update(|n| n + 1);
            t
        }
    };
    if !matches!(t.run, Run::Ready) || SCHED.gave_way.get() || switch_due(t) {
        reschedule(regs);
        signal::deliver(regs);
    }
}

/// An emulated rdtsc or rdtscp (main.rs's `handle_exception`'s): it
/// moved time, as a syscall does, so it counts toward the slice, and a
/// switch due then is taken as after a syscall. Whatever moves virtual
/// time goes through the slice: a thread spinning on rdtsc for another (a
/// timing loop) lets it run.
pub fn rdtsc_done(regs: &mut Regs) {
    SCHED.syscalls.update(|n| n + 1);
    if switch_due(current()) {
        reschedule(regs);
        signal::deliver(regs);
    }
}

/// Whether thread `t`, going on, is to switch out: an alarm due, a signal
/// waiting that it doesn't block, or its slice up.
#[inline(always)]
fn switch_due(t: &Thread) -> bool {
    let alarm = SCHED.next_alarm.get().is_some_and(|w| w <= time::monotonic());
    let signal = t.pending() & !t.signals.mask != 0;
    alarm || signal || SCHED.syscalls.get() >= SLICE
}

/// If the current thread can't go on (or yielded), switch to the next one
/// that can, round robin; if none can, wait (`idle`) until one can. A
/// thread that yielded with nothing else runnable waits like this too, so
/// spinning on sched_yield lets a sleeper wake. Out of line (it has two
/// callers), so the exit path's common case needs none of its frame:
/// inlined there, the frame cost every syscall 16 instructions. Never
/// inlined, not left to LLVM: the trace (host's trace.rs) probes its first
/// instruction to see each switch, and an inlined copy has none.
#[inline(never)]
pub fn reschedule(regs: &mut Regs) {
    fire_alarms();
    let wakes_before = wait::wakes();
    let gave_way = SCHED.gave_way.take();
    let slice_up = SCHED.syscalls.get() >= SLICE;
    // Busy threads never let the CPU idle: at a slice's end the channels
    // awaited (a live environment's next command, a socket's bytes) are
    // looked at, whichever threads made its syscalls (a pipeline's ends
    // hand the CPU to each other), and the next thread runs.
    if slice_up {
        poll_blocked(Some(0));
    }
    if current().runnable() && !gave_way {
        if slice_up && let Some(i) = next_runnable() {
            switch(regs, i);
        }
        return;
    }
    let next = loop {
        if let Some(i) = next_runnable() {
            break i;
        }
        // This thread goes on if it can (woken by a ready socket, say), but
        // one that yielded only once something has happened since.
        if current().runnable() && !(gave_way && wait::wakes() == wakes_before) {
            break TASKS.get().current.get();
        }
        if idle(gave_way) {
            break TASKS.get().current.get();
        }
    };
    switch(regs, next);
}

/// The running thread's wake gave the CPU to those it woke
/// (`Wake::Handoff`).
pub(crate) fn hand_off() {
    SCHED.gave_way.set(true);
}

pub fn sched_yield() -> Result<u64> {
    SCHED.gave_way.set(true);
    Ok(0)
}

/// Yield if another thread may run; a lone yielder would wait in `idle`.
pub fn yield_to_others() {
    if !SCHED.queue.get().is_empty() {
        SCHED.gave_way.set(true);
    }
}

/// The next thread that can run, round robin: the run queue's first that
/// still can (a thread queued may have exited since, or had its signal
/// taken by another), once those past their deadlines have joined it.
fn next_runnable() -> Option<usize> {
    let now = time::monotonic();
    // The clock reached `Sched.soonest`: the waiting threads past their
    // deadlines join the queue, and the soonest of the rest is found. Each
    // thread is looked at afresh, as `make_runnable` takes the table.
    if SCHED.soonest.get().is_some_and(|when| when <= now) {
        for i in 0..TASKS.get().threads.len() {
            if TASKS.get().threads[i].deadline().is_some_and(|when| when <= now) {
                make_runnable(i);
            }
        }
        let tasks = TASKS.get();
        let deadlines = tasks.threads.iter().filter_map(Thread::deadline);
        SCHED.soonest.set(deadlines.filter(|&when| when > now).min());
    }
    let tasks = TASKS.get();
    while let Some(i) = SCHED.queue.get().pop_front() {
        tasks.threads[i].queued = false;
        if tasks.threads[i].runnable() {
            return Some(i);
        }
    }
    None
}

/// No thread can run: wait for the host channels programs wait on (sockets,
/// stdin), up to the earliest timeout or timer (time passes as long as that
/// took), or else jump to it. True when the yielder goes on, false to look
/// again (a channel ready, or memory given back: `net::poll_host`). A
/// yielding thread lets `YIELD_WAIT` pass at most (or less, to the soonest
/// deadline), waiting on the channels if any are awaited, and goes on unless
/// one is ready: a jump to the deadline would time out a read whose bytes
/// are real milliseconds away, and a wait to it stall a yielder that has
/// work (processes.md). With no timeout, every thread is blocked for good
/// (nothing will wake them): the run ends, as killed, as a harness's timeout
/// would end it (by design, as running out of memory ends it).
fn idle(gave_way: bool) -> bool {
    let deadlines = TASKS.get().threads.iter().filter_map(Thread::deadline);
    let soonest = deadlines.chain(SCHED.next_alarm.get()).min();
    let left = soonest.map(|when| when.saturating_sub(time::monotonic()));
    if gave_way {
        let wait = left.map_or(YIELD_WAIT, |left| left.min(YIELD_WAIT));
        match poll_blocked(Some(wait)) {
            net::Waited::Ready => return false,
            net::Waited::TimedOut => {}
            // Nothing awaited: the time passes here.
            net::Waited::NothingAwaited => time::jump_to(time::monotonic() + wait),
        }
        return true;
    }
    if let net::Waited::Ready = poll_blocked(left) {
        return false;
    }
    let Some(when) = soonest else {
        log!("every thread is blocked for good: the run ends, killed");
        hypercall::exit(128 + SIGKILL as u64)
    };
    time::jump_to(when);
    fire_alarms();
    false
}

/// Wait up to `wait` (none: no limit) for the host channels blocked
/// threads await, waking those ready (`net::poll_host`).
fn poll_blocked(wait: Option<u64>) -> net::Waited {
    SCHED.syscalls.set(0);
    let blocked = TASKS.get().threads.iter().filter(|t| matches!(t.run, Run::Blocked { .. }));
    net::poll_host(wait, blocked.flat_map(|t| t.waits.awaits.iter().copied()))
}

/// Run thread `next`: save the current one's registers, load `next`'s, and
/// its page tables if its space is another.
fn switch(regs: &mut Regs, next: usize) {
    let tasks = TASKS.get();
    // Switched to at a syscall that blocked: it runs it again.
    if let Run::Blocked { woken, .. } = &mut tasks.threads[next].run {
        *woken = true;
    }
    if next == tasks.current.get() {
        return;
    }
    let me = &mut tasks.threads[tasks.current.get()];
    if me.is_live() {
        me.context.regs = regs.clone();
        me.context.save_fpu();
    }
    let old = if let State::Live { mm, .. } = &me.process.get().state { mm.clone() } else { None };
    let t = &mut tasks.threads[next];
    let State::Live { mm: Some(new), .. } = &t.process.get().state else { unreachable!() };
    if !old.is_some_and(|old| Rc::ptr_eq(&old, new)) {
        paging::activate(new.get().pml4);
    }
    // Current from here: a fault writing its memory is in its space.
    let left = tasks.current.replace(next);
    let set_child_tid = core::mem::take(&mut t.set_child_tid);
    let tid = t.tid;
    t.context.restore_fpu_and_bases();
    *regs = t.context.regs.clone();
    // Off the CPU, it waits in the run queue if it can run, else for what
    // will queue it; its deadline counts either way, as one that could run
    // when queued may not by its turn (another thread took its signal:
    // `next_runnable` passes it over).
    let me = &tasks.threads[left];
    if let Some(when) = me.deadline() {
        let soonest = SCHED.soonest.get().map_or(when, |soonest| soonest.min(when));
        SCHED.soonest.set(Some(soonest));
    }
    if me.runnable() {
        make_runnable(left); // last: it takes the table
    }
    // After the table's last borrow: a fault writing the program enters it.
    // At a bad address, not written, as on Linux.
    if set_child_tid != 0 {
        user::write_if_mapped(set_child_tid, &tid);
    }
}

// ## Sleeps

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    wait_until(time::deadline(Some(time::timespec(req)?), absolute, clock as u32))?;
    Ok(0)
}

// ## Interval timers: a process's deadline

/// setitimer(ITIMER_REAL): SIGALRM in virtual time, once (a repeating timer
/// is logged as missing). The timers of CPU time are EINVAL: it isn't
/// counted.
pub fn setitimer(which: u64, new: u64, old: u64) -> Result<u64> {
    if which != ITIMER_REAL as u64 {
        return Err(EINVAL);
    }
    // struct itimerval: the interval, then the value, as timevals.
    let left = alarm_left();
    user::write_unless_null(old, &[0, 0, left / SEC, left % SEC / 1000])?;
    if new != 0 {
        if time::timeval(new)? != Some(0) {
            missing!("setitimer's interval (fires once)");
        }
        set_alarm(time::timeval(new + size_of::<timeval>() as u64)?.unwrap());
    }
    Ok(0)
}

/// alarm: the seconds left of the timer before, rounded up.
pub fn alarm(secs: u64) -> Result<u64> {
    let left = alarm_left();
    set_alarm(secs as u32 as u64 * SEC);
    Ok(left.div_ceil(SEC))
}

pub(crate) fn set_alarm(value: u64) {
    // One past `time::deadline`'s NEVER is none: a wait that jumped the clock
    // to it would run time off its end.
    process().alarm = time::deadline((value != 0).then_some(value), false, CLOCK_MONOTONIC);
    alarms_changed();
}

/// What is left of the current process's alarm.
fn alarm_left() -> u64 {
    process().alarm.map_or(0, |when| when.saturating_sub(time::monotonic()))
}

/// A process's alarm was set or cleared: find the earliest again.
fn alarms_changed() {
    SCHED.next_alarm.set(processes().filter_map(|p| p.alarm).min());
}

/// SIGALRM for each alarm due. Only off the exit path's common case,
/// which tests `next_alarm` itself.
fn fire_alarms() {
    let now = time::monotonic();
    // Found afresh after each: `signal::send` takes the table, so the
    // search's iterator, though it lives to the body's end, is not used
    // again.
    while let Some(p) = processes().find(|p| p.alarm.is_some_and(|when| when <= now)) {
        p.alarm = None;
        signal::send(p.pid, SIGALRM, None, 0);
        alarms_changed();
    }
}

// ## The one CPU

/// One CPU: CPU 0, into a mask of whole longs.
pub fn sched_getaffinity(len: u64, mask: u64) -> Result<u64> {
    if len == 0 || !len.is_multiple_of(8) {
        return Err(EINVAL);
    }
    let out = user::bytes_mut(mask, len.min(8) as usize)?;
    out.fill(0);
    out[0] = 1;
    Ok(out.len() as u64)
}

/// Every thread runs under SCHED_NORMAL, at its only priority, 0, and
/// setting them changes nothing (ZeroMQ's threads read them and set them
/// back, through pthread_{get,set}schedparam).
pub fn sched_getparam(param: u64) -> Result<u64> {
    user::write_struct(param, &0i32)?;
    Ok(0)
}

/// One CPU, on node 0.
pub fn getcpu(cpu: u64, node: u64) -> Result<u64> {
    user::write_unless_null(cpu, &0u32)?;
    user::write_unless_null(node, &0u32)?;
    Ok(0)
}
