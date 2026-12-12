//! Scheduling and waiting: where a thread is (`Run`), blocking and waking,
//! choosing the next thread and switching to it, futexes, sleeps, and
//! interval timers (SIGALRM at a process's deadline). One CPU,
//! cooperative: a thread runs until a syscall blocks, it yields, or it has
//! made `SLICE` syscalls.

use crate::arch::Regs;
use crate::proc::{State, TASKS, Thread, current, process, processes};
use crate::time::{self, SEC};
use crate::{BLOCK, Global, Result, frame, mm, net, signal, vmm};
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// The scheduler's own state; the threads themselves are `proc::TASKS`'s.
struct Sched {
    /// The threads that may run, other than the running one, by slot, in
    /// the order they were queued (`enqueue`).
    queue: VecDeque<usize>,
    /// No waiting thread, other than the running one, has a deadline before
    /// this (`None`: none has a deadline), so their deadlines are looked at
    /// only once the clock reaches it (`next_runnable`).
    soonest: Option<u64>,
    /// The waiters, blocked or parked, in lists by a hash of what they wait
    /// on (`bucket`), each in the order they began to wait: Linux's wait
    /// queues, and its futex hash table. A list keeps its room, so waiting
    /// allocates nothing once warm.
    waiters: [VecDeque<Waiter>; BUCKETS],
    /// The last wait's number (`Thread.wait`).
    waits: u64,
    /// Bumped by anything that may unblock a thread (`wake_all`).
    wakes: u64,
    /// The running thread gave the CPU away (sched_yield): others go first.
    yielded: bool,
    /// Syscalls since the running thread was switched to (see `SLICE`).
    syscalls: u32,
    /// Syscalls of the threads switched out since the host channels were
    /// last looked at (`look`).
    unlooked: u32,
    /// The earliest process's alarm (`alarms_changed`).
    next_alarm: Option<u64>,
}

static SCHED: Global<Sched> = Global::new(Sched {
    queue: VecDeque::new(),
    soonest: None,
    waiters: [const { VecDeque::new() }; BUCKETS],
    waits: 0,
    wakes: 0,
    yielded: false,
    syscalls: 0,
    unlooked: 0,
    next_alarm: None,
});

/// Where a thread is: what the scheduler, and whatever wakes a thread,
/// match on.
// No `PartialEq`, tested with `matches!`: a derived one, through `Key`,
// was an out-of-line call at every syscall's end (find +1.5%).
#[derive(Clone, Copy)]
pub(crate) enum Run {
    /// Running, or ready to.
    Ready,
    /// Stopped at a syscall that blocked, which it runs again once `woken`
    /// (by a `wake` of what it waits on, or a switch to it) or once past its
    /// `deadline` (a retried wait keeps its first deadline).
    /// `restartable`: after a handler with SA_RESTART the syscall runs
    /// again, as a read does; a wait for an event or a time (`wait_until`'s)
    /// is not restartable, and ends with EINTR.
    Blocked { woken: bool, deadline: Option<u64>, restartable: bool },
    /// Stopped at a syscall that `unpark` ends, writing its result: a futex
    /// wait, at a wake of its futex; a vfork parent, at its child's exec or
    /// exit. A futex wait also runs again past its deadline (the retry
    /// returns ETIMEDOUT) or for a signal.
    Parked { on: Key, deadline: Option<u64> },
    /// Its slot is free once out of the run queue (`Tasks.threads`).
    Exited,
}

/// What a thread waits on.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
    Futex(FutexKey),
    Vfork {
        child: u32,
    },
    /// An object, by its number (`file::object_ino`), not its address,
    /// which a new object may take while a wait on the freed one is live
    /// (another thread closed it), its wake then rousing that wait: a
    /// pipe's read side, an eventfd, a datagram socket with no channel yet.
    Object(u64),
    /// A pipe's write side, by the pipe's number.
    PipeRoom(u64),
    /// An epoll's set, by its number too: a change of it wakes its waiters,
    /// to look at what they should wait on now (another thread's
    /// epoll_ctl: tokio registers a connection from a worker while its
    /// driver waits); no file's count moves, so EPOLLET entries see no
    /// edge (its new entries report anyway).
    Epoll(u64),
    /// A host channel, by its number.
    Channel(u32),
    /// A file's record locks, by its inode number (fd.rs's `Lock`): an
    /// F_SETLKW waits on it until a lock is let go.
    Locks(u64),
}

