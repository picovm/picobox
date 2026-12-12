//! Scheduling and waiting: where a thread is (`Run`), blocking and waking,
//! choosing the next thread and switching to it, futexes, sleeps, and
//! interval timers (SIGALRM at a process's deadline). One CPU,
//! cooperative: a thread runs until a syscall blocks, it yields, or a slice
//! of `SLICE` syscalls is up. Virtual time (time.rs) is the scheduler's: it
//! advances time when every thread waits.
//!
//! Sections, in order:
//! - Where threads are: `Run`, `Key`, and the scheduler's state.
//! - Blocking and waking: `BLOCK`, `would_block`, `wait_on`, `wait_until`,
//!   `wake`, and the waiters' lists.
//! - Scheduling: `syscall_done`, `reschedule`, idling, and switching.
//! - Futexes and sleeps.
//! - Interval timers: a process's deadline.
//! - The one CPU.

use crate::arch::Regs;
use crate::process::{State, TASKS, Thread, current, process, processes};
use crate::time::{self, GOLDEN, SEC};
use crate::{OneCpu, Result, Unchecked, hypercall, mm, net, paging, signal, user};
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
    /// The waiters, blocked or parked, in lists by a hash of what they wait
    /// on (`bucket`), each in the order they began to wait: Linux's wait
    /// queues, and its futex hash table. A list keeps its room, so waiting
    /// allocates nothing once warm.
    waiters: Unchecked<[VecDeque<Waiter>; BUCKETS]> =
        Unchecked::new([const { VecDeque::new() }; BUCKETS]),
    /// The threads that may run, other than the running one, by slot, in
    /// the order they were queued (`make_runnable`, the only way in): a
    /// walk of `waiters` (`wake_waiters`) queues the threads it wakes.
    queue: Unchecked<VecDeque<usize>> = Unchecked::new(VecDeque::new()),
    /// The last wait's number (`Thread.wait_id`).
    last_wait: Cell<u32> = Cell::new(0),
    /// Bumped by anything that may unblock a thread (`wake`).
    wakes: Cell<u64> = Cell::new(0),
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
    /// An object, by its number (`fs::new_ino`), not its address,
    /// which a new object may take while a wait on the freed one is live
    /// (another thread closed it), its wake then rousing that wait: a
    /// pipe's read side, an eventfd, a datagram socket with no channel yet,
    /// a listener (a connect wakes it). An epoll's set too: a change of it
    /// wakes its waiters, to look at what they should wait on now (another
    /// thread's epoll_ctl: tokio registers a connection from a worker while
    /// its driver waits); no file's count moves, so EPOLLET entries see no
    /// edge (its new entries report anyway). And a file's record locks, by
    /// its inode number (fd.rs's `Lock`), which F_SETLKW waits on until a
    /// lock is let go: one counter numbers files and objects, so no two meet.
    Object(u64),
    /// A pipe's write side, by the pipe's number; a listener's queue's
    /// room, by the listener's (a connect past its backlog waits on it).
    PipeRoom(u64),
    /// A host channel, by its number.
    Channel(u32),
    /// A process, by its pid: its `wait4` and `waitid` wait for a child's
    /// end (pid 1's also for an end that leaves it orphans), its
    /// `sigtimedwait` for a signal sent it.
    Process(u32),
}

/// What a thread waits on (`Thread.waits`), but its wait's number
/// and whether it is queued, which are `Thread`'s: their 5 bytes in here
/// would pad it past 1,216 bytes.
pub(crate) struct Waits {
    /// What its syscall found not ready, host channels and POLL* events:
    /// while it is blocked, what it waits on (`net::poll_host`). Cleared
    /// (`reset_waits`) as it goes back to the program, so it keeps its
    /// room.
    pub(crate) awaits: alloc::vec::Vec<net::Await> = alloc::vec::Vec::new(),
    /// What its syscall's try looked at (`wait_on`) but host channels,
    /// whose keys `awaits` gives; cleared with it: while it is blocked,
    /// what else it waits on.
    pub(crate) keys: alloc::vec::Vec<Key> = alloc::vec::Vec::new(),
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
        self.waits.awaits.clear();
        self.waits.keys.clear();
    }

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

/// Not an errno: the syscall must wait.
pub const BLOCK: u32 = u32::MAX;

/// What a call that would block does: fail, or wait.
pub fn would_block(nonblock: bool) -> u32 {
    if nonblock { EAGAIN } else { BLOCK }
}

