//! Scheduling and waiting: where a thread is (`Run`), blocking and waking,
//! choosing the next thread and switching to it, futexes, sleeps, and
//! interval timers (SIGALRM at a process's deadline). One CPU,
//! cooperative: a thread runs until a syscall blocks, it yields, or a slice
//! of `SLICE` syscalls is up.
//!
//! Virtual time (the clocks programs read, and the deadlines of waits),
//! the same every run (randomness is pseudo.rs's), is the scheduler's: it
//! advances time when every thread waits. Two numbers make every clock,
//! and both are virtual: time since boot (CLOCK_MONOTONIC), and when the
//! guest booted on the wall clock; CLOCK_REALTIME is their sum. Real time
//! comes in only through responses the journal records.
//!
//! Sections, in order:
//! - Where threads are: `Run`, `Key`, and the scheduler's state.
//! - Blocking and waking: `wait_on`, `wait_until`, `wake`, and the waiters'
//!   lists.
//! - Scheduling: `syscall_done`, `reschedule`, idling, and switching.
//! - Futexes and sleeps.
//! - Interval timers: a process's deadline.
//! - The one CPU.
//! - Clocks, and timeouts and deadlines.

use crate::arch::Regs;
use crate::process::{State, TASKS, Thread, current, process, processes};
use crate::{BLOCK, Global, Result, hypercall, mm, net, paging, signal, user};
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## Where threads are

/// The scheduler's own state; the threads themselves are `process::TASKS`'s.
struct Sched {
    /// No waiting thread, other than the running one, has a deadline before
    /// this (`None`: none has a deadline), so their deadlines are looked at
    /// only once the clock reaches it (`next_runnable`).
    soonest: Option<u64> = None,
    /// The waiters, blocked or parked, in lists by a hash of what they wait
    /// on (`bucket`), each in the order they began to wait: Linux's wait
    /// queues, and its futex hash table. A list keeps its room, so waiting
    /// allocates nothing once warm.
    waiters: [VecDeque<Waiter>; BUCKETS] = [const { VecDeque::new() }; BUCKETS],
    /// The last wait's number (`Thread.wait_id`).
    last_wait: u32 = 0,
    /// Bumped by anything that may unblock a thread (`wake`).
    wakes: u64 = 0,
    /// The running thread gave the CPU away (sched_yield): others go first.
    yielded: bool = false,
    /// Syscalls since the host channels were last looked at (`look`),
    /// whichever threads made them (see `SLICE`).
    syscalls: u32 = 0,
    /// The earliest process's alarm (`alarms_changed`).
    next_alarm: Option<u64> = None,
}

static SCHED: Global<Sched> = Global::new(Sched { .. });

/// The threads that may run, other than the running one, by slot, in the
/// order they were queued (`enqueue`): a static of its own, not `Sched`'s,
/// as a walk of `Sched.waiters` (`walk`) queues the threads it wakes.
static QUEUE: Global<VecDeque<usize>> = Global::new(VecDeque::new());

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
    /// A vfork parent's wait, by its child's pid.
    Vfork(u32),
    /// An object, by its number (`file::object_ino`), not its address,
    /// which a new object may take while a wait on the freed one is live
    /// (another thread closed it), its wake then rousing that wait: a
    /// pipe's read side, an eventfd, a datagram socket with no channel yet,
    /// a listener (a connect wakes it).
    Object(u64),
    /// A pipe's write side, by the pipe's number; a listener's queue's
    /// room, by the listener's (a connect past its backlog waits on it).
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
    /// A process, by its pid: its `wait4` and `waitid` wait for a child's
    /// end (pid 1's also for an end that leaves it orphans), its
    /// `sigtimedwait` for a signal sent it.
    Process(u32),
}

