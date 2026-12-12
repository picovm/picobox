//! Scheduling and waiting: where a thread is (`Run`), blocking and waking,
//! choosing the next thread and switching to it, futexes, sleeps, and
//! interval timers (SIGALRM at a process's deadline). One CPU,
//! cooperative: a thread runs until a syscall blocks, it yields, or it has
//! made `SLICE` syscalls.

use crate::arch::TrapFrame;
use crate::proc::{State, TASKS, Thread, cur, process, processes};
use crate::time::{self, SEC};
use crate::{BLOCK, Global, Result, mm, outbound, signal, vmm};
use alloc::rc::Rc;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// Where a thread is: what the scheduler, and whatever wakes a thread,
/// match on.
// A tag of its own: without it the compiler hides the variant in a
// field's spare values (32 bytes, not 40), and decoding that in each of
// the scheduler's matches cost fork 0.3% of its guest instructions.
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(crate) enum Run {
    /// Running, or ready to.
    Ready,
    /// Its frame is at a syscall that blocked, to run again once `woken`:
    /// by a `notify_key` of what it waits on, a switch to it, or its
    /// deadline passing. A retried wait keeps its first `deadline`.
    /// `restarts`: a handler with SA_RESTART runs it again, as a read; a
    /// wait for an event or a time (`wait_until`'s) ends, EINTR.
    Blocked { woken: bool, deadline: Option<u64>, restarts: bool },
    /// Its frame at a syscall woken only by `unpark`, which writes its
    /// result: a futex wait's by a wake of it, its deadline (ETIMEDOUT), or
    /// a signal; a vfork parent's by its child's exec or exit.
    Parked { on: On, deadline: Option<u64> },
    /// Gone from the table at the next switch.
    Exited,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum On {
    Futex(Key),
    Vfork { child: u32 },
}

/// A futex: in a shared mapping its physical address, the same in every
/// process mapping it (glibc's process-shared semaphores: Python's
/// multiprocessing locks); else, or with FUTEX_PRIVATE_FLAG, its process's.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
    Shared(u64),
    Private { pid: u32, addr: u64 },
}

impl Thread {
    /// Whether it can run.
    fn runnable(&self) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's;
        // signal::act_on then ends the syscall, EINTR, or restarts it.
        let signal = self.pending & !self.sigmask != 0;
        match self.run {
            Run::Ready => true,
            Run::Blocked { woken, .. } => signal || woken,
            Run::Parked { on, .. } => signal && !matches!(on, On::Vfork { .. }),
            Run::Exited => false,
        }
    }

    /// When its wait ends anyway, in virtual time.
    fn deadline(&self) -> Option<u64> {
        match self.run {
            Run::Blocked { deadline, .. } | Run::Parked { deadline, .. } => deadline,
            _ => None,
        }
    }
}

// Blocking. A syscall that must wait returns BLOCK; `block` rewinds it and
// marks the thread, and the scheduler runs it again when it may get further.

/// Something happened that may unblock a thread: a process exited, a
/// connection came; every blocked thread looks again.
pub fn notify() {
    notify_key(u64::MAX);
}

/// The objects of `keys` changed (a pipe written or read, an eventfd
/// written, a host channel ready): the blocked threads waiting on one of
/// them look again (those that said nothing of what they wait on wait on
/// every key: `block`).
pub fn notify_key(keys: u64) {
    let tasks = TASKS.get();
    tasks.events += 1;
    for t in tasks.threads.iter_mut().filter(|t| t.waits & keys != 0) {
        if let Run::Blocked { woken, .. } = &mut t.run {
            *woken = true;
        }
    }
}

