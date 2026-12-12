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
    /// The waiting threads, in lists by a hash of what they wait on
    /// (`bucket`), each list in the order its threads began to wait. A wake
    /// looks only at the threads of its own list, because a walk of every
    /// thread instead cost five idle Chromes (about 390 threads) 13.6% more
    /// instructions. A list keeps its capacity, so waiting allocates nothing
    /// once warm.
    waiters: Unchecked<[VecDeque<Waiter>; BUCKETS]> =
        Unchecked::new([const { VecDeque::new() }; BUCKETS]),
    /// The last wait's number (`Thread.wait_id`).
    last_wait: Cell<u32> = Cell::new(0),
    /// Bumped by anything that may unblock a thread (`wake`, but not the
    /// `wake_some` of a futex or a vfork). `reschedule` uses it to tell
    /// whether a yielding thread's look found something new.
    wakes: Cell<u64> = Cell::new(0),
}

static WAIT: OneCpu<Waiters> = OneCpu(Waiters { .. });

/// How many wakes there have been (`wake`). `reschedule` uses it to tell
/// whether something happened while it looked.
pub(crate) fn wakes() -> u64 {
    WAIT.wakes.get()
}

/// Where a thread is in its wait. The scheduler, and whatever wakes a
/// thread, match on it.
// It has no `PartialEq` and is tested with `matches!`, because a derived
// one was an out-of-line call at the end of every syscall (find +1.5%).
#[derive(Clone, Copy)]
pub(crate) enum Run {
    /// Running, or ready to.
    Ready,
    /// Stopped at a syscall that waits. It runs the syscall again once
    /// `woke` (by a `wake` of what it waits on, or a switch to it), once
    /// past its deadline (a retried wait keeps its first deadline), or for a
    /// signal, as its `kind` says.
    Waiting { kind: Wait, woke: Woke },
    /// Its slot (in `Tasks.threads`) is free once it is out of the run
    /// queue.
    Exited,
}

/// A thread's wait, sorted by what a signal the thread doesn't block does
/// to it.
#[derive(Clone, Copy)]
pub(crate) enum Wait {
    /// The wait ends, and after a handler with SA_RESTART the syscall runs
    /// again: a read, `wait4`, or a futex wait without a timeout.
    Restartable,
    /// The wait ends with EINTR, whether there is a handler or not. It is a
    /// wait for an event or a time, until its deadline if any: `wait_until`'s
    /// (a poll, a sleep, a wait for a signal), or a futex wait with a timeout.
    Timed(Option<u64>),
    /// The wait goes on. It is a vfork parent's, which lasts until the
    /// child's exec or exit; its number is the tid clone made for the child.
    Vfork(u32),
}

/// Why a waiting thread runs again.
#[derive(Clone, Copy)]
pub(crate) enum Woke {
    /// It hasn't: it still waits.
    No,
    /// A `wake_some` of what it waits on, which the retry of a futex wait
    /// or of a vfork parent takes as its answer.
    Woken,
    /// A switch to it that no `wake_some` caused (for a signal, or because
    /// it is past its deadline), so it looks again.
    Again,
}

/// What a thread waits on.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
    Futex(FutexKey),
    /// A vfork parent's wait, keyed by the tid of the thread clone made (a
    /// child process's pid, or with CLONE_THREAD the new thread's tid).
    Vfork(u32),
    /// A file, by its inode number: something to read in it, a change to
    /// it, or its locks. Keyed by number (`fs::new_ino`) and not address,
    /// because a new file may take the address while a wait on the freed
    /// one is live (another thread closed it), and its wake would then
    /// rouse that wait. Something to read: a pipe's read side, an eventfd,
    /// a datagram socket with no channel yet, and a listener (a connect
    /// wakes it), all anon files.
    /// An epoll's set is one too. A change to it wakes its waiters so they
    /// look at what they should wait on now (another thread's epoll_ctl, as
    /// when tokio registers a connection from a worker while its driver
    /// waits). No file's count moves, so EPOLLET entries see no edge, though
    /// the epoll's new entries report anyway. A tree file's record locks are
    /// keyed by its inode number too (fd.rs's `Lock`), which F_SETLKW waits
    /// on until a lock is let go. One counter numbers both tree and anon
    /// files, so no two keys meet.
    Ino(u64),
    /// A pipe's write side, keyed by the pipe's number; or the room in a
    /// listener's queue, keyed by the listener's number (a connect past its
    /// backlog waits on it).
    Room(u64),
    /// A host channel, by its number.
    Channel(u32),
    /// A process, keyed by its pid. Its `wait4` and `waitid` wait for a
    /// child's end (pid 1's also for an end that leaves it orphans), and its
    /// `sigtimedwait` for a signal sent to it.
    Process(u32),
}