/// The current syscall's try looks at what `key` names, whatever it finds
/// (as Linux's `->poll` calls `poll_wait` before it tests): its thread, if
/// it blocks, waits for a `wake` of it.
pub fn wait_on(key: Key) {
    current().waits.keys.push(key);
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

/// What `key` names changed (a pipe written, or read where a writer may
/// lack room, an eventfd written, a host channel ready, an epoll's set):
/// the blocked threads waiting on it look again.
pub fn wake(key: Key, how: Wake) {
    SCHED.wakes.update(|n| n + 1);
    wake_waiters(key, u64::MAX, how, rouse);
}

/// What a wake asks of the waker. Named after Linux's: there a pipe's or
/// a socket's wake is a sync one (WF_SYNC: the waker sleeps soon, so the
/// woken don't preempt it), a futex's not, and in no version has a sync
/// wake preempted at once.
#[derive(Clone, Copy)]
pub enum Wake {
    /// The woken join the queue; the waker goes on.
    Sync,
    /// The woken go first, if any (`Sched.gave_way`), as with Linux's
    /// wakeup preemption: a waker that computes without syscalls would
    /// otherwise starve them (V8's compiler threads).
    Handoff,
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

/// Blocked thread `i` looks again, if not woken already (then queued, or
/// running: `switch`); its entry is taken either way (`wake_waiters`).
fn rouse(i: usize) -> bool {
    if let Run::Blocked { woken, .. } = &mut TASKS.get().threads[i].run
        && !*woken
    {
        *woken = true;
        make_runnable(i);
    }
    true
}

/// `woken` is called for up to `n` threads waiting on `key`, the first to
/// wait first, each then out of the list: how many it took (it says
/// whether it did). The list's stale waiters go as it is walked.
fn wake_waiters(key: Key, n: u64, how: Wake, mut woken: impl FnMut(usize) -> bool) -> u64 {
    let mut count = 0;
    SCHED.waiters.get()[bucket(key)].retain(|w| {
        let live = live(&TASKS.get().threads, w);
        let wake = live && w.on == key && count < n;
        if wake && woken(w.slot) {
            count += 1;
        }
        live && !wake
    });
    if let Wake::Handoff = how
        && count > 0
    {
        SCHED.gave_way.set(true);
    }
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
/// those of any other key of the same hash (`wake_waiters` matches `key`).
fn bucket(key: Key) -> usize {
    let n = match key {
        Key::Futex(FutexKey::Shared(physical)) => physical,
        Key::Futex(FutexKey::Private { pid, addr }) => addr ^ pid as u64,
        Key::Vfork(id) | Key::Channel(id) | Key::Process(id) => id as u64,
        Key::Object(n) | Key::PipeRoom(n) => n,
    };
    // Its hash: a multiplicative hash's top bits, as many as BUCKETS needs.
    (n.wrapping_mul(GOLDEN) >> (64 - BUCKETS.ilog2())) as usize
}

/// How many lists the waiters are in (`Sched.waiters`), a power of two:
/// `bucket` takes as many of the hash's bits (8). Measured, 16 to 256: 256
/// the fastest.
const BUCKETS: usize = 256;

/// Thread `slot`, about to wait, joins the list of each key it waits on,
/// a list's stale waiters gone first if it would grow. Out of line: inlined
/// in `syscall_done`, its registers cost every syscall's exit.
#[inline(never)]
fn enlist(threads: &mut [Thread], slot: usize) {
    let wait_id = SCHED.last_wait.get().wrapping_add(1);
    SCHED.last_wait.set(wait_id);
    threads[slot].wait_id = wait_id;
    let t = &threads[slot];
    let parked = if let Run::Parked { on, .. } = t.run { Some(on) } else { None };
    let channels = t.waits.awaits.iter().map(|a| Key::Channel(a.channel.number()));
    for on in t.waits.keys.iter().copied().chain(channels).chain(parked) {
        let list = &mut SCHED.waiters.get()[bucket(on)];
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
            enlist(&mut tasks.threads, slot);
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
    let wakes_before = SCHED.wakes.get();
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
        if current().runnable() && !(gave_way && SCHED.wakes.get() == wakes_before) {
            break TASKS.get().current.get();
        }
        if idle(gave_way) {
            break TASKS.get().current.get();
        }
    };
    switch(regs, next);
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

// ## Futexes and sleeps

/// FUTEX_WAIT sleeps until a FUTEX_WAKE on the same futex (`FutexKey`), its
/// timeout, or a signal; FUTEX_WAKE wakes up to `val` of its waiters.
/// A bitset is taken as match-any, which glibc passes. FUTEX_WAKE_OP
/// (VLC's GUI) wakes on `addr`, changes `addr2`, and wakes `utime` (val2)
/// more there if its old value passes the test.
pub fn futex(addr: u64, op: u64, val: u64, utime: u64, addr2: u64, bitset: u64) -> Result<u64> {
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
            if first.is_some_and(|when| when <= time::monotonic()) {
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
            let deadline =
                first.or(time::deadline(time::timeout(utime)?, cmd != FUTEX_WAIT, clock));
            t.run = Run::Parked { on: Key::Futex(futex_key(addr, op)), deadline };
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(futex_key(addr, op), val)),
        FUTEX_WAKE_OP => {
            if addr % 4 != 0 || addr2 % 4 != 0 {
                return Err(EINVAL);
            }
            // val3 (`bitset`): the op, its argument, the test, the test's
            // argument; the arguments are signed 12-bit numbers.
            let wake_op = bitset >> 28;
            let arg = (bitset << 8) as i32 >> 20;
            let arg = if wake_op & FUTEX_OP_OPARG_SHIFT != 0 { 1 << (arg & 31) } else { arg };
            let old = user::read_struct::<i32>(addr2)?;
            let new = match wake_op & 7 {
                FUTEX_OP_SET => arg,
                FUTEX_OP_ADD => old.wrapping_add(arg),
                FUTEX_OP_OR => old | arg,
                FUTEX_OP_ANDN => old & !arg,
                FUTEX_OP_XOR => old ^ arg,
                _ => return Err(ENOSYS),
            };
            user::write_struct(addr2, &new)?;
            let test = (bitset << 20) as i32 >> 20;
            let passes = match bitset >> 24 & 0xf {
                FUTEX_OP_CMP_EQ => old == test,
                FUTEX_OP_CMP_NE => old != test,
                FUTEX_OP_CMP_LT => old < test,
                FUTEX_OP_CMP_LE => old <= test,
                FUTEX_OP_CMP_GT => old > test,
                FUTEX_OP_CMP_GE => old >= test,
                _ => return Err(ENOSYS),
            };
            let woken = futex_wake(futex_key(addr, op), val);
            let woken2 = if passes { futex_wake(futex_key(addr2, op), utime) } else { 0 };
            Ok(woken + woken2)
        }
        _ => Err(missing!(ENOSYS, "futex op {cmd}")),
    }
}

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    wait_until(time::deadline(Some(time::timespec(req)?), absolute, clock as u32))?;
    Ok(0)
}

pub(crate) fn futex_key(addr: u64, op: u32) -> FutexKey {
    // Its page faulted in first, as Linux's get_futex_key does: a shared
    // mapping's page not yet in the caller's tables (a waker that never
    // touched it) has no frame to key it by. Unmapped, it is keyed as
    // private, which no waiter can be on.
    if op & FUTEX_PRIVATE_FLAG == 0
        && user::read_bytes(addr, size_of::<u32>()).is_ok()
        && let Some(physical) = mm::shared_phys(addr)
    {
        return FutexKey::Shared(physical);
    }
    FutexKey::Private { pid: process().pid, addr }
}

/// Wake up to `n` threads waiting on `futex`.
pub(crate) fn futex_wake(futex: FutexKey, n: u64) -> u64 {
    unpark(Key::Futex(futex), n, Ok(0), Wake::Handoff)
}

/// Wake up to `n` threads parked on `what`, the first to park first, their
/// syscall returning `ret`: how many. One waiting is never the running
/// thread, as no other runs before it is switched from.
pub(crate) fn unpark(what: Key, n: u64, ret: Result<u64>, how: Wake) -> u64 {
    wake_waiters(what, n, how, |i| {
        let t = &mut TASKS.get().threads[i];
        // An entry whose number matches after `Thread.wait_id` wrapped may be
        // an older wait's: only a thread parked on `what` is its waiter.
        if !matches!(t.run, Run::Parked { on, .. } if on == what) {
            return false;
        }
        t.run = Run::Ready;
        t.context.regs.finish_syscall(ret);
        make_runnable(i);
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
