//! Scheduling: the run queue, choosing the next thread and switching to
//! it, sleeps, and sending SIGALRM for the alarms (kept in time.rs) that
//! are due. Where a thread is in its wait, what it waits on, and the wakes
//! that make it runnable all live in wait.rs.
//! There is one CPU, and scheduling is cooperative: a thread runs until a
//! syscall blocks, it yields, or a slice of virtual time (`SLICE`) is up. The
//! scheduler drives virtual time (time.rs), advancing it when every thread
//! waits.
//!
//! Sections, in order:
//! - The scheduler's state and the run queue (`queue`). Where a
//!   thread is in its wait (`Run`) is known only to wait.rs, so this file
//!   asks it (`can_run`, `is_ready`, `begin`, `end`, `switched_to`,
//!   `awaited`).
//! - Scheduling: `after_syscall`, `reschedule`, idling, and switching.
//! - Sleeps, and due alarms.
//! - The one CPU.

use crate::arch::Regs;
use crate::task::{State, TASKS, Thread, current};
use crate::time;
use crate::wait::{self, BLOCK, wait_until};
use crate::{OneCpu, Result, Unchecked, hypercall, net, paging, signal, user};
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use core::cell::Cell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## Where threads are

/// The scheduler's own state; the threads themselves live in
/// `task::TASKS`. Each scalar is a `Cell` and each list its own
/// `Unchecked`, so no `&mut Sched` exists that could be held across a call
/// that takes it again.
struct Sched {
    /// No waiting thread other than the running one has a deadline before
    /// this time (`None` means none has a deadline), so their deadlines are
    /// looked at only once the clock reaches it (`next_runnable`).
    soonest: Cell<Option<u64>> = Cell::new(None),
    /// The run queue: the slots of threads that may run, other than the
    /// running one, in the order they were queued (`queue` is the
    /// only way in). They are candidates, not surely runnable: one may have
    /// exited since, or lost its signal to another thread. `next_runnable`
    /// checks each again as it takes it, which costs less than taking them
    /// out at each exit or signal.
    candidates: Unchecked<VecDeque<usize>> = Unchecked::new(VecDeque::new()),
    /// The running thread gave the CPU away so that others go first. It is
    /// set by sched_yield, by a zero-timeout poll's `yield_if_others`, and
    /// by a `wait::futex_wake` that woke someone (processes.md's table lists
    /// the reasons a thread switches).
    yielded: Cell<bool> = Cell::new(false),
    /// Virtual time at the last look at the host channels (`poll_blocked`),
    /// where the slice begins, whichever threads run in it (see `SLICE`).
    slice_start: Cell<u64> = Cell::new(0),
}

static SCHED: OneCpu<Sched> = OneCpu(Sched { .. });

/// Thread `i` may run now. This is the only way into the run queue: the
/// thread joins its end, unless it is already there or running (a switch
/// away from a thread queues it if it can run). Whatever makes another
/// thread runnable calls this: a thread being made, a wake, a signal sent,
/// and a deadline passed, once `next_runnable` sees it.
pub(crate) fn queue(i: usize) {
    let tasks = TASKS.get();
    let t = &mut tasks.threads[i];
    if i != tasks.current.get() && !t.queued {
        t.queued = true;
        SCHED.candidates.get().push_back(i);
    }
}

// ## Scheduling

/// A slice: once this much virtual time has passed since the last look at
/// the host channels, whichever threads ran, a thread that never blocks
/// lets the others run (tox's output readers spin on a `select` that
/// returns at once). Time moves by its charges (`time::CHARGE` a syscall
/// or rdtsc), so a slice ends at a syscall's end or an rdtsc, and a thread
/// that yielded at its slice's end and ran on is past the slice, not at it.
/// Its length, 10 ms, is the 1,000 syscalls the slice once counted: tox's
/// spinners ran alike from a tenth of it to ten times it.
const SLICE: u64 = 1000 * time::CHARGE;

/// How long a thread that yielded, with nothing else to run, waits for the
/// host sockets that others await before it goes on, and how much virtual
/// time passes meanwhile. This is as on Linux, where the network's answers
/// come while it spins.
const YIELD_WAIT: u64 = 1_000_000;