/// A thread in a list of `Sched.waiters`, while it waits (blocked or
/// parked) the wait it began then (`Thread.wait`); else it is stale, and
/// goes at the list's next walk (`live`).
struct Waiter {
    slot: usize,
    wait: u64,
    on: Key,
}

/// A futex: in a shared mapping its physical address, the same in every
/// process mapping it (glibc's process-shared semaphores: Python's
/// multiprocessing locks); else, or with FUTEX_PRIVATE_FLAG, its process's.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum FutexKey {
    Shared(u64),
    Private { pid: u32, addr: u64 },
}

impl Thread {
    /// Whether it can run.
    fn runnable(&self) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's;
        // signal::act_on then ends the syscall, EINTR, or restarts it. A
        // wait past its deadline runs again to see it (a futex's ETIMEDOUT,
        // a poll's report of what is ready by now).
        let signal = self.pending & !self.sigmask != 0;
        let past = |deadline: Option<u64>| deadline.is_some_and(|w| w <= time::monotonic());
        match self.run {
            Run::Ready => true,
            Run::Blocked { woken, deadline, .. } => signal || woken || past(deadline),
            Run::Parked { on, deadline } => {
                let interruptible = !matches!(on, Key::Vfork { .. });
                (signal && interruptible) || past(deadline)
            }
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

// Blocking. A syscall that must wait returns BLOCK; `syscall_done` rewinds it
// and marks the thread, and the scheduler runs it again when it may get further.

/// Something happened that may unblock a thread: a process exited, a
/// connection came, a signal was sent; every blocked thread looks again
/// (those waiting on no key are woken only so, or by their deadline).
pub fn wake_all() {
    SCHED.get().wakes += 1;
    for i in 0..TASKS.get().threads.len() {
        rouse(i);
    }
}

/// What `key` names changed (a pipe written, or read where a writer may
/// lack room, an eventfd written, a host channel ready, an epoll's set):
/// the blocked threads waiting on it look again.
pub fn wake(key: Key) {
    SCHED.get().wakes += 1;
    walk(key, u64::MAX, rouse);
}

/// Blocked thread `i` looks again, if not woken already (then queued, or
/// running: `switch`).
fn rouse(i: usize) {
    if let Run::Blocked { woken, .. } = &mut TASKS.get().threads[i].run
        && !*woken
    {
        *woken = true;
        enqueue(i);
    }
}

/// `woken` is called for up to `n` threads waiting on `key`, the first to
/// wait first, each then out of the list: how many. The list's stale
/// waiters go as it is walked.
fn walk(key: Key, n: u64, mut woken: impl FnMut(usize)) -> u64 {
    let mut count = 0;
    SCHED.get().waiters[bucket(key)].retain(|w| {
        let live = live(w);
        let wake = live && w.on == key && count < n;
        if wake {
            woken(w.slot);
            count += 1;
        }
        live && !wake
    });
    count
}

/// Whether `w` is its thread's wait still. Nothing else marks it stale: a
/// thread's number changes only as it waits again, so an ended wait (the
/// syscall done, an unpark, an exit) is told by the thread's `Run`.
fn live(w: &Waiter) -> bool {
    let t = &TASKS.get().threads[w.slot];
    t.wait == w.wait && matches!(t.run, Run::Blocked { .. } | Run::Parked { .. })
}

/// Thread `i` may run now: it joins the run queue's end, unless it is
/// there or running (a switch from it queues it if it can run). Whatever
/// makes another thread runnable calls this: a thread made, a wake, an
/// unpark, a signal sent; the one exception is a deadline passing
/// (`next_runnable`).
pub(crate) fn enqueue(i: usize) {
    let tasks = TASKS.get();
    let t = &mut tasks.threads[i];
    if i != tasks.current && !t.queued {
        t.queued = true;
        SCHED.get().queue.push_back(i);
    }
}

/// A number's hash, of 6 bits (a multiplicative hash's top ones).
fn hash(n: u64) -> u64 {
    n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58
}

/// How many lists the waiters are in (`Sched.waiters`): one of 6 bits'
/// hash.
const BUCKETS: usize = 64;

/// The list of `Sched.waiters` the threads waiting on `key` are in, with
/// those of any other key of the same hash (`walk` matches `key`).
fn bucket(key: Key) -> usize {
    hash(match key {
        Key::Futex(FutexKey::Shared(physical)) => physical,
        Key::Futex(FutexKey::Private { pid, addr }) => addr ^ pid as u64,
        Key::Vfork { child: id } | Key::Channel(id) => id as u64,
        Key::Object(number) | Key::PipeRoom(number) | Key::Epoll(number) => number,
        Key::Locks(ino) => ino,
    }) as usize
}

/// The current syscall's try looks at what `key` names, whatever it finds
/// (as Linux's `->poll` calls `poll_wait` before it tests): its thread, if
/// it blocks, waits for a `wake` of it.
pub fn wait_on(key: Key) {
    current().waits.push(key);
}

/// Thread `slot`, about to wait, joins the list of each key it waits on,
/// a list's stale waiters gone first if it would grow. Out of line: inlined
/// in `syscall_done`, its registers cost every syscall's exit.
#[inline(never)]
fn listen(slot: usize, t: &mut Thread) {
    let sched = SCHED.get();
    sched.waits += 1;
    t.wait = sched.waits;
    let parked = if let Run::Parked { on, .. } = t.run { Some(on) } else { None };
    let channels = t.awaits.iter().map(|a| Key::Channel(a.channel));
    for on in t.waits.iter().copied().chain(channels).chain(parked) {
        let list = &mut sched.waiters[bucket(on)];
        if list.len() == list.capacity() {
            list.retain(live);
        }
        list.push_back(Waiter { slot, wait: t.wait, on });
    }
}

/// A wait (poll's, sigtimedwait's, a sleep's) until `deadline` (none: no
/// limit): `Err(BLOCK)` to wait, `Ok` once it has passed (the thread is
/// runnable then). A retry keeps the first deadline: the callers' come
/// from now, so would be later each time.
pub fn wait_until(deadline: Option<u64>) -> Result<()> {
    let t = current();
    let deadline = t.deadline().or(deadline);
    if deadline.is_some_and(|when| when <= time::monotonic()) {
        return Ok(());
    }
    t.run = Run::Blocked { woken: false, deadline, restartable: false };
    Err(BLOCK)
}

pub fn sched_yield() -> Result<u64> {
    SCHED.get().yielded = true;
    Ok(0)
}

// Scheduling.

/// A thread that never blocks lets the others run after this many
/// syscalls, as Linux would preempt it (tox's output readers spin on a
/// `select` that returns at once). Counted as each ends, so one that
/// yielded at its slice's end and ran on is past it, not at it.
const SLICE: u32 = 1000;

/// After a syscall: its result, or it waits (`Err(BLOCK)`) and runs again
/// later. The thread then goes on, as nearly always, unless an alarm is
/// due, a signal waits that it doesn't block, it can't go on, it yielded,
/// or its slice is up: then `reschedule`, and `signal::deliver` for the
/// thread that runs next.
pub fn syscall_done(regs: &mut Regs, ret: Result<u64>) {
    let (sched, t) = (SCHED.get(), current());
    match ret {
        Err(BLOCK) => {
            regs.rewind_syscall();
            match &mut t.run {
                Run::Blocked { woken, .. } => *woken = false,
                Run::Parked { .. } => {} // until unparked
                run => *run = Run::Blocked { woken: false, deadline: None, restartable: true },
            }
            listen(TASKS.get().current, t);
        }
        _ => {
            // A retry that ended, or one about to wait whose fault was
            // absorbed (`mm::absorbing`).
            if let Run::Blocked { .. } | Run::Parked { .. } = t.run {
                t.run = Run::Ready;
            }
            regs.set_result(ret);
            t.reset_waits();
            sched.syscalls += 1;
        }
    }
    let alarm = sched.next_alarm.is_some_and(|w| w <= time::monotonic());
    let signal = t.pending & !t.sigmask != 0;
    if !matches!(t.run, Run::Ready) || alarm || signal || sched.yielded || sched.syscalls >= SLICE {
        reschedule(regs);
        signal::deliver(regs);
    }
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
    let (tasks, sched) = (TASKS.get(), SCHED.get());
    fire_alarms();
    let wakes_before = sched.wakes;
    let yielded = core::mem::take(&mut sched.yielded);
    // Busy threads never let the CPU idle: the channels awaited (a live
    // environment's next command, a socket's bytes) are looked at every
    // slice's worth of syscalls too, whichever threads made them (a
    // pipeline's ends hand the CPU to each other, neither ending a slice).
    if sched.unlooked + sched.syscalls >= SLICE {
        look(Some(0));
    }
    if current().runnable() && !yielded {
        if sched.syscalls < SLICE {
            return;
        }
        sched.syscalls = 0;
        if let Some(i) = next_runnable() {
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
        if current().runnable() && !(yielded && sched.wakes == wakes_before) {
            break tasks.current;
        }
        if let Some(i) = idle(yielded) {
            break i;
        }
    };
    switch(regs, next);
}

/// The next thread that can run, round robin: the run queue's first that
/// still can (a thread queued may have exited since, or had its signal
/// taken by another), once those past their deadlines have joined it.
fn next_runnable() -> Option<usize> {
    let (tasks, sched) = (TASKS.get(), SCHED.get());
    let now = time::monotonic();
    // The clock reached `Sched.soonest`: the waiting threads past their
    // deadlines join the queue, and the soonest of the rest is found.
    if sched.soonest.is_some_and(|when| when <= now) {
        let past = |i: &usize| tasks.threads[*i].deadline().is_some_and(|when| when <= now);
        (0..tasks.threads.len()).filter(past).for_each(enqueue);
        let deadlines = tasks.threads.iter().filter_map(Thread::deadline);
        sched.soonest = deadlines.filter(|&when| when > now).min();
    }
    while let Some(i) = sched.queue.pop_front() {
        tasks.threads[i].queued = false;
        if tasks.threads[i].runnable() {
            return Some(i);
        }
    }
    None
}

/// How long a thread that yielded, with nothing else to run, waits for the
/// host sockets others await before it goes on, that time passing: as on
/// Linux, where the network's answers come while it spins.
const YIELD_WAIT: u64 = 1_000_000;

/// How long the VM waits idle for the host before it gives its free frames
/// back (`frame::give_back`): giving back splits the host's 2 MiB pages,
/// and the next step pays for it (a 300 MiB toucher after 3 s idle: 275 ms
/// giving back at once, 147 waiting, as with none). 10 s, the least measured
/// allows: a model's turn is seconds (Crab's median 3.34 s), so the next
/// command finds its pages whole, and memory still goes back soonest (the
/// same 34 MB held after it, as measured).
const GIVE_BACK_AFTER: u64 = 10 * SEC;

/// No thread can run: wait for the host channels programs wait on (sockets,
/// stdin), up to the
/// earliest timeout or timer (time passes as long as that took), or else
/// jump to it; then None, to look again. A yielding thread lets
/// `YIELD_WAIT` pass at most (or less, to the soonest deadline), waiting
/// on the channels if any are awaited, and goes on: jumping to the soonest
/// deadline after a look timed out a read whose bytes were real
/// milliseconds away (a resolver's lookup beside uv's spinning threads),
/// and made stress-ng's link stressor, which yields in its loop, one
/// bogo-op under its one-day alarm; waiting to the deadline would stall a
/// yielder that has work. With
/// no timeout, every thread is blocked for good (nothing will wake them):
/// the run ends, as killed, as a harness's timeout would end it (decided,
/// as running out of memory is: the repository's rules).
fn idle(yielded: bool) -> Option<usize> {
    let tasks = TASKS.get();
    let earliest = tasks.threads.iter().filter_map(Thread::deadline).min();
    let soonest = [earliest, SCHED.get().next_alarm].into_iter().flatten().min();
    let left = soonest.map(|when| when.saturating_sub(time::monotonic()));
    let wait = if yielded { Some(left.unwrap_or(YIELD_WAIT).min(YIELD_WAIT)) } else { left };
    if !yielded && wait.is_none_or(|wait| wait > GIVE_BACK_AFTER) && frame::to_give_back() {
        match look(Some(GIVE_BACK_AFTER)) {
            Some(false) => {
                frame::give_back(); // nothing came: then look again
                return None;
            }
            Some(_) => return None, // a channel is ready
            None => {}              // none awaited (no WAIT made)
        }
    }
    let ready = look(wait);
    if ready == Some(true) {
        return None; // a channel is ready
    }
    if yielded {
        // A look waited it out already; else the same time passes here.
        if ready.is_none() {
            time::jump_to(time::monotonic() + wait.unwrap());
        }
        return Some(tasks.current);
    }
    let Some(when) = soonest else {
        crate::log!("every thread is blocked for good: the run ends, killed");
        vmm::exit(128 + SIGKILL as u64)
    };
    time::jump_to(when);
    fire_alarms();
    None
}

/// Wait up to `wait` (none: no limit) for the host channels blocked
/// threads await, waking those ready: whether any was, or None if nothing
/// was awaited (no WAIT made).
fn look(wait: Option<u64>) -> Option<bool> {
    SCHED.get().unlooked = 0;
    let blocked = TASKS.get().threads.iter().filter(|t| matches!(t.run, Run::Blocked { .. }));
    net::wait(wait, blocked.flat_map(|t| t.awaits.iter().copied()))
}

/// Run thread `next`: save the current one's registers, load `next`'s, and
/// its page tables if its space is another.
fn switch(regs: &mut Regs, next: usize) {
    let (tasks, sched) = (TASKS.get(), SCHED.get());
    let mut set_child_tid = 0;
    if next != tasks.current {
        let me = &mut tasks.threads[tasks.current];
        if me.live() {
            me.arch.regs = regs.clone();
            me.arch.save();
        }
        let old =
            if let State::Live { mm, .. } = &me.process.get().state { mm.clone() } else { None };
        let t = &mut tasks.threads[next];
        let State::Live { mm: Some(new), .. } = &t.process.get().state else { unreachable!() };
        if !old.is_some_and(|old| Rc::ptr_eq(&old, new)) {
            new.get().activate();
        }
        // Current from here: a fault writing its memory is in its space.
        let left = core::mem::replace(&mut tasks.current, next);
        sched.unlooked += core::mem::take(&mut sched.syscalls);
        set_child_tid = core::mem::take(&mut t.set_child_tid);
        t.arch.restore();
        *regs = t.arch.regs.clone();
        // Off the CPU, it waits in the run queue if it can run, else for
        // what will queue it; its deadline counts either way, as one that
        // could run when queued may not by its turn (another thread took
        // its signal: `next_runnable` passes it over).
        let me = &tasks.threads[left];
        if me.runnable() {
            enqueue(left);
        }
        if let Some(when) = me.deadline() {
            sched.soonest = Some(sched.soonest.unwrap_or(when).min(when));
        }
    }
    // Switched to at a syscall that blocked: it runs it again.
    if let Run::Blocked { woken, .. } = &mut tasks.threads[next].run {
        *woken = true;
    }
    let tid = tasks.threads[next].tid;
    // After the table's last borrow: a fault writing the program enters it.
    // At a bad address, not written, as on Linux.
    if set_child_tid != 0 {
        mm::write_if_mapped(set_child_tid, &tid);
    }
}

// Futexes and sleeps.

pub(crate) fn futex_key(addr: u64, op: u32) -> FutexKey {
    if op & FUTEX_PRIVATE_FLAG == 0
        && let Some(physical) = mm::shared_phys(addr)
    {
        return FutexKey::Shared(physical);
    }
    FutexKey::Private { pid: process().pid, addr }
}

/// FUTEX_WAIT sleeps until a FUTEX_WAKE on the same futex (`FutexKey`), its
/// timeout, or a signal; FUTEX_WAKE wakes up to `val` of its waiters.
/// A bitset is taken as match-any, which glibc passes.
pub fn futex(addr: u64, op: u64, val: u64, timeout: u64, bitset: u64) -> Result<u64> {
    let op = op as u32;
    let cmd = op & FUTEX_CMD_MASK as u32;
    let bitset = bitset as u32;
    if matches!(cmd, FUTEX_WAIT_BITSET | FUTEX_WAKE_BITSET) && bitset != FUTEX_BITSET_MATCH_ANY {
        crate::missing!("a futex bitset {bitset:#x} (taken as any)");
    }
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            // Run again for a signal it ignores, the wait keeps its first
            // deadline, as Linux keeps its timeout; and over if it ends here
            // (the word changed: a wake must not take it for a waiter).
            let t = current();
            let first = t.deadline();
            t.run = Run::Ready;
            if first.is_some_and(|when| when <= time::monotonic()) {
                return Err(ETIMEDOUT); // its retry, past its deadline
            }
            let word = mm::read_struct::<u32>(addr)?;
            if word != val as u32 {
                return Err(EAGAIN);
            }
            // FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's is a
            // time on the monotonic clock, or with FUTEX_CLOCK_REALTIME on
            // the wall clock.
            let realtime = op & FUTEX_CLOCK_REALTIME != 0;
            let clock = if realtime { CLOCK_REALTIME } else { CLOCK_MONOTONIC };
            let deadline =
                first.or(time::deadline(time::timeout(timeout)?, cmd != FUTEX_WAIT, clock));
            current().run = Run::Parked { on: Key::Futex(futex_key(addr, op)), deadline };
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(futex_key(addr, op), val)),
        _ => Err(crate::unsupported!(ENOSYS, "futex op {cmd}")),
    }
}

/// Wake up to `n` threads waiting on `futex`.
pub(crate) fn futex_wake(futex: FutexKey, n: u64) -> u64 {
    let woken = unpark(Key::Futex(futex), n, Ok(0));
    // The woken go first, as with Linux's wakeup preemption: a waker that
    // computes without syscalls would otherwise starve them (V8's compiler
    // threads).
    SCHED.get().yielded |= woken > 0;
    woken
}

/// Wake up to `n` threads parked on `what`, the first to park first, their
/// syscall returning `ret`: how many. One waiting is never the running
/// thread, as no other runs before it is switched from.
pub(crate) fn unpark(what: Key, n: u64, ret: Result<u64>) -> u64 {
    walk(what, n, |i| {
        let t = &mut TASKS.get().threads[i];
        t.run = Run::Ready;
        t.arch.regs.finish_syscall(ret);
        enqueue(i);
    })
}

/// A thread ends (its process exec'd or ended): its waits are stale.
pub(crate) fn end(t: &mut Thread) {
    t.run = Run::Exited;
}

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    wait_until(time::deadline(Some(time::timespec(req)?), absolute, clock as u32))?;
    Ok(0)
}