/// An object's bit in a thread's wake mask (`Thread::waits`), from its
/// identity (a pipe's or an eventfd's address, a host channel's number):
/// one of 63, both sides calling this; the 64th is `TIME_ONLY`'s.
pub fn key(identity: usize) -> u64 {
    1 << (((identity as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) % 63)
}

/// No object's key: a wait with a deadline that found nothing not ready (a
/// sleep) wakes only at it, for a signal, or for a `notify`.
const TIME_ONLY: u64 = 1 << 63;

/// The current syscall found the object of `key` not ready: its thread, if
/// it blocks, waits for a `notify_key` of it.
pub fn waits_on(key: u64) {
    cur().waits |= key;
}

/// The event count, moved by every `notify_key`: whether anything
/// happened (a yield's, an epoll edge's).
pub fn event_count() -> u64 {
    TASKS.get().events
}

/// The current thread's syscall must wait; it runs again later.
pub fn block(frame: &mut TrapFrame) {
    frame.restart_syscall();
    let t = cur();
    // It found nothing it names not ready (a wait4, an accept, a pause):
    // any change may be its.
    t.waits = if t.waits == 0 { u64::MAX } else { t.waits };
    match &mut t.run {
        Run::Blocked { woken, .. } => *woken = false,
        Run::Parked { .. } => {} // until unparked
        run => *run = Run::Blocked { woken: false, deadline: None, restarts: true },
    }
}

/// The current thread's syscall ended (not to run again).
pub fn syscall_done() {
    let t = cur();
    if let Run::Blocked { .. } = t.run {
        t.run = Run::Ready;
    }
}

/// A wait (poll's, sigtimedwait's, a sleep's) until `deadline` (none: no
/// limit): `Err(BLOCK)` to wait, `Ok` once it has passed (`expire`
/// retries the thread then). A retry keeps the first deadline: the
/// callers' come from now, so would be later each time.
pub fn wait_until(deadline: Option<u64>) -> Result<()> {
    let t = cur();
    let deadline = t.deadline().or(deadline);
    if deadline.is_some_and(|when| when <= time::monotonic()) {
        return Ok(());
    }
    if deadline.is_some() && t.waits == 0 {
        t.waits = TIME_ONLY;
    }
    wait_as(Run::Blocked { woken: false, deadline, restarts: false });
    Err(BLOCK)
}

/// The current thread waits as `run` says: every wait with a deadline
/// starts here, so `reschedule` knows the soonest.
fn wait_as(run: Run) {
    let t = cur();
    t.run = run;
    let soonest = &mut TASKS.get().soonest;
    *soonest = t.deadline().map_or(*soonest, |when| when.min(*soonest));
}

pub fn sched_yield() -> Result<u64> {
    TASKS.get().yielded = true;
    Ok(0)
}

// Scheduling.

/// A thread that never blocks lets the others run after this many
/// syscalls, as Linux would preempt it (tox's output readers spin on a
/// `select` that returns at once).
const SLICE: u32 = 1000;

/// After a syscall: if the current thread can't go on (or yielded), switch
/// to the next one that can, round robin; if none can, wait (`idle`) until
/// one can. A thread that yielded with nothing else runnable waits like
/// this too, so spinning on sched_yield lets a sleeper wake.
pub fn reschedule(frame: &mut TrapFrame) {
    let tasks = TASKS.get();
    expire(frame);
    let events_before = tasks.events;
    let yielded = core::mem::take(&mut tasks.yielded);
    if cur().runnable() && !yielded {
        tasks.syscalls += 1;
        if tasks.syscalls < SLICE {
            return;
        }
        tasks.syscalls = 0;
        if let Some(i) = next_runnable() {
            switch(frame, i);
        }
        return;
    }
    let next = loop {
        if let Some(i) = next_runnable() {
            break i;
        }
        // This thread goes on if it can (woken by a ready socket, say), but
        // one that yielded only once something has happened since.
        if cur().runnable() && !(yielded && tasks.events == events_before) {
            break tasks.current;
        }
        if let Some(i) = idle(yielded, frame) {
            break i;
        }
    };
    switch(frame, next);
}

/// Time has passed (a syscall's clock reads, or a jump): SIGALRM for each
/// timer due, and each wait past its deadline ends (`frame`: the running
/// thread's registers).
// Inlined: a call on every syscall cost find +0.98% of its guest
// instructions (13 a syscall), as one codegen unit.
#[inline(always)]
fn expire(frame: &mut TrapFrame) {
    let tasks = TASKS.get();
    fire_timers();
    let now = time::monotonic();
    if tasks.soonest <= now {
        if cfg!(debug_assertions) {
            *SCANNED.get() += tasks.threads.len() as u64;
        }
        let current = tasks.current;
        for (i, t) in tasks.threads.iter_mut().enumerate() {
            match &mut t.run {
                // A futex wait ends, ETIMEDOUT in its registers (`frame`'s,
                // if it is the running thread).
                Run::Parked { deadline: Some(when), .. } if *when <= now => {
                    t.run = Run::Ready;
                    let regs = if i == current { &mut *frame } else { &mut t.frame };
                    regs.finish_syscall(Err(ETIMEDOUT));
                }
                // A `wait_until`'s runs again, its deadline past (a poll
                // reports what is ready by now, select also emptying its sets).
                Run::Blocked { woken, deadline: Some(when), .. } if *when <= now => *woken = true,
                _ => {}
            }
        }
        // Not the deadlines passed, which those waits keep until they run
        // again (to see they passed): each syscall would look again.
        let later = tasks.threads.iter().filter_map(Thread::deadline).filter(|&w| w > now);
        tasks.soonest = later.min().unwrap_or(u64::MAX);
    }
}

/// The threads `reschedule` has looked at for a passed deadline, counted
/// in debug builds only (0 in release), for the trace: once a deadline
/// passes, they are looked at once, not again until the next.
pub static SCANNED: Global<u64> = Global::new(0);

/// The next thread after the current one, round robin, that can run.
fn next_runnable() -> Option<usize> {
    let tasks = TASKS.get();
    let n = tasks.threads.len();
    let mut others = (1..n).map(|i| (tasks.current + i) % n);
    others.find(|&i| tasks.threads[i].runnable())
}

/// How long a thread that yielded, with nothing else to run, waits for the
/// host sockets others await before it goes on, that time passing: as on
/// Linux, where the network's answers come while it spins.
const YIELD_WAIT: u64 = 1_000_000;

/// No thread can run: wait for the host sockets programs wait on, up to the
/// earliest timeout or timer (time passes as long as that took), or else
/// jump to it and `expire`; then None, to look again. A yielding thread
/// waits on them `YIELD_WAIT` at most and goes on, time jumping only if
/// none is awaited (it may be waiting on none): jumping to the soonest
/// deadline after a look timed out a read whose bytes were real
/// milliseconds away (a resolver's lookup beside uv's spinning threads),
/// and waiting to the deadline would stall a yielder that has work. With
/// no timeout, every thread is blocked for good (nothing will wake them):
/// the run ends, as killed, as a harness's timeout would end it (decided,
/// as running out of memory is: the repository's rules).
fn idle(yielded: bool, frame: &mut TrapFrame) -> Option<usize> {
    let tasks = TASKS.get();
    let earliest = tasks.threads.iter().filter_map(Thread::deadline).min();
    let soonest = [earliest, next_timer()].into_iter().flatten().min();
    let left = soonest.map(|when| when.saturating_sub(time::monotonic()));
    let wait = if yielded { Some(left.unwrap_or(YIELD_WAIT).min(YIELD_WAIT)) } else { left };
    let blocked = tasks.threads.iter().filter(|t| matches!(t.run, Run::Blocked { .. }));
    let awaited = blocked.flat_map(|t| t.awaits.iter().copied());
    let Some(ready) = outbound::wait(wait, awaited) else { return jump(yielded, soonest, frame) };
    if ready != 0 {
        notify_key(ready);
        return None; // a socket is ready
    }
    if yielded {
        return Some(tasks.current);
    }
    jump(yielded, soonest, frame)
}

/// Nothing came (or nothing was awaited): time jumps to the soonest
/// deadline, or a yielder goes on, or every thread is blocked for good.
fn jump(yielded: bool, soonest: Option<u64>, frame: &mut TrapFrame) -> Option<usize> {
    if let Some(when) = soonest {
        time::jump_to(when);
        expire(frame);
        return None;
    }
    if yielded {
        return Some(TASKS.get().current);
    }
    crate::log!("every thread is blocked for good: the run ends, killed");
    vmm::exit(128 + SIGKILL as u64)
}

/// Run thread `next`: save the current one's registers, load `next`'s, and
/// its page tables if its space is another; then drop exited threads from
/// the table (the current one may have been one).
fn switch(frame: &mut TrapFrame, next: usize) {
    let tasks = TASKS.get();
    let mut set_tid = 0;
    if next != tasks.current {
        let me = &mut tasks.threads[tasks.current];
        if me.live() {
            me.frame = frame.clone();
            me.fpu.save();
        }
        let old =
            if let State::Live { mm, .. } = &me.process.get().state { mm.clone() } else { None };
        let t = &mut tasks.threads[next];
        let State::Live { mm: Some(new), .. } = &t.process.get().state else { unreachable!() };
        if !old.is_some_and(|old| Rc::ptr_eq(&old, new)) {
            new.get().activate();
        }
        // Current from here: a fault writing its memory is in its space.
        tasks.current = next;
        tasks.syscalls = 0;
        set_tid = core::mem::take(&mut t.set_tid);
        t.fpu.restore();
        *frame = t.frame.clone();
    }
    // Switched to at a syscall that blocked: it runs it again.
    if let Run::Blocked { woken, .. } = &mut tasks.threads[next].run {
        *woken = true;
    }
    let tid = tasks.threads[next].tid;
    tasks.threads.retain(Thread::live);
    tasks.current = tasks.threads.iter().position(|t| t.tid == tid).unwrap();
    // After the table's last borrow: a fault writing the program enters it.
    // At a bad address, not written, as on Linux.
    if set_tid != 0 {
        let _ = mm::write_struct(set_tid, &tid);
    }
}

// Futexes and sleeps.

pub(crate) fn futex_at(addr: u64, op: u32) -> Key {
    if op & FUTEX_PRIVATE_FLAG == 0
        && let Some(physical) = mm::futex_key(addr)
    {
        return Key::Shared(physical);
    }
    Key::Private { pid: process().pid, addr }
}

/// FUTEX_WAIT sleeps until a FUTEX_WAKE on the same futex (`Key`), its
/// timeout, or a signal; FUTEX_WAKE wakes up to `val` of its waiters.
pub fn futex(addr: u64, op: u64, val: u64, timeout: u64) -> Result<u64> {
    let op = op as u32;
    let cmd = op & FUTEX_CMD_MASK as u32;
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            // Run again for a signal it ignores, the wait keeps its first
            // deadline, as Linux keeps its timeout; and over if it ends here
            // (the word changed: a wake must not take it for a waiter).
            let t = cur();
            let first = t.deadline();
            t.run = Run::Ready;
            let word = mm::read_struct::<u32>(addr)?;
            if word != val as u32 {
                return Err(EAGAIN);
            }
            // FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's is a
            // time on the monotonic clock, or with FUTEX_CLOCK_REALTIME on
            // the wall clock.
            let realtime = op & FUTEX_CLOCK_REALTIME != 0;
            let clock = if realtime { CLOCK_REALTIME } else { CLOCK_MONOTONIC };
            let timeout = time::timeout(timeout)?;
            let deadline = first
                .or_else(|| timeout.and_then(|ns| time::deadline(ns, cmd != FUTEX_WAIT, clock)));
            wait_as(Run::Parked { on: On::Futex(futex_at(addr, op)), deadline });
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(futex_at(addr, op), val)),
        _ => Err(crate::unsupported!(ENOSYS, "futex op {cmd}")),
    }
}

