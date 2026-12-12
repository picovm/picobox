//! Waiting: where a thread is (`Run`), what it waits on (`Key`, `Waits`),
//! blocking and waking (`BLOCK`, `wait_on`, `wait_until`, `wake`,
//! `wake_some`), the waiters' hashed lists, and futexes. The scheduler
//! (sched.rs) runs the threads a wake makes runnable.

use crate::task::{TASKS, Thread, current, process};
use crate::time::{self, GOLDEN};
use crate::{OneCpu, Result, Unchecked, mm, net, sched, user};
use alloc::collections::VecDeque;
use core::cell::Cell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// The waits' own state: the waiters' lists and the wait numbers.
struct Waiters {
    /// The waiting threads, in lists by a hash of what they wait
    /// on (`bucket`), each in the order they began to wait, so a wake looks
    /// only at the threads of its list: a walk of every thread instead cost
    /// five idle Chromes (about 390 threads) 13.6% more instructions. A
    /// list keeps its room, so waiting allocates nothing once warm.
    waiters: Unchecked<[VecDeque<Waiter>; BUCKETS]> =
        Unchecked::new([const { VecDeque::new() }; BUCKETS]),
    /// The last wait's number (`Thread.wait_id`).
    last_wait: Cell<u32> = Cell::new(0),
    /// Bumped by anything that may unblock a thread (`wake`; not a futex's
    /// or a vfork's `wake_some`): `reschedule` tells by it whether a
    /// yielder's look found something new.
    wakes: Cell<u64> = Cell::new(0),
}

static WAIT: OneCpu<Waiters> = OneCpu(Waiters { .. });

/// How many wakes there have been (`wake`): `reschedule` tells by it
/// whether something happened while it looked.
pub(crate) fn wakes() -> u64 {
    WAIT.wakes.get()
}

/// Where a thread is: what the scheduler, and whatever wakes a thread,
/// match on.
// No `PartialEq`, tested with `matches!`: a derived one, through `Key`,
// was an out-of-line call at every syscall's end (find +1.5%).
#[derive(Clone, Copy)]
pub(crate) enum Run {
    /// Running, or ready to.
    Ready,
    /// Stopped at a syscall that waits, which it runs again once `woke`
    /// (a `wake` of what it waits on, or a switch to it), once past its
    /// deadline (a retried wait keeps its first), or for a signal, as its
    /// `kind` says.
    Waiting { kind: Wait, woke: Woke },
    /// Its slot is free once out of the run queue (`Tasks.threads`).
    Exited,
}

/// A thread's wait, by what a signal it doesn't block does to it.
#[derive(Clone, Copy)]
pub(crate) enum Wait {
    /// It ends; after a handler with SA_RESTART the syscall runs again: a
    /// read, `wait4`, a futex wait without a timeout.
    Restartable,
    /// It ends with EINTR, handler or not: a wait for an event or a time,
    /// until its deadline if any (`wait_until`'s: a poll, a sleep, a wait
    /// for a signal; a futex wait with a timeout).
    Timed(Option<u64>),
    /// It goes on: a vfork parent's, until the exec or exit of the child
    /// it holds, the tid clone made.
    Vfork(u32),
}

/// Why a waiting thread runs again.
#[derive(Clone, Copy)]
pub(crate) enum Woke {
    /// It hasn't: it still waits.
    No,
    /// A `wake_some` of what it waits on, which a futex wait's or a vfork
    /// parent's retry takes as its answer.
    Woken,
    /// A switch to it that no `wake_some` caused: for a signal, or past
    /// its deadline, it looks again.
    Again,
}

/// What a thread waits on.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
    Futex(FutexKey),
    /// A vfork parent's wait, by the tid of the thread clone made (a
    /// child process's pid; with CLONE_THREAD, the new thread's).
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
    /// while it waits, what it waits on (`net::poll_host`). Cleared
    /// (`reset_waits`) as it goes back to the program, so it keeps its
    /// room.
    pub(crate) channels: alloc::vec::Vec<net::Await> = alloc::vec::Vec::new(),
    /// What its syscall's try looked at (`wait_on`) but host channels,
    /// whose keys `channels` gives; cleared with it: while it waits,
    /// what else it waits on.
    pub(crate) keys: alloc::vec::Vec<Key> = alloc::vec::Vec::new(),
}