/// A thread's part in the scheduler (`Thread.sched`), but its wait's number
/// and whether it is queued, which are `Thread`'s: their 5 bytes in here
/// would pad it past 1,216 bytes.
#[derive(Default)]
pub(crate) struct ThreadSched {
    /// What its syscall found not ready, host channels and POLL* events:
    /// while it is blocked, what it waits on (`net::wait`). Cleared
    /// (`reset_waits`) as it goes back to the program, so it keeps its
    /// room.
    pub(crate) awaits: alloc::vec::Vec<net::Await>,
    /// What its syscall's try looked at (`wait_on`) but host channels,
    /// whose keys `awaits` gives; cleared with it: while it is blocked,
    /// what else it waits on.
    keys: alloc::vec::Vec<Key>,
}

/// A thread's entry in a list of `Sched.waiters`: live while the thread is
/// still in the wait it was in when listed (blocked or parked, `wait_id`),
/// else stale, and dropped at the list's next walk (`live`).
struct Waiter {
    slot: usize,
    wait_id: u32,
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
    /// What its syscall's try found not ready, forgotten as it goes back to
    /// the program (its syscall ended, or it runs again: the next try finds
    /// anew), not while it waits.
    pub(crate) fn reset_waits(&mut self) {
        self.sched.awaits.clear();
        self.sched.keys.clear();
    }

    /// Whether it can run.
    fn runnable(&self) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's;
        // signal::act_on then ends the syscall, EINTR, or restarts it. A
        // wait past its deadline runs again to see it (a futex's ETIMEDOUT,
        // a poll's report of what is ready by now).
        let signal = self.pending() & !self.signals.mask != 0;
        let past = |deadline: Option<u64>| deadline.is_some_and(|w| w <= monotonic());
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

    /// When its wait ends anyway, in virtual time.
    fn deadline(&self) -> Option<u64> {
        match self.run {
            Run::Blocked { deadline, .. } | Run::Parked { deadline, .. } => deadline,
            _ => None,
        }
    }
}

// ## Blocking and waking
//
// Blocking. A syscall that must wait returns BLOCK; `syscall_done` rewinds it
// and marks the thread, and the scheduler runs it again when it may get further.

/// The current syscall's try looks at what `key` names, whatever it finds
/// (as Linux's `->poll` calls `poll_wait` before it tests): its thread, if
/// it blocks, waits for a `wake` of it.
pub fn wait_on(key: Key) {
    current().sched.keys.push(key);
}

/// A wait (poll's, sigtimedwait's, a sleep's) until `deadline` (none: no
/// limit): `Err(BLOCK)` to wait, `Ok` once it has passed (the thread is
/// runnable then). A retry keeps the first deadline: the callers' come
/// from now, so would be later each time.
pub fn wait_until(deadline: Option<u64>) -> Result<()> {
    let t = current();
    let deadline = t.deadline().or(deadline);
    if deadline.is_some_and(|when| when <= monotonic()) {
        return Ok(());
    }
    t.run = Run::Blocked { woken: false, deadline, restartable: false };
    Err(BLOCK)
}

/// What `key` names changed (a pipe written, or read where a writer may
/// lack room, an eventfd written, a host channel ready, an epoll's set):
/// the blocked threads waiting on it look again.
pub fn wake(key: Key) {
    SCHED.get().wakes += 1;
    walk(key, u64::MAX, rouse);
}

/// Thread `i` may run now: it joins the run queue's end, unless it is
/// there or running (a switch from it queues it if it can run). Whatever
/// makes another thread runnable calls this: a thread made, a wake, an
/// unpark, a signal sent, and a deadline passed, once `next_runnable` sees
/// it.
pub(crate) fn enqueue(i: usize) {
    let tasks = TASKS.get();
    let t = &mut tasks.threads[i];
    if i != tasks.current && !t.queued {
        t.queued = true;
        QUEUE.get().push_back(i);
    }
}

/// Blocked thread `i` looks again, if not woken already (then queued, or
/// running: `switch`); its entry is taken either way (`walk`).
fn rouse(i: usize) -> bool {
    if let Run::Blocked { woken, .. } = &mut TASKS.get().threads[i].run
        && !*woken
    {
        *woken = true;
        enqueue(i);
    }
    true
}