/// Wake up to `n` threads waiting on `futex`.
pub(crate) fn futex_wake(futex: Key, n: u64) -> u64 {
    let woken = unpark(On::Futex(futex), n, Ok(0));
    // The woken go first, as with Linux's wakeup preemption: a waker that
    // computes without syscalls would otherwise starve them (V8's compiler
    // threads).
    TASKS.get().yielded |= woken > 0;
    woken
}

/// Wake up to `n` threads parked on `what`, their syscall returning `ret`
/// (a parked thread is never the running one): how many.
pub(crate) fn unpark(what: On, n: u64, ret: Result<u64>) -> u64 {
    let threads = TASKS.get().threads.iter_mut();
    let parked = threads.filter(|t| matches!(t.run, Run::Parked { on, .. } if on == what));
    let mut woken = 0;
    for t in parked.take(n as usize) {
        t.run = Run::Ready;
        t.frame.finish_syscall(ret);
        woken += 1;
    }
    woken
}

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    wait_until(time::deadline(time::timespec(req)?, absolute, clock as u32))?;
    Ok(0)
}

// Interval timers: a process's deadline.

/// What is left of the current process's timer.
fn timer() -> u64 {
    process().alarm.map_or(0, |when| when.saturating_sub(time::monotonic()))
}

fn arm(value: u64) {
    process().alarm = if value == 0 { None } else { Some(time::monotonic().saturating_add(value)) };
    alarms_changed();
}

