//! Scheduling and waiting: where a thread is (`Run`), blocking and waking,
//! choosing the next thread and switching to it, futexes, sleeps, and
//! interval timers (SIGALRM at a process's deadline). One CPU,
//! cooperative: a thread runs until a syscall blocks, it yields, or it has
//! made `SLICE` syscalls.

use super::*;
use crate::time::SEC;

/// Where a thread is: what the scheduler, and whatever wakes a thread,
/// match on.
// A tag of its own: without it the compiler hides the variant in
// Blocked's `since` (40 bytes, not 48), and decoding that in each of the
// scheduler's matches cost fork 0.3% of its guest instructions.
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum Run {
    /// Running, or ready to.
    Ready,
    /// Its frame is at a syscall that blocked, to run again once the event
    /// count has moved past `since` (none: at once, as when switched to or
    /// its deadline passed). A retried wait keeps its first `deadline`.
    /// `restarts`: a handler with SA_RESTART runs it again, as a read; a
    /// wait for an event (`wait_until`'s) ends, EINTR.
    Blocked { since: Option<u64>, deadline: Option<u64>, restarts: bool },
    /// In FUTEX_WAIT: until a FUTEX_WAKE on the futex, its deadline
    /// (ETIMEDOUT), or a signal.
    Futex { futex: Futex, deadline: Option<u64> },
    /// Asleep: until its deadline, or a signal.
    Sleep { deadline: u64 },
    /// Woken from a futex or a sleep: its syscall returns this when it runs
    /// again.
    Woken(Result<u64>),
    /// A vfork parent: waits until this child execs or exits.
    Vfork(u32),
    /// Gone from the table at the next switch.
    Exited,
}

/// A futex: one in a shared mapping is its physical address, the same in
/// every process mapping it (glibc's process-shared semaphores, which
/// Python's multiprocessing locks are); another is its process's address,
/// as is one FUTEX_PRIVATE_FLAG says no other process sees.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Futex {
    Shared(u64),
    Private { pid: u32, addr: u64 },
}

impl Thread {
    /// Whether it can run, `events` being the event count now.
    fn runnable(&self, events: u64) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's;
        // signal::act_on then ends the syscall, EINTR, or restarts it.
        let signal = self.pending & !self.sigmask != 0;
        match self.run {
            Run::Ready | Run::Woken(_) => true,
            Run::Blocked { since, .. } => signal || since.is_none_or(|s| s < events),
            Run::Futex { .. } | Run::Sleep { .. } => signal,
            Run::Vfork(_) | Run::Exited => false,
        }
    }

    /// When its wait ends anyway, in virtual time.
    fn deadline(&self) -> Option<u64> {
        match self.run {
            Run::Blocked { deadline, .. } | Run::Futex { deadline, .. } => deadline,
            Run::Sleep { deadline } => Some(deadline),
            _ => None,
        }
    }
}

// Blocking. A syscall that must wait returns BLOCK; `block` rewinds it and
// marks the thread, and the scheduler runs it again when it may get further.

/// Something happened that may unblock a thread: a pipe was written or
/// closed, a process exited.
pub fn notify() {
    TASKS.get().events += 1;
}

/// The event count: a blocked thread retries once it has moved.
pub fn event_count() -> u64 {
    TASKS.get().events
}

/// The current thread's syscall must wait; it runs again later.
pub fn block(frame: &mut TrapFrame) {
    frame.restart_syscall();
    crate::net::host::syscall_end(cur().tid, true);
    let since = Some(TASKS.get().events);
    match &mut cur().run {
        Run::Blocked { since: s, .. } => *s = since,
        Run::Futex { .. } | Run::Sleep { .. } => {} // until woken
        run => *run = Run::Blocked { since, deadline: None, restarts: true },
    }
}

/// The result for a syscall being retried after its thread was woken.
pub fn woken() -> Option<Result<u64>> {
    let t = cur();
    let Run::Woken(ret) = t.run else { return None };
    t.run = Run::Ready;
    Some(ret)
}

/// The current thread's syscall ended (not to run again).
pub fn syscall_done() {
    let t = cur();
    crate::net::host::syscall_end(t.tid, false);
    if let Run::Blocked { .. } = t.run {
        t.run = Run::Ready;
    }
}