/// `woken` is called for up to `n` threads waiting on `key`, the first to
/// wait first, each then out of the list: how many it took (it says
/// whether it did). The list's stale waiters go as it is walked.
fn walk(key: Key, n: u64, mut woken: impl FnMut(usize) -> bool) -> u64 {
    let mut count = 0;
    SCHED.get().waiters[bucket(key)].retain(|w| {
        let live = live(&TASKS.get().threads, w);
        let wake = live && w.on == key && count < n;
        if wake && woken(w.slot) {
            count += 1;
        }
        live && !wake
    });
    count
}

/// Whether `w` is its thread's wait still. Nothing else marks it stale: a
/// thread's number changes only as it waits again, so an ended wait (the
/// syscall done, an unpark, an exit) is told by the thread's `Run`.
fn live(threads: &[Thread], w: &Waiter) -> bool {
    let t = &threads[w.slot];
    t.wait_id == w.wait_id && matches!(t.run, Run::Blocked { .. } | Run::Parked { .. })
}

/// The list of `Sched.waiters` the threads waiting on `key` are in, with
/// those of any other key of the same hash (`walk` matches `key`).
fn bucket(key: Key) -> usize {
    let n = match key {
        Key::Futex(FutexKey::Shared(physical)) => physical,
        Key::Futex(FutexKey::Private { pid, addr }) => addr ^ pid as u64,
        Key::Vfork(id) | Key::Channel(id) | Key::Process(id) => id as u64,
        Key::Object(n) | Key::PipeRoom(n) | Key::Epoll(n) | Key::Locks(n) => n,
    };
    // Its hash: a multiplicative hash's top bits, as many as BUCKETS needs.
    (n.wrapping_mul(crate::pseudo::GOLDEN) >> (64 - BUCKETS.ilog2())) as usize
}

/// How many lists the waiters are in (`Sched.waiters`), a power of two:
/// `bucket` takes as many of the hash's bits (8). Measured, 16 to 256
/// (the measurements' tuning constants).
const BUCKETS: usize = 256;

/// Thread `slot`, about to wait, joins the list of each key it waits on,
/// a list's stale waiters gone first if it would grow. Out of line: inlined
/// in `syscall_done`, its registers cost every syscall's exit. It takes
/// no `Global`: it works on its caller's `SCHED` and threads.
#[inline(never)]
fn enlist(sched: &mut Sched, threads: &mut [Thread], slot: usize) {
    sched.last_wait = sched.last_wait.wrapping_add(1);
    threads[slot].wait_id = sched.last_wait;
    let t = &threads[slot];
    let parked = if let Run::Parked { on, .. } = t.run { Some(on) } else { None };
    let channels = t.sched.awaits.iter().map(|a| Key::Channel(a.channel));
    for on in t.sched.keys.iter().copied().chain(channels).chain(parked) {
        let list = &mut sched.waiters[bucket(on)];
        if list.len() == list.capacity() {
            list.retain(|w| live(threads, w));
        }
        list.push_back(Waiter { slot, wait_id: t.wait_id, on });
    }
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
    let sched = SCHED.get();
    let t = match ret {
        Err(BLOCK) => {
            regs.rewind_syscall();
            let tasks = TASKS.get();
            let slot = tasks.current;
            match &mut tasks.threads[slot].run {
                Run::Blocked { woken, .. } => *woken = false,
                Run::Parked { .. } => {} // until unparked
                run => *run = Run::Blocked { woken: false, deadline: None, restartable: true },
            }
            enlist(sched, &mut tasks.threads, slot);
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
            sched.syscalls += 1;
            t
        }
    };
    let alarm = sched.next_alarm.is_some_and(|w| w <= monotonic());
    let signal = t.pending() & !t.signals.mask != 0;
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
    // Busy threads never let the CPU idle: at a slice's end the channels
    // awaited (a live environment's next command, a socket's bytes) are
    // looked at, whichever threads made its syscalls (a pipeline's ends
    // hand the CPU to each other), and the next thread runs.
    let slice_up = sched.syscalls >= SLICE;
    if slice_up {
        look(Some(0));
    }
    if current().runnable() && !yielded {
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
        if current().runnable() && !(yielded && sched.wakes == wakes_before) {
            break tasks.current;
        }
        if idle(yielded) {
            break tasks.current;
        }
    };
    switch(regs, next);
}

