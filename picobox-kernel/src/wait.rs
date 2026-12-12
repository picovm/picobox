//! Waiting: where a thread is (`Run`), what it waits on (`Key`, `Waits`),
//! blocking and waking (`BLOCK`, `wait_on`, `wait_until`, `wake`,
//! `unpark`), the waiters' hashed lists, and futexes. The scheduler
//! (sched.rs) runs the threads a wake makes runnable.

use crate::task::{TASKS, Thread, current, process};
use crate::time::{self, GOLDEN};
use crate::{OneCpu, Result, Unchecked, mm, net, sched, user};
use alloc::collections::VecDeque;
use core::cell::Cell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// The waits' own state: the waiters' lists and the wait numbers.
struct Wait {
    /// The waiters, blocked or parked, in lists by a hash of what they wait
    /// on (`bucket`), each in the order they began to wait: Linux's wait
    /// queues, and its futex hash table. A list keeps its room, so waiting
    /// allocates nothing once warm.
    waiters: Unchecked<[VecDeque<Waiter>; BUCKETS]> =
        Unchecked::new([const { VecDeque::new() }; BUCKETS]),
    /// The last wait's number (`Thread.wait_id`).
    last_wait: Cell<u32> = Cell::new(0),
    /// Bumped by anything that may unblock a thread (`wake`).
    wakes: Cell<u64> = Cell::new(0),
}

static WAIT: OneCpu<Wait> = OneCpu(Wait { .. });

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
    /// while it is blocked, what it waits on (`net::poll_host`). Cleared
    /// (`reset_waits`) as it goes back to the program, so it keeps its
    /// room.
    pub(crate) channels: alloc::vec::Vec<net::Await> = alloc::vec::Vec::new(),
    /// What its syscall's try looked at (`wait_on`) but host channels,
    /// whose keys `channels` gives; cleared with it: while it is blocked,
    /// what else it waits on.
    pub(crate) keys: alloc::vec::Vec<Key> = alloc::vec::Vec::new(),
}

/// A thread's entry in a list of `Wait.waiters`: live while the thread is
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
    /// Whether it can run.
    pub(crate) fn runnable(&self) -> bool {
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

/// The current syscall found host channel `channel` not ready for `events`
/// (or awaits its next EDGE): its thread, if it blocks, waits for it
/// (`net::poll_host`), and so for a `wake` of its key (`enlist`).
pub fn await_channel(channel: picobox_abi::Channel, events: u32) {
    current().waits.channels.push(net::Await { channel, events });
}

/// The host channels the blocked threads await, theirs together
/// (`net::poll_host`).
pub(crate) fn awaited() -> impl Iterator<Item = net::Await> {
    let blocked = TASKS.get().threads.iter().filter(|t| matches!(t.run, Run::Blocked { .. }));
    blocked.flat_map(|t| t.waits.channels.iter().copied())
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
    WAIT.wakes.update(|n| n + 1);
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

/// Blocked thread `i` looks again, if not woken already (then queued, or
/// running: `switch`); its entry is taken either way (`wake_waiters`).
fn rouse(i: usize) -> bool {
    if let Run::Blocked { woken, .. } = &mut TASKS.get().threads[i].run
        && !*woken
    {
        *woken = true;
        sched::make_runnable(i);
    }
    true
}

/// `woken` is called for up to `n` threads waiting on `key`, the first to
/// wait first, each then out of the list: how many it took (it says
/// whether it did). The list's stale waiters go as it is walked.
fn wake_waiters(key: Key, n: u64, how: Wake, mut woken: impl FnMut(usize) -> bool) -> u64 {
    let mut count = 0;
    WAIT.waiters.get()[bucket(key)].retain(|w| {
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
        sched::hand_off();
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

/// The list of `Wait.waiters` the threads waiting on `key` are in, with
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

/// How many lists the waiters are in (`Wait.waiters`), a power of two:
/// `bucket` takes as many of the hash's bits (8). Measured, 16 to 256: 256
/// the fastest.
const BUCKETS: usize = 256;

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
            sched::make_runnable(i);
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

/// The current thread's syscall waits (`Err(BLOCK)`, rewound): blocked,
/// unless parked (until unparked) or retrying (its wait, not woken yet),
/// and in the lists of what it waits on. The thread, taken again after
/// `enlist`'s use of the table.
pub(crate) fn begin() -> &'static mut Thread {
    let tasks = TASKS.get();
    let slot = tasks.current.get();
    match &mut tasks.threads[slot].run {
        Run::Blocked { woken, .. } => *woken = false,
        Run::Parked { .. } => {} // until unparked
        run => *run = Run::Blocked { woken: false, deadline: None, restartable: true },
    }
    enlist(&mut tasks.threads, slot);
    current()
}

/// Thread `t`'s syscall ended: a retry that did, or one about to wait
/// whose fault was absorbed (`user::absorbing`), goes on.
pub(crate) fn end(t: &mut Thread) {
    if let Run::Blocked { .. } | Run::Parked { .. } = t.run {
        t.run = Run::Ready;
    }
}

/// Thread `t` is switched to: at a syscall that blocked, it runs it again.
pub(crate) fn switched_to(t: &mut Thread) {
    if let Run::Blocked { woken, .. } = &mut t.run {
        *woken = true;
    }
}

/// Thread `t` waits, parked on `on` with no deadline, until an `unpark`
/// of it (a vfork parent, for its child's exec or exit).
pub(crate) fn park(t: &mut Thread, on: Key) {
    t.run = Run::Parked { on, deadline: None };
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
    let parked = if let Run::Parked { on, .. } = t.run { Some(on) } else { None };
    let channels = t.waits.channels.iter().map(|a| Key::Channel(a.channel.number()));
    for on in t.waits.keys.iter().copied().chain(channels).chain(parked) {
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
        sched::make_runnable(i);
        true
    })
}