/// A wait (poll's, sigtimedwait's) of at most `timeout` ns (none: no
/// limit): `Err(BLOCK)` to wait, or `Ok` once the deadline has passed (at
/// once for 0), and the caller gives up (`time_out` makes the blocked
/// thread retry once it passes). A retried wait keeps
/// the deadline it got first: recomputing a relative timeout on every retry
/// would push it later each time.
pub fn wait_until(timeout: Option<u64>) -> Result<()> {
    let t = cur();
    let first = t.deadline();
    if timeout == Some(0) || first.is_some_and(|when| when <= time::monotonic()) {
        return Ok(());
    }
    let deadline = first.or(timeout.map(|ns| time::deadline(ns, false, CLOCK_MONOTONIC)));
    wait_as(Run::Blocked { since: None, deadline, restarts: false });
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

/// `t`'s deadline has passed.
fn time_out(t: &mut Thread) {
    match &mut t.run {
        Run::Futex { .. } => t.run = Run::Woken(Err(ETIMEDOUT)),
        Run::Sleep { .. } => t.run = Run::Woken(Ok(0)),
        // A poll: it reports what is ready by now (select also empties its
        // sets), so it runs again, its deadline past.
        Run::Blocked { since, .. } => *since = None,
        _ => {}
    }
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
    fire_timers();
    let now = time::monotonic();
    if tasks.soonest <= now {
        for t in tasks.threads.iter_mut().filter(|t| t.deadline().is_some_and(|w| w <= now)) {
            time_out(t);
        }
        tasks.soonest = tasks.threads.iter().filter_map(Thread::deadline).min().unwrap_or(u64::MAX);
    }
    let events_before = tasks.events;
    let yielded = core::mem::take(&mut tasks.yielded);
    if cur().runnable(events_before) && !yielded {
        tasks.syscalls += 1;
        if tasks.syscalls < SLICE {
            return;
        }
        tasks.syscalls = 0;
        if let Some(i) = next_runnable(events_before) {
            switch(frame, i);
        }
        return;
    }
    let next = loop {
        if let Some(i) = next_runnable(tasks.events) {
            break i;
        }
        // This thread goes on if it can (woken by a ready socket, say), but
        // one that yielded only once something has happened since.
        if cur().runnable(tasks.events) && !(yielded && tasks.events == events_before) {
            break tasks.current;
        }
        if let Some(i) = idle(yielded) {
            break i;
        }
    };
    switch(frame, next);
}

/// The next thread after the current one, round robin, that can run.
fn next_runnable(events: u64) -> Option<usize> {
    let tasks = TASKS.get();
    let n = tasks.threads.len();
    let mut others = (1..n).map(|i| (tasks.current + i) % n);
    others.find(|&i| tasks.threads[i].runnable(events))
}

/// No thread can run: wait for the host sockets programs wait on, up to the
/// earliest timeout (time passes as long as that took), or else jump to
/// that timeout, and return the thread whose wait it ended; or None, to
/// look again. A yielding thread only looks at the sockets (it may be
/// waiting on none) and goes on. With no timeout, every thread is blocked
/// for good (nothing will wake them): the run ends, as killed, as a
/// harness's timeout would end it (decided, as running out of memory is:
/// the repository's rules).
fn idle(yielded: bool) -> Option<usize> {
    let tasks = TASKS.get();
    let threads = tasks.threads.iter().enumerate();
    let earliest = threads.filter_map(|(i, t)| Some((t.deadline()?, i))).min();
    let timer = next_timer();
    let soonest = [earliest.map(|(when, _)| when), timer].into_iter().flatten().min();
    let left = soonest.map(|when| when.saturating_sub(time::monotonic()));
    // A yielding thread may wait on no socket: look, but don't wait.
    let wait = if yielded { Some(0) } else { left };
    let before_wait = tasks.events;
    let blocked = tasks.threads.iter().filter(|t| matches!(t.run, Run::Blocked { .. }));
    let blocked: Vec<u32> = blocked.map(|t| t.tid).collect();
    if net::host::wait(wait, &blocked) && tasks.events != before_wait {
        return None; // a socket is ready
    }
    // A timer first: time jumps to it, and its signal may wake someone.
    if let Some(when) = timer.filter(|&t| earliest.is_none_or(|(w, _)| t <= w)) {
        time::jump_to(when);
        fire_timers();
        return None;
    }
    if let Some((when, i)) = earliest {
        time::jump_to(when);
        time_out(&mut tasks.threads[i]);
        return Some(i);
    }
    if yielded {
        return Some(tasks.current);
    }
    crate::log!("every thread is blocked for good: the run ends, killed");
    vmm::exit(128 + SIGKILL as u64)
}

/// Run thread `next`: save the current one's registers, load `next`'s, and
/// its page tables if its space is another; then drop exited threads from
/// the table (the current one may have been one).
fn switch(frame: &mut TrapFrame, next: usize) {
    let tasks = TASKS.get();
    if next != tasks.current {
        let me = &mut tasks.threads[tasks.current];
        if me.live() {
            me.frame = frame.clone();
            me.fpu.save();
        }
        let old = me.process.get().mm.clone();
        let t = &mut tasks.threads[next];
        let new = t.process.get().mm.as_ref().unwrap();
        if !old.is_some_and(|old| Rc::ptr_eq(&old, new)) {
            new.get().activate();
        }
        // Current from here: a fault writing its memory is in its space.
        tasks.current = next;
        tasks.syscalls = 0;
        if t.set_tid != 0 {
            // At a bad address, not written, as on Linux.
            let _ = user::write_struct(core::mem::take(&mut t.set_tid), &t.tid);
        }
        t.fpu.restore();
        *frame = t.frame.clone();
    }
    // Switched to at a syscall that blocked: it runs it again.
    if let Run::Blocked { since, .. } = &mut tasks.threads[next].run {
        *since = None;
    }
    let tid = tasks.threads[next].tid;
    tasks.threads.retain(Thread::live);
    tasks.current = tasks.threads.iter().position(|t| t.tid == tid).unwrap();
}

// Futexes and sleeps.

pub(super) fn futex_at(addr: u64, op: u32) -> Futex {
    if op & FUTEX_PRIVATE_FLAG == 0
        && let Some(physical) = mm::futex_key(addr)
    {
        return Futex::Shared(physical);
    }
    Futex::Private { pid: process().pid, addr }
}

/// FUTEX_WAIT sleeps until a FUTEX_WAKE on the same futex (`Futex`), its
/// timeout, or a signal; FUTEX_WAKE wakes up to `val` of its waiters.
pub fn futex(addr: u64, op: u64, val: u64, timeout: u64) -> Result<u64> {
    let op = op as u32;
    let cmd = op & FUTEX_CMD_MASK as u32;
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let word = user::read_struct::<u32>(addr)?;
            if word != val as u32 {
                return Err(EAGAIN);
            }
            // FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's is a
            // time on the monotonic clock, or with FUTEX_CLOCK_REALTIME on
            // the wall clock.
            let realtime = op & FUTEX_CLOCK_REALTIME != 0;
            let clock = if realtime { CLOCK_REALTIME } else { CLOCK_MONOTONIC };
            let deadline =
                time::timeout(timeout)?.map(|ns| time::deadline(ns, cmd != FUTEX_WAIT, clock));
            wait_as(Run::Futex { futex: futex_at(addr, op), deadline });
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(futex_at(addr, op), val)),
        _ => Err(crate::unsupported!(ENOSYS, "futex op {cmd}")),
    }
}