pub fn sched_yield() -> Result<u64> {
    SCHED.get().yielded = true;
    Ok(0)
}

/// The next thread that can run, round robin: the run queue's first that
/// still can (a thread queued may have exited since, or had its signal
/// taken by another), once those past their deadlines have joined it.
fn next_runnable() -> Option<usize> {
    let sched = SCHED.get();
    let now = monotonic();
    // The clock reached `Sched.soonest`: the waiting threads past their
    // deadlines join the queue, and the soonest of the rest is found. Each
    // thread is looked at afresh, as `enqueue` takes the table.
    if sched.soonest.is_some_and(|when| when <= now) {
        for i in 0..TASKS.get().threads.len() {
            if TASKS.get().threads[i].deadline().is_some_and(|when| when <= now) {
                enqueue(i);
            }
        }
        let tasks = TASKS.get();
        let deadlines = tasks.threads.iter().filter_map(Thread::deadline);
        sched.soonest = deadlines.filter(|&when| when > now).min();
    }
    let tasks = TASKS.get();
    while let Some(i) = QUEUE.get().pop_front() {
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
/// again (the host may respond early for memory back, `net::wait`). A
/// yielding thread lets `YIELD_WAIT` pass at most (or less, to the soonest
/// deadline), waiting on the channels if any are awaited, and goes on unless
/// one is ready: a jump to the deadline would time out a read whose bytes
/// are real milliseconds away, and a wait to it stall a yielder that has
/// work (processes.md). With no timeout, every thread is blocked for good
/// (nothing will wake them): the run ends, as killed, as a harness's timeout
/// would end it (decided, as running out of memory is).
fn idle(yielded: bool) -> bool {
    let deadlines = TASKS.get().threads.iter().filter_map(Thread::deadline);
    let soonest = deadlines.chain(SCHED.get().next_alarm).min();
    let left = soonest.map(|when| when.saturating_sub(monotonic()));
    if yielded {
        let wait = left.map_or(YIELD_WAIT, |left| left.min(YIELD_WAIT));
        match look(Some(wait)) {
            Some(true) => return false, // a channel is ready, or memory went back
            Some(false) => {}           // the look waited it out
            None => jump_to(monotonic() + wait), // nothing awaited: the time passes here
        }
        return true;
    }
    if look(left) == Some(true) {
        return false; // a channel is ready, or memory went back
    }
    let Some(when) = soonest else {
        log!("every thread is blocked for good: the run ends, killed");
        hypercall::exit(128 + SIGKILL as u64)
    };
    jump_to(when);
    fire_alarms();
    false
}

/// Wait up to `wait` (none: no limit) for the host channels blocked
/// threads await, waking those ready: whether any was, or None if nothing
/// was awaited (no POLL made).
fn look(wait: Option<u64>) -> Option<bool> {
    SCHED.get().syscalls = 0;
    let blocked = TASKS.get().threads.iter().filter(|t| matches!(t.run, Run::Blocked { .. }));
    net::wait(wait, blocked.flat_map(|t| t.sched.awaits.iter().copied()))
}

/// Run thread `next`: save the current one's registers, load `next`'s, and
/// its page tables if its space is another.
fn switch(regs: &mut Regs, next: usize) {
    let (tasks, sched) = (TASKS.get(), SCHED.get());
    // Switched to at a syscall that blocked: it runs it again.
    if let Run::Blocked { woken, .. } = &mut tasks.threads[next].run {
        *woken = true;
    }
    if next == tasks.current {
        return;
    }
    let me = &mut tasks.threads[tasks.current];
    if me.live() {
        me.arch.regs = regs.clone();
        me.arch.save_fpu();
    }
    let old = if let State::Live { mm, .. } = &me.process.get().state { mm.clone() } else { None };
    let t = &mut tasks.threads[next];
    let State::Live { mm: Some(new), .. } = &t.process.get().state else { unreachable!() };
    if !old.is_some_and(|old| Rc::ptr_eq(&old, new)) {
        paging::activate(new.get().pml4);
    }
    // Current from here: a fault writing its memory is in its space.
    let left = core::mem::replace(&mut tasks.current, next);
    let set_child_tid = core::mem::take(&mut t.set_child_tid);
    let tid = t.tid;
    t.arch.restore_fpu_and_bases();
    *regs = t.arch.regs.clone();
    // Off the CPU, it waits in the run queue if it can run, else for what
    // will queue it; its deadline counts either way, as one that could run
    // when queued may not by its turn (another thread took its signal:
    // `next_runnable` passes it over).
    let me = &tasks.threads[left];
    if me.runnable() {
        enqueue(left);
    }
    if let Some(when) = me.deadline() {
        sched.soonest = Some(sched.soonest.unwrap_or(when).min(when));
    }
    // After the table's last borrow: a fault writing the program enters it.
    // At a bad address, not written, as on Linux.
    if set_child_tid != 0 {
        user::write_if_mapped(set_child_tid, &tid);
    }
}

// ## Futexes and sleeps

/// FUTEX_WAIT sleeps until a FUTEX_WAKE on the same futex (`FutexKey`), its
/// timeout, or a signal; FUTEX_WAKE wakes up to `val` of its waiters.
/// A bitset is taken as match-any, which glibc passes.
pub fn futex(addr: u64, op: u64, val: u64, utime: u64, bitset: u64) -> Result<u64> {
    let op = op as u32;
    let cmd = op & FUTEX_CMD_MASK as u32;
    let bitset = bitset as u32;
    if matches!(cmd, FUTEX_WAIT_BITSET | FUTEX_WAKE_BITSET) && bitset != FUTEX_BITSET_MATCH_ANY {
        missing!("a futex bitset {bitset:#x} (taken as any)");
    }
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            // Run again for a signal it ignores, the wait keeps its first
            // deadline, as Linux keeps its timeout; and over if it ends here
            // (the word changed: a wake must not take it for a waiter).
            let t = current();
            let first = t.deadline();
            t.run = Run::Ready;
            if first.is_some_and(|when| when <= monotonic()) {
                return Err(ETIMEDOUT); // its retry, past its deadline
            }
            let word = user::read_struct::<u32>(addr)?;
            if word != val as u32 {
                return Err(EAGAIN);
            }
            // FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's is a
            // time on the monotonic clock, or with FUTEX_CLOCK_REALTIME on
            // the wall clock.
            let realtime = op & FUTEX_CLOCK_REALTIME != 0;
            let clock = if realtime { CLOCK_REALTIME } else { CLOCK_MONOTONIC };
            let deadline = first.or(deadline(timeout(utime)?, cmd != FUTEX_WAIT, clock));
            t.run = Run::Parked { on: Key::Futex(futex_key(addr, op)), deadline };
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(futex_key(addr, op), val)),
        _ => Err(missing!(ENOSYS, "futex op {cmd}")),
    }
}

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    wait_until(deadline(Some(timespec(req)?), absolute, clock as u32))?;
    Ok(0)
}