// Interval timers: a process's deadline.

/// What is left of the current process's alarm.
fn alarm_left() -> u64 {
    process().alarm.map_or(0, |when| when.saturating_sub(time::monotonic()))
}

fn set_alarm(value: u64) {
    process().alarm = if value == 0 { None } else { Some(time::monotonic().saturating_add(value)) };
    alarms_changed();
}

/// A process's alarm was set or cleared: find the earliest again.
pub(crate) fn alarms_changed() {
    SCHED.get().next_alarm = processes().filter_map(|p| p.alarm).min();
}

/// setitimer(ITIMER_REAL): SIGALRM in virtual time, once (a repeating timer
/// is logged as missing). The timers of CPU time are EINVAL: it isn't
/// counted.
pub fn setitimer(which: u64, new: u64, old: u64) -> Result<u64> {
    if which != ITIMER_REAL as u64 {
        return Err(EINVAL);
    }
    // struct itimerval: the interval, then the value, as timevals.
    let left = alarm_left();
    mm::write_unless_null(old, &[0, 0, left / SEC, left % SEC / 1000])?;
    if new != 0 {
        if time::timeval(new)? != Some(0) {
            crate::missing!("setitimer's interval (fires once)");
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

/// SIGALRM for each alarm due. Only off the exit path's common case,
/// which tests `next_alarm` itself.
fn fire_alarms() {
    let now = time::monotonic();
    for p in processes().filter(|p| p.alarm.is_some_and(|when| when <= now)) {
        p.alarm = None;
        signal::send(p.pid, SIGALRM, None);
        alarms_changed();
    }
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