/// What a thread waits on (`Thread.waits`), except its wait's number and
/// whether it is queued. Those are kept in `Thread`, because their 5 bytes
/// in here would pad it past 1,216 bytes.
pub(crate) struct Waits {
    /// The host channels and POLL* events its syscall found not ready,
    /// which, while it waits, are what it waits on (`net::poll_host`). It is
    /// cleared (`reset_waits`) as the thread goes back to the program, so it
    /// keeps its capacity.
    pub(crate) channels: alloc::vec::Vec<net::Await> = alloc::vec::Vec::new(),
    /// What its syscall's try looked at (`wait_on`) other than host
    /// channels, whose keys `channels` gives; it is cleared with `channels`.
    /// While the thread waits, this is what else it waits on.
    pub(crate) keys: alloc::vec::Vec<Key> = alloc::vec::Vec::new(),
}

/// A thread's entry in a list of `Waiters.waiters`. It is live while the
/// thread is still in the wait it was in when listed (`Waiting`, with the
/// same `wait_id`); otherwise it is stale, and dropped at the list's next
/// walk (`live`).
struct Waiter {
    slot: usize,
    wait_id: u32,
    on: Key,
}

/// A futex. In a shared mapping it is keyed by its physical address, which
/// is the same in every process mapping it (glibc's process-shared
/// semaphores, as in Python's multiprocessing locks); otherwise, or with
/// FUTEX_PRIVATE_FLAG, by its process's pid and address.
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
    pub(crate) fn can_run(&self) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's, and
        // signal::act_on then ends the syscall with EINTR or restarts it. A
        // wait past its deadline runs again to notice that (a futex's
        // ETIMEDOUT, a poll's report of what is ready by now).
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

    /// Whether it was just switched to at a syscall that waits, and woken,
    /// so it runs the syscall again first, before a signal
    /// (`signal::deliver`).
    pub(crate) fn retries(&self) -> bool {
        matches!(self.run, Run::Waiting { woke: Woke::Woken | Woke::Again, .. })
    }

    /// `Ready` to go on: not in a wait, nor exited.
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.run, Run::Ready)
    }

    /// Forget what its syscall's try found not ready, as the thread goes
    /// back to the program (its syscall ended, or it runs the syscall again
    /// and the next try finds anew), but not while it waits.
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
// Blocking. A syscall that must wait returns BLOCK; `after_syscall` rewinds it
// and marks the thread, and the scheduler runs it again when it may get further.

/// Not an errno: the syscall must wait.
pub const BLOCK: u32 = u32::MAX;

/// What a call that would block does: fail, or wait.
pub fn would_block(nonblock: bool) -> u32 {
    if nonblock { EAGAIN } else { BLOCK }
}

/// The current syscall's try looks at what `key` names, whatever it finds
/// (the key is named before the test, so a change between the test and the
/// wait isn't lost). If the thread blocks, it waits for a `wake` of `key`.
pub fn wait_on(key: Key) {
    current().waits.keys.push(key);
}

/// The current syscall found host channel `channel` not ready for `events`
/// (or awaits its next EDGE). If the thread blocks, it waits for the
/// channel (`net::poll_host`), and so for a `wake` of its key (`enlist`).
pub fn await_channel(channel: picobox_abi::Channel, events: u32) {
    current().waits.channels.push(net::Await { channel, events });
}

/// The host channels that the waiting threads await, all of theirs
/// together (`net::poll_host`).
pub(crate) fn awaited() -> impl Iterator<Item = net::Await> {
    let waiting = TASKS.get().threads.iter().filter(|t| matches!(t.run, Run::Waiting { .. }));
    waiting.flat_map(|t| t.waits.channels.iter().copied())
}