pub(crate) fn futex_key(addr: u64, op: u32) -> FutexKey {
    if op & FUTEX_PRIVATE_FLAG == 0
        && let Some(physical) = mm::shared_phys(addr)
    {
        return FutexKey::Shared(physical);
    }
    FutexKey::Private { pid: process().pid, addr }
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
        // An entry whose number matches after `Thread.wait_id` wrapped may be
        // an older wait's: only a thread parked on `what` is its waiter.
        if !matches!(t.run, Run::Parked { on, .. } if on == what) {
            return false;
        }
        t.run = Run::Ready;
        t.arch.regs.finish_syscall(ret);
        enqueue(i);
        true
    })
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
        if timeval(new)? != Some(0) {
            missing!("setitimer's interval (fires once)");
        }
        set_alarm(timeval(new + size_of::<timeval>() as u64)?.unwrap());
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
    process().alarm = if value == 0 { None } else { Some(monotonic().saturating_add(value)) };
    alarms_changed();
}

/// What is left of the current process's alarm.
fn alarm_left() -> u64 {
    process().alarm.map_or(0, |when| when.saturating_sub(monotonic()))
}

/// A process's alarm was set or cleared: find the earliest again.
fn alarms_changed() {
    SCHED.get().next_alarm = processes().filter_map(|p| p.alarm).min();
}