/// A thread's entry in a list of `Waiters.waiters`: live while the thread is
/// still in the wait it was in when listed (`Waiting`, the same `wait_id`),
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
    /// Whether its wait looks at `key`, by its keys or its host channels.
    fn waits_on(&self, key: Key) -> bool {
        let channel = |a: &net::Await| Key::Channel(a.channel.number()) == key;
        self.waits.keys.contains(&key) || self.waits.channels.iter().any(channel)
    }

    /// Whether it can run.
    pub(crate) fn runnable(&self) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's;
        // signal::act_on then ends the syscall, EINTR, or restarts it. A
        // wait past its deadline runs again to see it (a futex's ETIMEDOUT,
        // a poll's report of what is ready by now).
        let signal = self.pending() & !self.signals.mask != 0;
        match self.run {
            Run::Ready => true,
            Run::Waiting { kind, woke } => {
                let interrupted = signal && !matches!(kind, Wait::Vfork(_));
                let past = self.deadline().is_some_and(|w| w <= time::monotonic());
                !matches!(woke, Woke::No) || interrupted || past
            }
            Run::Exited => false,
        }
    }

    /// Just switched to at a syscall that waits, and woken: it runs again
    /// first, before a signal (`signal::deliver`).
    pub(crate) fn retries(&self) -> bool {
        matches!(self.run, Run::Waiting { woke: Woke::Woken | Woke::Again, .. })
    }

    /// `Ready` to go on: not in a wait, nor exited.
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.run, Run::Ready)
    }

    /// What its syscall's try found not ready, forgotten as it goes back to
    /// the program (its syscall ended, or it runs again: the next try finds
    /// anew), not while it waits.
    pub(crate) fn reset_waits(&mut self) {
        self.waits.channels.clear();
        self.waits.keys.clear();
    }

    /// When its wait ends anyway, in virtual time.
    pub(crate) fn deadline(&self) -> Option<u64> {
        match self.run {
            Run::Waiting { kind: Wait::Timed(deadline), .. } => deadline,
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
/// (named before it tests, so a change between the test and the wait
/// isn't lost): its thread, if it blocks, waits for a `wake` of it.
pub fn wait_on(key: Key) {
    current().waits.keys.push(key);
}

/// The current syscall found host channel `channel` not ready for `events`
/// (or awaits its next EDGE): its thread, if it blocks, waits for it
/// (`net::poll_host`), and so for a `wake` of its key (`enlist`).
pub fn await_channel(channel: picobox_abi::Channel, events: u32) {
    current().waits.channels.push(net::Await { channel, events });
}

/// The host channels the waiting threads await, theirs together
/// (`net::poll_host`).
pub(crate) fn awaited() -> impl Iterator<Item = net::Await> {
    let waiting = TASKS.get().threads.iter().filter(|t| matches!(t.run, Run::Waiting { .. }));
    waiting.flat_map(|t| t.waits.channels.iter().copied())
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
    t.run = Run::Waiting { kind: Wait::Timed(deadline), woke: Woke::No };
    Err(BLOCK)
}

/// What `key` names changed (a pipe written, or read where a writer may
/// lack room, an eventfd written, a host channel ready, an epoll's set):
/// the threads waiting on it look again.
pub fn wake(key: Key, how: Wake) {
    WAIT.wakes.update(|n| n + 1);
    wake_some(key, u64::MAX, how);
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

/// Up to `n` threads waiting on `key`, the first to wait first, run again,
/// `Woke::Woken`: how many. Each is out of the list then (one woken
/// already, by another of its keys, is queued or running: `switch`), and
/// the list's stale entries go as it is walked.
pub(crate) fn wake_some(key: Key, n: u64, how: Wake) -> u64 {
    let mut count = 0;
    WAIT.waiters.get()[bucket(key)].retain(|w| {
        let threads = &mut TASKS.get().threads;
        let live = live(threads, w);
        if !live || w.on != key || count == n {
            return live;
        }
        // After `wait_id` (32 bits) wraps an older entry may look live: only
        // a thread waiting on `key` now is its waiter (a futex's wake would
        // be lost on another, a vfork parent made to clone again).
        let t = &mut threads[w.slot];
        if t.waits_on(key)
            && let Run::Waiting { woke: woke @ Woke::No, .. } = &mut t.run
        {
            *woke = Woke::Woken;
            count += 1;
            sched::make_runnable(w.slot);
        }
        false
    });
    if let Wake::Handoff = how
        && count > 0
    {
        sched::hand_off();
    }
    count
}

/// Whether `w` is its thread's wait still. Nothing else marks it stale: a
/// thread's number changes only as it waits again, so an ended wait (the
/// syscall done, an exit) is told by the thread's `Run`.
fn live(threads: &[Thread], w: &Waiter) -> bool {
    let t = &threads[w.slot];
    t.wait_id == w.wait_id && matches!(t.run, Run::Waiting { .. })
}

/// The list of `Waiters.waiters` the threads waiting on `key` are in, with
/// those of any other key of the same hash (`wake_some` matches `key`).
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

/// How many lists the waiters are in (`Waiters.waiters`), a power of two:
/// `bucket` takes as many of the hash's bits (8). Measured, 16 to 256: 256
/// the fastest.
const BUCKETS: usize = 256;

/// A signal was sent that the threads `open` names don't block. The
/// current thread, running and open, takes it before its mask can change,
/// as on Linux: an alarm while a thread runs goes to it (sigshared). Else each open one is queued, its wait ending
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
            sched::make_runnable(i);
        }
    }
}