/// Wake up to `n` threads waiting on `futex`.
pub(super) fn futex_wake(futex: Futex, n: u64) -> u64 {
    let threads = TASKS.get().threads.iter_mut();
    let waiters = threads.filter(|t| matches!(t.run, Run::Futex { futex: f, .. } if f == futex));
    let mut woken = 0;
    for t in waiters.take(n as usize) {
        t.run = Run::Woken(Ok(0));
        woken += 1;
    }
    // The woken go first, as with Linux's wakeup preemption: a waker that
    // computes without syscalls would otherwise starve them (V8's compiler
    // threads).
    TASKS.get().yielded |= woken > 0;
    woken
}

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    let deadline = time::deadline(time::timespec(req)?, absolute, clock as u32);
    wait_as(Run::Sleep { deadline });
    Err(BLOCK)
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
pub(super) fn alarms_changed() {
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
    user::write_unless_null(old, &[0, 0, left / SEC, left % SEC / 1000])?;
    if new != 0 {
        let [is, ius, vs, vus]: [u64; 4] = user::read_struct(new)?;
        if is != 0 || ius != 0 {
            vmm::missing(format_args!("setitimer's interval (fires once)"));
        }
        arm(vs.saturating_mul(SEC).saturating_add(vus.saturating_mul(1000)));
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

/// Every thread runs under SCHED_NORMAL, at its only priority, 0, and
/// setting them changes nothing (ZeroMQ's threads read them and set them
/// back, through pthread_{get,set}schedparam).
pub fn sched_getparam(param: u64) -> Result<u64> {
    user::write_struct(param, &0i32)?;
    Ok(0)
}

/// One CPU: CPU 0, into a mask of whole longs.
pub fn sched_getaffinity(len: u64, mask: u64) -> Result<u64> {
    if len == 0 || !len.is_multiple_of(8) {
        return Err(EINVAL);
    }
    let len = len.min(8);
    let out = user::bytes_mut(mask, len as usize)?;
    out.fill(0);
    out[0] = 1;
    Ok(out.len() as u64)
}

/// One CPU, on node 0.
pub fn getcpu(cpu: u64, node: u64) -> Result<u64> {
    for p in [cpu, node].into_iter().filter(|&p| p != 0) {
        user::bytes_mut(p, 4)?.fill(0);
    }
    Ok(0)
}