/// After a syscall: set its result, or, if it waits (`Err(BLOCK)`), it
/// runs again later. The thread then goes on, as it nearly always does,
/// unless an alarm is due, a signal it doesn't block is waiting, it can't
/// go on, it yielded, or its slice is up. In those cases this calls
/// `reschedule`, and `signal::deliver` for the thread that runs next.
pub fn after_syscall(regs: &mut Regs, ret: Result<u64>) {
    let t = if let Err(BLOCK) = ret {
        regs.rewind_syscall();
        wait::begin()
    } else {
        let t = current();
        wait::end(t);
        regs.set_result(ret);
        t.reset_waits();
        // The syscall is done, so its time is charged once, however
        // many tries it took.
        time::advance_clock();
        t
    };
    if !t.is_ready() || SCHED.yielded.get() || switch_due(t) {
        reschedule(regs);
        signal::deliver(regs);
    }
}

/// After an emulated rdtsc or rdtscp (from main.rs's `handle_exception`).
/// It moved time as a syscall does, so a switch due then (its slice up,
/// say) is taken as it would be after a syscall: a thread spinning on
/// rdtsc while it waits for another (a timing loop) lets that one run.
pub fn after_rdtsc(regs: &mut Regs) {
    if switch_due(current()) {
        reschedule(regs);
        signal::deliver(regs);
    }
}

/// Whether thread `t`, which could go on, should switch out instead
/// because an alarm is due, a signal it doesn't block is waiting, or its
/// slice is up.
fn switch_due(t: &Thread) -> bool {
    let alarm = time::next_alarm().is_some_and(|w| w <= time::monotonic());
    let signal = t.pending() & !t.signals.mask != 0;
    alarm || signal || time::monotonic() - SCHED.slice_start.get() >= SLICE
}

/// If the current thread can't go on (or yielded), switch to the next one
/// that can, round robin; if none can, wait (`idle_until_event`) until one can. A
/// thread that yielded with nothing else runnable waits like this too, so
/// spinning on sched_yield lets a sleeper wake. It is out of line (it has
/// two callers) so that the exit path's common case needs none of its
/// frame: inlined there, the frame cost every syscall 16 instructions. It
/// is marked never inlined, not left to LLVM, because the trace (host's
/// profile.rs) probes its first instruction to see each switch, and an
/// inlined copy has none.
#[inline(never)]
pub fn reschedule(regs: &mut Regs) {
    fire_alarms();
    let wakes_before = wait::wakes();
    let yielded = SCHED.yielded.take();
    let slice_up = time::monotonic() - SCHED.slice_start.get() >= SLICE;
    // Busy threads never let the CPU idle, so at a slice's end the awaited
    // channels (a live environment's next command, a socket's bytes) are
    // looked at, whichever threads made the slice's syscalls (a pipeline's
    // ends hand the CPU to each other), and the next thread runs.
    if slice_up {
        poll_blocked(Some(0));
    }
    if current().can_run() && !yielded {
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
        // a thread that yielded goes on only if something has happened since.
        if current().can_run() && !(yielded && wait::wakes() == wakes_before) {
            break TASKS.get().current.get();
        }
        let yielder_goes_on = idle_until_event(yielded);
        // No thread ran while the CPU idled, so the slice starts after it.
        SCHED.slice_start.set(time::monotonic());
        if yielder_goes_on {
            break TASKS.get().current.get();
        }
    };
    switch(regs, next);
}

/// Give way: at the syscall's end the running thread goes to the back of
/// the run queue, the others first (sched_yield, `yield_if_others`, and
/// `wait::futex_wake`, which gives the CPU to those it woke).
pub(crate) fn yield_now() {
    SCHED.yielded.set(true);
}

/// Yield if another thread may run; a lone yielder would wait in
/// `idle_until_event`.
pub fn yield_if_others() {
    if !SCHED.candidates.get().is_empty() {
        yield_now();
    }
}