/// Thread `t`'s wait, if it waits, ends for a signal's handler: true if
/// its syscall then fails, EINTR, rather than running again, which only a
/// `restart` (SA_RESTART) of a `Wait::Restartable` (or a vfork parent's,
/// which no signal ends) does.
pub(crate) fn end_for_signal(t: &mut Thread, restart: bool) -> bool {
    let Run::Waiting { kind, .. } = t.run else { return false };
    t.run = Run::Ready;
    !restart || matches!(kind, Wait::Timed(_))
}

/// The current thread's syscall waits (`Err(BLOCK)`, rewound): a new wait,
/// `Wait::Restartable`, unless the syscall set its own (`wait_until`, a futex's, a
/// vfork's) or it retries (its wait, not woken now), and in the lists of
/// what it waits on. The thread, taken again after
/// `enlist`'s use of the table.
pub(crate) fn begin() -> &'static mut Thread {
    let tasks = TASKS.get();
    let slot = tasks.current.get();
    match &mut tasks.threads[slot].run {
        Run::Waiting { woke, .. } => *woke = Woke::No,
        run => *run = Run::Waiting { kind: Wait::Restartable, woke: Woke::No },
    }
    enlist(&mut tasks.threads, slot);
    current()
}

/// Thread `t`'s syscall ended: a retry that did, or one about to wait
/// whose fault was absorbed (`user::absorbing`), goes on.
pub(crate) fn end(t: &mut Thread) {
    if let Run::Waiting { .. } = t.run {
        t.run = Run::Ready;
    }
}

/// Thread `t` is switched to: at a syscall that waits, it runs it again.
pub(crate) fn switched_to(t: &mut Thread) {
    if let Run::Waiting { woke: woke @ Woke::No, .. } = &mut t.run {
        *woke = Woke::Again;
    }
}

/// Thread `t`, a vfork parent, waits for `child` (the tid clone made) with
/// no deadline, whatever signals come, until a `wake_some` of it (its
/// child's exec or exit), whose answer its retry of clone takes
/// (`vfork_answered`).
pub(crate) fn vfork_wait(t: &mut Thread, child: u32) {
    t.run = Run::Waiting { kind: Wait::Vfork(child), woke: Woke::No };
    t.waits.keys.push(Key::Vfork(child));
}

/// A vfork parent run again, its child exec'd or exited: the tid clone
/// made, its return.
pub(crate) fn vfork_answered() -> Option<u64> {
    let Run::Waiting { kind: Wait::Vfork(child), woke: Woke::Woken } = current().run else {
        return None;
    };
    Some(child as u64)
}

/// Thread `t` exited: its waits are stale, its slot free once out of the
/// run queue.
pub(crate) fn exit(t: &mut Thread) {
    t.run = Run::Exited;
}

/// Thread `slot`, about to wait, joins the list of each key it waits on,
/// a list's stale waiters gone first if it would grow. Out of line: inlined
/// in `syscall_done`, its registers cost every syscall's exit.
#[inline(never)]
pub(crate) fn enlist(threads: &mut [Thread], slot: usize) {
    let wait_id = WAIT.last_wait.get().wrapping_add(1);
    WAIT.last_wait.set(wait_id);
    threads[slot].wait_id = wait_id;
    let t = &threads[slot];
    let channels = t.waits.channels.iter().map(|a| Key::Channel(a.channel.number()));
    for on in t.waits.keys.iter().copied().chain(channels) {
        let list = &mut WAIT.waiters.get()[bucket(on)];
        if list.len() == list.capacity() {
            list.retain(|w| live(threads, w));
        }
        list.push_back(Waiter { slot, wait_id: t.wait_id, on });
    }
}

// ## Futexes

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
            // Woken by its futex's wake: done, the word not read again (it
            // may not have changed yet; a waker's count took it).
            let t = current();
            if let Run::Waiting { woke: Woke::Woken, .. } = t.run {
                return Ok(0);
            }
            // Run again for a signal it ignores, the wait keeps its first
            // deadline, as Linux keeps its timeout; and over if it ends here
            // (the word changed: a wake must not take it for a waiter).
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
            // Without a timeout a handler with SA_RESTART runs it again; with
            // one, it ends (Linux would restart it with the time left).
            let kind = if deadline.is_none() { Wait::Restartable } else { Wait::Timed(deadline) };
            t.run = Run::Waiting { kind, woke: Woke::No };
            wait_on(Key::Futex(futex_key(addr, op)));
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

pub(crate) fn futex_key(addr: u64, op: u32) -> FutexKey {
    // Its page faulted in first: a shared mapping's page not yet in the
    // caller's tables (a waker that never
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
    wake_some(Key::Futex(futex), n, Wake::Handoff)
}