/// A process's alarm was set or cleared: find the earliest again.
pub(crate) fn alarms_changed() {
    TASKS.get().alarm = processes().filter_map(|p| p.alarm).min();
}

/// setitimer(ITIMER_REAL): SIGALRM in virtual time, once (a repeating timer
/// is logged as missing). The timers of CPU time are EINVAL: it isn't
/// counted.
pub fn setitimer(which: u64, new: u64, old: u64) -> Result<u64> {
    if which != ITIMER_REAL as u64 {
        return Err(EINVAL);
    }
    // struct itimerval: the interval, then the value, as timevals.
    let left = timer();
    mm::write_unless_null(old, &[0, 0, left / SEC, left % SEC / 1000])?;
    if new != 0 {
        if time::timeval(new)? != Some(0) {
            crate::missing!("setitimer's interval (fires once)");
        }
        arm(time::timeval(new + size_of::<timeval>() as u64)?.unwrap());
    }
    Ok(0)
}

/// alarm: the seconds left of the timer before, rounded up.
pub fn alarm(secs: u64) -> Result<u64> {
    let left = timer();
    arm(secs as u32 as u64 * SEC);
    Ok(left.div_ceil(SEC))
}

/// SIGALRM for each timer due.
fn fire_timers() {
    let now = time::monotonic();
    if next_timer().is_none_or(|when| when > now) {
        return; // on every syscall: mostly no timer at all
    }
    for p in processes().filter(|p| p.alarm.is_some_and(|when| when <= now)) {
        p.alarm = None;
        signal::send(p.pid, SIGALRM, None);
    }
    alarms_changed();
}

/// When the next timer fires.
fn next_timer() -> Option<u64> {
    TASKS.get().alarm
}

// The one CPU.

/// Every thread runs under SCHED_NORMAL, at its only priority, 0, and
/// setting them changes nothing (ZeroMQ's threads read them and set them
/// back, through pthread_{get,set}schedparam).
pub fn sched_getparam(param: u64) -> Result<u64> {
    mm::write_struct(param, &0i32)?;
    Ok(0)
}

/// One CPU: CPU 0, into a mask of whole longs.
pub fn sched_getaffinity(len: u64, mask: u64) -> Result<u64> {
    if len == 0 || !len.is_multiple_of(8) {
        return Err(EINVAL);
    }
    let len = len.min(8);
    let out = mm::bytes_mut(mask, len as usize)?;
    out.fill(0);
    out[0] = 1;
    Ok(out.len() as u64)
}

/// One CPU, on node 0.
pub fn getcpu(cpu: u64, node: u64) -> Result<u64> {
    for p in [cpu, node].into_iter().filter(|&p| p != 0) {
        mm::bytes_mut(p, 4)?.fill(0);
    }
    Ok(0)
}