/// The next thread that can run, round robin: the first in the run queue
/// that still can (a queued thread may have exited since, or had its
/// signal taken by another), once the threads past their deadlines have
/// joined it.
fn next_runnable() -> Option<usize> {
    let now = time::monotonic();
    // Once the clock reaches `Sched.soonest`, the waiting threads past their
    // deadlines join the queue, and the soonest deadline of the rest is
    // found. Each thread is looked up afresh, because `queue` takes
    // the table.
    if SCHED.soonest.get().is_some_and(|when| when <= now) {
        for i in 0..TASKS.get().threads.len() {
            if TASKS.get().threads[i].deadline().is_some_and(|when| when <= now) {
                queue(i);
            }
        }
        let tasks = TASKS.get();
        let deadlines = tasks.threads.iter().filter_map(Thread::deadline);
        SCHED.soonest.set(deadlines.filter(|&when| when > now).min());
    }
    let tasks = TASKS.get();
    while let Some(i) = SCHED.candidates.get().pop_front() {
        tasks.threads[i].queued = false;
        if tasks.threads[i].can_run() {
            return Some(i);
        }
    }
    None
}

/// No thread can run, so wait for the host channels that programs wait on
/// (sockets, stdin) up to the earliest timeout or timer, and let as much
/// time pass as the wait took; if no channel is ready, jump to that time.
/// Returns whether the yielder goes on, or else the caller looks again (a
/// channel is ready, or memory was given back: `net::poll_host`). A
/// yielding thread lets at most `YIELD_WAIT` pass (or less, up to the
/// soonest deadline), waiting on the channels if any are awaited, and goes
/// on unless one is ready. A jump to the deadline would time out a read
/// whose bytes are real milliseconds away, and a wait until it would stall
/// a yielder that has work (processes.md). With no timeout, every thread
/// is blocked for good (nothing will wake them), so the run ends as
/// killed, as a harness's timeout would end it (by design, as running out
/// of memory ends it).
fn idle_until_event(yielded: bool) -> bool {
    let deadlines = TASKS.get().threads.iter().filter_map(Thread::deadline);
    let soonest = deadlines.chain(time::next_alarm()).min();
    let left = soonest.map(|when| when.saturating_sub(time::monotonic()));
    if yielded {
        let wait = left.map_or(YIELD_WAIT, |left| left.min(YIELD_WAIT));
        match poll_blocked(Some(wait)) {
            net::Waited::Ready => return false,
            net::Waited::TimedOut => {}
            // Nothing is awaited, so the time passes here.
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

/// Wait up to `wait` (none means no limit) for the host channels that
/// blocked threads await, and wake the threads whose channels are ready
/// (`net::poll_host`).
fn poll_blocked(wait: Option<u64>) -> net::Waited {
    SCHED.slice_start.set(time::monotonic());
    net::poll_host(wait, wait::awaited())
}

/// Run thread `next`: save the current one's registers, load `next`'s, and
/// its page tables if its space is another.
fn switch(regs: &mut Regs, next: usize) {
    let tasks = TASKS.get();
    wait::switched_to(&mut tasks.threads[next]);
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
    // `next` is current from here, so a fault while writing its memory is
    // in its space.
    let left = tasks.current.replace(next);
    let set_child_tid = core::mem::take(&mut t.set_child_tid);
    let tid = t.tid;
    t.context.restore_fpu_and_bases();
    *regs = t.context.regs.clone();
    // Off the CPU, the old thread waits in the run queue if it can run, or
    // else for whatever will queue it. Its deadline counts either way,
    // because a thread that could run when queued may not by its turn
    // (another thread took its signal, and `next_runnable` passes it over).
    let me = &tasks.threads[left];
    if let Some(when) = me.deadline() {
        let soonest = SCHED.soonest.get().map_or(when, |soonest| soonest.min(when));
        SCHED.soonest.set(Some(soonest));
    }
    if me.can_run() {
        queue(left); // last, because it takes the table
    }
    // This comes after the table's last borrow, because a fault while
    // writing the program's memory enters the table. At a bad address the
    // tid is not written, as on Linux.
    if set_child_tid != 0 {
        user::write_if_mapped(set_child_tid, &tid);
    }
}

// ## Sleeps, and due alarms

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    wait_until(time::deadline(Some(time::timespec(req)?), absolute, clock as u32))?;
    Ok(0)
}

/// Send SIGALRM for each alarm that is due (alarms are kept in time.rs),
/// in the order they were set.
fn fire_alarms() {
    while let Some(pid) = time::take_due() {
        signal::send(pid, SIGALRM, None);
    }
}

// ## The one CPU

/// There is one CPU, CPU 0, written into a mask of whole longs.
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