/// SIGALRM for each alarm due. Only off the exit path's common case,
/// which tests `next_alarm` itself.
fn fire_alarms() {
    let now = monotonic();
    for p in processes().filter(|p| p.alarm.is_some_and(|when| when <= now)) {
        p.alarm = None;
        signal::send(p.pid, SIGALRM, None);
        alarms_changed();
    }
}

// ## The one CPU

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

// ## Clocks

pub const SEC: u64 = 1_000_000_000;

/// The two numbers every clock is made of, in ns, and rdtsc's noise.
#[repr(C)] // `monotonic` first: the host's trace reads it (kernook/src/profile.rs)
struct Clock {
    /// Time since boot: it advances 1 µs per read, so loops waiting for
    /// time to pass still finish, and jumps to the end of a sleep or
    /// timeout when every thread waits (sched.rs): waits take no real time.
    monotonic: u64 = 0,
    /// When the guest booted, since 1970: at first the boot block's (the
    /// image's creation), then moved on, never back, by the host's time in
    /// each response that brings something from outside (a POLL's, a
    /// READ's of stdin or a connection; less time since boot), so that
    /// what comes from outside (certificates, signed package lists) is not
    /// from the future. Only those responses bring real time in, and they
    /// are journaled: runs stay reproducible.
    boot_time: u64 = 0,
    /// rdtsc's noise's state (`pseudo::xorshift`'s), apart from the
    /// random generator's, so that how often a program reads rdtsc doesn't
    /// change what getrandom gives.
    noise: u64 = crate::pseudo::GOLDEN,
}

static CLOCK: Global<Clock> = Global::new(Clock { .. });

pub fn init_clock(boot_time: u64) {
    CLOCK.get().boot_time = boot_time;
}

pub fn clock_gettime(clock: u64, ts: u64) -> Result<u64> {
    let ns = read_clock() + offset(clock as u32);
    user::write_struct(ts, &[ns / SEC, ns % SEC])?;
    Ok(0)
}

/// No vDSO, so glibc asks the kernel.
pub fn gettimeofday(tv: u64) -> Result<u64> {
    let us = realtime_ns() as u64 / 1000;
    user::write_unless_null(tv, &[us / 1_000_000, us % 1_000_000])?;
    Ok(0)
}

/// No vDSO, so glibc's time() asks the kernel too.
pub fn time(t: u64) -> Result<u64> {
    let secs = realtime_ns() as u64 / SEC;
    user::write_unless_null(t, &secs)?;
    Ok(secs)
}

/// Every clock reads to the nanosecond. (asyncio fires every timer due
/// within the resolution: a wrong one fires every timeout at once.)
pub fn clock_getres(res: u64) -> Result<u64> {
    user::write_unless_null(res, &timespec { tv_sec: 0, tv_nsec: 1 })?;
    Ok(0)
}