/// A wait (a poll's, sigtimedwait's, or a sleep's) until `deadline` (`None`
/// means no limit). It returns `Err(BLOCK)` to wait, and `Ok` once the
/// deadline has passed (the thread is runnable then). A retry keeps the
/// first deadline, because the callers compute theirs from now, so it would
/// be later each time.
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
/// lack room, an eventfd written, a host channel ready, an epoll's set), so
/// the threads waiting on it look again. The woken join the end of the run
/// queue, and the waker goes on.
pub fn wake(key: Key) {
    WAIT.wakes.update(|n| n + 1);
    wake_some(key, u64::MAX);
}

/// Run again up to `n` threads waiting on `key`, the first to wait first,
/// as `Woke::Woken`, and return how many. Each then leaves the list (a
/// thread already woken by another of its keys leaves it too, because it is
/// queued or running; see `switch`), and the list's stale entries go as it
/// is walked.
pub(crate) fn wake_some(key: Key, n: u64) -> u64 {
    let mut count = 0;
    WAIT.waiters.get()[bucket(key)].retain(|w| {
        let threads = &mut TASKS.get().threads;
        let live = live(threads, w);
        if !live || w.on != key || count == n {
            return live;
        }
        // After `wait_id` (32 bits) wraps, an older entry may look live, so
        // only a thread waiting on `key` now counts as its waiter (otherwise
        // a futex's wake would be lost on another thread, or a vfork parent
        // made to clone again).
        let t = &mut threads[w.slot];
        if t.waits_on(key)
            && let Run::Waiting { woke: woke @ Woke::No, .. } = &mut t.run
        {
            *woke = Woke::Woken;
            count += 1;
            sched::queue(w.slot);
        }
        false
    });
    count
}

/// Whether `w` is still its thread's wait. Nothing else marks an entry
/// stale: a thread's wait number changes only when it waits again, so a
/// wait that ended (the syscall done, an exit) is told by the thread's
/// `Run`.
fn live(threads: &[Thread], w: &Waiter) -> bool {
    let t = &threads[w.slot];
    t.wait_id == w.wait_id && matches!(t.run, Run::Waiting { .. })
}

/// The list of `Waiters.waiters` that holds the threads waiting on `key`,
/// together with those of any other key of the same hash (`wake_some`
/// matches `key`).
fn bucket(key: Key) -> usize {
    let n = match key {
        Key::Futex(FutexKey::Shared(physical)) => physical,
        Key::Futex(FutexKey::Private { pid, addr }) => addr ^ pid as u64,
        Key::Vfork(id) | Key::Channel(id) | Key::Process(id) => id as u64,
        Key::Ino(n) | Key::Room(n) => n,
    };
    // The hash is the top bits of a multiplicative hash, as many as BUCKETS
    // needs.
    (n.wrapping_mul(GOLDEN) >> (64 - BUCKETS.ilog2())) as usize
}

/// How many lists the waiters are in (`Waiters.waiters`). It is a power of
/// two because `bucket` takes as many of the hash's bits (8). Of the sizes
/// measured, 16 to 256, 256 was the fastest.
const BUCKETS: usize = 256;

/// A signal was sent that the threads `open` names don't block. If the
/// current thread is running and open, it takes the signal before its mask
/// can change, as on Linux, where an alarm while a thread runs goes to it
/// (sigshared). Otherwise each open thread is queued and its wait ends
/// (`Thread::can_run`). The first to run takes the signal and the rest are
/// passed over (`next_runnable`), so one that blocks it again first (its
/// ppoll's mask put back) leaves it to another, without the retargeting at
/// a mask change that Linux does.
pub(crate) fn interrupt(open: impl Fn(&Thread) -> bool) {
    let tasks = TASKS.get();
    let me = &tasks.threads[tasks.current.get()];
    if open(me) && matches!(me.run, Run::Ready) {
        return;
    }
    // Each thread is looked up afresh, because `queue` takes the
    // table.
    for i in 0..TASKS.get().threads.len() {
        if open(&TASKS.get().threads[i]) {
            sched::queue(i);
        }
    }
}