/// A response from outside came at `host_ns` (ns since 1970): the boot
/// time moves on so that the wall clock reads it now, if behind.
pub fn catch_up_boot_time(host_ns: u64) {
    let Clock { monotonic, boot_time, .. } = CLOCK.get();
    *boot_time = (*boot_time).max(host_ns.saturating_sub(*monotonic));
}

/// Time since boot now, without advancing it.
pub fn monotonic() -> u64 {
    CLOCK.get().monotonic
}

/// Time passes to `when` (a timeout ending while every thread waits).
pub fn jump_to(when: u64) {
    let now = &mut CLOCK.get().monotonic;
    *now = (*now).max(when);
}

/// A clock read: time since boot, advanced by the read's 1 µs first.
pub fn read_clock() -> u64 {
    CLOCK.get().monotonic += 1000;
    CLOCK.get().monotonic
}

/// What rdtsc reads: virtual time plus under 1 µs of seeded noise (so it
/// still only rises). A real TSC's steps vary, and aws-lc's jitter entropy
/// (hf_xet's TLS, with no RDRAND) aborts on a timer whose steps don't.
pub fn tsc() -> u64 {
    read_clock() + crate::pseudo::xorshift(&mut CLOCK.get().noise) % 1000
}

/// The wall clock (CLOCK_REALTIME) now, in ns since 1970 (a file's times).
pub fn realtime_ns() -> i64 {
    (read_clock() + CLOCK.get().boot_time) as i64
}

/// What `clock` adds to time since boot: the wall clock's offset, or 0.
fn offset(clock: u32) -> u64 {
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => CLOCK.get().boot_time,
        _ => 0,
    }
}

// ## Timeouts and deadlines

/// A timespec at `addr`, in nanoseconds (`nanos`).
pub fn timespec(addr: u64) -> Result<u64> {
    let t: timespec = user::read_struct(addr)?;
    if t.tv_nsec >= SEC as i64 {
        return Err(EINVAL);
    }
    nanos(t.tv_sec, t.tv_nsec)
}

/// `secs` and `ns` in nanoseconds, at most u64's (`sleep infinity` asks
/// for i64::MAX seconds); EINVAL if either is negative, as on Linux.
fn nanos(secs: i64, ns: i64) -> Result<u64> {
    if secs < 0 || ns < 0 {
        return Err(EINVAL);
    }
    Ok((secs as u64).saturating_mul(SEC).saturating_add(ns as u64))
}

/// A timeout in ms, negative for none (poll's, epoll_wait's), in ns.
pub fn timeout_ms(ms: u64) -> Option<u64> {
    let ms = ms as i32;
    (ms >= 0).then(|| ms as u64 * 1_000_000)
}

/// A timeout's timespec at `addr`, or none (NULL: wait for good).
pub fn timeout(addr: u64) -> Result<Option<u64>> {
    (addr != 0).then(|| timespec(addr)).transpose()
}

/// select's timeval (seconds, microseconds) at `addr`, in nanoseconds, or
/// none (NULL: wait for good).
pub fn timeval(addr: u64) -> Result<Option<u64>> {
    // Microseconds past a second are seconds, as on Linux.
    let ns = |t: timeval| nanos(t.tv_sec, t.tv_usec.saturating_mul(1000));
    (addr != 0).then(|| user::read_struct(addr).and_then(ns)).transpose()
}

/// A deadline from here on never comes (292 years of virtual time): a
/// wait for it has none, so time never jumps there.
const NEVER: u64 = u64::MAX / 2;

/// When a wait for `ns` ends, in time since boot: `ns` from now, or with
/// `absolute` the time `ns` on `clock` (the wall clock, or else time since
/// boot); none if there is no `ns` (no limit) or it is `NEVER`.
pub fn deadline(ns: Option<u64>, absolute: bool, clock: u32) -> Option<u64> {
    let when =
        if absolute { ns?.saturating_sub(offset(clock)) } else { monotonic().saturating_add(ns?) };
    (when < NEVER).then_some(when)
}