/// If thread `t` waits, its wait ends for a signal's handler. Returns true
/// if its syscall then fails with EINTR rather than running again; only a
/// `restart` (SA_RESTART) of a `Wait::Restartable` (or of a vfork parent's
/// wait, which no signal ends) runs again.
pub(crate) fn end_for_signal(t: &mut Thread, restart: bool) -> bool {
    let Run::Waiting { kind, .. } = t.run else { return false };
    t.run = Run::Ready;
    !restart || matches!(kind, Wait::Timed(_))
}

/// The current thread's syscall waits (`Err(BLOCK)`, rewound). It begins
/// a new wait, `Wait::Restartable`, unless the syscall set its own
/// (`wait_until`, a futex's, a vfork's) or it retries (its wait stays, but
/// no longer woken), and joins the lists of what it waits on. Returns the
/// thread, taken again after `enlist` has used the table.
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

/// Thread `t`'s syscall ended. A retry that ended, or a syscall about to
/// wait whose fault was absorbed (`user::absorbing`), goes on.
pub(crate) fn end(t: &mut Thread) {
    if let Run::Waiting { .. } = t.run {
        t.run = Run::Ready;
    }
}

/// Thread `t` is switched to, so if it is at a syscall that waits, it runs
/// the syscall again.
pub(crate) fn switched_to(t: &mut Thread) {
    if let Run::Waiting { woke: woke @ Woke::No, .. } = &mut t.run {
        *woke = Woke::Again;
    }
}

/// Thread `t`, a vfork parent, waits for `child` (the tid clone made) with
/// no deadline and whatever signals come, until a `wake_some` of it (the
/// child's exec or exit). Its retry of clone then takes that as its answer
/// (`vfork_answered`).
pub(crate) fn vfork_wait(t: &mut Thread, child: u32) {
    t.run = Run::Waiting { kind: Wait::Vfork(child), woke: Woke::No };
    t.waits.keys.push(Key::Vfork(child));
}

/// If the current thread is a vfork parent run again because its child
/// exec'd or exited, the tid clone made, which clone returns.
pub(crate) fn vfork_answered() -> Option<u64> {
    let Run::Waiting { kind: Wait::Vfork(child), woke: Woke::Woken } = current().run else {
        return None;
    };
    Some(child as u64)
}

/// Thread `t` exited, so its waits are stale and its slot is free once it
/// is out of the run queue.
pub(crate) fn mark_exited(t: &mut Thread) {
    t.run = Run::Exited;
}

/// Thread `slot`, about to wait, joins the list of each key it waits on,
/// first dropping a list's stale waiters if the list would grow. It is out
/// of line because, inlined in `after_syscall`, its registers cost the exit
/// of every syscall.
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
            // Woken by its futex's wake, so it is done without reading the
            // word again (it may not have changed yet, and the waker's count
            // already took this thread).
            let t = current();
            if let Run::Waiting { woke: Woke::Woken, .. } = t.run {
                return Ok(0);
            }
            // A retry (after a signal it ignores) keeps the wait's first
            // deadline, as Linux keeps its timeout. The wait is marked over
            // first, so that if it ends here (the word changed), a wake
            // doesn't take the thread for a waiter.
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
            // val3 (`bitset`) packs the op, its argument, the test, and the
            // test's argument; the arguments are signed 12-bit numbers.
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
    // Its page is faulted in first, because a shared mapping's page not yet
    // in the caller's tables (a waker that never touched it) has no frame to
    // key it by. An unmapped futex is keyed as private, which no waiter can
    // be on.
    if op & FUTEX_PRIVATE_FLAG == 0
        && user::read_bytes(addr, size_of::<u32>()).is_ok()
        && let Some(physical) = mm::shared_phys(addr)
    {
        return FutexKey::Shared(physical);
    }
    FutexKey::Private { pid: process().pid, addr }
}

/// Wake up to `n` threads waiting on `futex`. The woken, if any, run first
/// (`sched::yield_now`), because a waker that computes on without syscalls
/// would otherwise keep them waiting (V8's compiler threads; node ran twice
/// the instructions).
pub(crate) fn futex_wake(futex: FutexKey, n: u64) -> u64 {
    let woken = wake_some(Key::Futex(futex), n);
    if woken > 0 {
        sched::yield_now();
    }
    woken
}
