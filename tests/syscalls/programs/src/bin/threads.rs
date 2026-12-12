//! Threads: one shares the memory and writes to it, then exits; the main
//! thread waits for it the way pthread_join does (a futex on the tid that
//! CLONE_CHILD_CLEARTID zeroes at exit). A futex wait nobody ends times out
//! (with no time to wait, at once; another thread's while this one sleeps,
//! which its sleep doesn't take for its own). A thread woken by FUTEX_WAKE
//! gets 0 and runs while its waker computes on (V8 hands its optimizing
//! compiler's work to a thread so). /proc/self/task's link
//! count is 2 and one per thread (Chrome's sandbox counts threads so), and
//! /proc/self/task/TID is there while that thread lives (Chrome's sandbox
//! waits for a stopped thread's to go). Threads share the process's fds:
//! one the thread opened, the main thread reads through; a fork's copy
//! doesn't see one opened after it. A sleeper wakes in its time while
//! another thread runs on, not before, though that thread's pipe writes
//! make it look again; an absolute sleep ends at its time, at once if
//! that has passed; and one for i64::MAX seconds (`sleep infinity`'s)
//! still sleeps when the process ends. A negative time to wait, or
//! nanoseconds past a second, is EINVAL. Waiters on one futex wake in the
//! order they waited, one whose timed wait ran out and waited again
//! behind one that waited meanwhile.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{futex, monotonic, println};

guest::entry!(main);

static mut SHARED: u64 = 0;
static mut OPENED: i64 = -1;
static mut TID: u32 = 0;
static mut STACK: [u64; 2048] = [0; 2048];
static mut STACK2: [u64; 2048] = [0; 2048];
static mut STACK3: [u64; 2048] = [0; 2048];
static mut STACK4: [u64; 2048] = [0; 2048];
static mut STACK5: [u64; 2048] = [0; 2048];
static mut STACK6: [u64; 2048] = [0; 2048];
static mut STACK7: [u64; 2048] = [0; 2048];
static mut STACK8: [u64; 2048] = [0; 2048];
static mut STACK9: [u64; 2048] = [0; 2048];
static mut STACK10: [u64; 2048] = [0; 2048];
static mut BLOCKED: u32 = 0;
static mut CAUGHT: u32 = 0;

extern "C" fn caught(_: i32) {
    unsafe { CAUGHT = 1 };
}

/// Blocks SIGUSR2, says so, and exits a while after (with the SIGUSR2
/// tkill'd at it pending).
extern "C" fn exits_blocking() {
    let usr2 = 1u64 << (SIGUSR2 - 1);
    guest::syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, &raw const usr2 as u64, 0, 8, 0, 0);
    unsafe { (&raw mut BLOCKED).write_volatile(1) };
    futex(&raw const BLOCKED, FUTEX_WAKE, 1, 0);
    let tenth = [0u64, 100_000_000];
    guest::syscall6(__NR_nanosleep, tenth.as_ptr() as u64, 0, 0, 0, 0, 0);
    guest::syscall3(__NR_exit, 0, 0, 0);
}

/// After its process's first thread has exited, a thread waits for SIGUSR1,
/// which was sent to the process while every thread blocked it.
extern "C" fn sigwaiter() {
    let tenth = [0u64, 100_000_000];
    guest::syscall6(__NR_nanosleep, tenth.as_ptr() as u64, 0, 0, 0, 0, 0);
    let (set, second) = (1u64 << (SIGUSR1 - 1), [1u64, 0]);
    let (set, timeout) = (&raw const set as u64, second.as_ptr() as u64);
    let got = guest::syscall6(__NR_rt_sigtimedwait, set, 0, timeout, 8, 0, 0);
    println!("a signal for the process outlives the thread it waited on: {got}");
    guest::syscall3(__NR_exit_group, 0, 0, 0);
}

/// Waits in sigtimedwait for SIGUSR1, which every thread blocks, before it
/// is sent to the process.
extern "C" fn timedwaiter() {
    let (set, five) = (1u64 << (SIGUSR1 - 1), [5u64, 0]);
    let (set, timeout) = (&raw const set as u64, five.as_ptr() as u64);
    let start = monotonic();
    let got = guest::syscall6(__NR_rt_sigtimedwait, set, 0, timeout, 8, 0, 0);
    let at_once = monotonic() - start < 1_000_000_000;
    println!("a sigtimedwait takes a signal sent as it waits: {got}, at once {at_once}");
    guest::syscall3(__NR_exit_group, 0, 0, 0);
}

/// Waits in sigsuspend for SIGUSR1, which every thread blocks and which was
/// sent to the process before this thread began.
extern "C" fn suspender() {
    let none = 0u64;
    let got = guest::syscall6(__NR_rt_sigsuspend, &raw const none as u64, 8, 0, 0, 0, 0);
    let caught = unsafe { (&raw const CAUGHT).read_volatile() };
    println!(
        "a sigsuspend ends for the exited thread's signal: {}",
        -got == EINTR as i64 && caught == 1
    );
    guest::syscall3(__NR_exit_group, 0, 0, 0);
}

/// The futex two threads wait on in turn, and whether each has woken.
static mut QUEUED: u32 = 0;
static mut RETRIED_WOKE: u32 = 0;
static mut LATER_WOKE: u32 = 0;
/// The steps of the two, each told to the other (`set`, `wait_for`), not
/// left to the host's scheduling: the retrier's wait timed out, the later
/// thread is about to wait, the retrier may wait again and is about to,
/// and how many have woken.
static mut TIMED_OUT: u32 = 0;
static mut LATER_READY: u32 = 0;
static mut AGAIN: u32 = 0;
static mut RETRIER_READY: u32 = 0;
static mut WOKEN: u32 = 0;
static mut GATE: u32 = 0;
/// The waiter is about to wait on GATE.
static mut WAITER_READY: u32 = 0;
static mut DONE: u32 = 0;
static mut SLEPT: u32 = 0;
/// How long the sleeper's 1 ms took, in ns.
static mut SLEPT_NS: u64 = 0;
static mut WOKE_FROM_FOREVER: u32 = 0;
/// What the waiter's first futex wait, and the timed waiter's, returned.
static mut WAKE_RET: i64 = 1;
static mut TIMED_RET: i64 = 1;

extern "C" fn sleeper() {
    let one_ms = [0u64, 1_000_000];
    let start = monotonic();
    guest::syscall6(__NR_nanosleep, one_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    unsafe { (&raw mut SLEPT_NS).write_volatile(monotonic() - start) };
    unsafe { (&raw mut SLEPT).write_volatile(1) };
}

extern "C" fn forever() {
    let forever = [i64::MAX as u64, 0];
    guest::syscall6(__NR_nanosleep, forever.as_ptr() as u64, 0, 0, 0, 0, 0);
    unsafe { (&raw mut WOKE_FROM_FOREVER).write_volatile(1) };
}

/// Waits until `set` has counted `word` up to `n`.
fn wait_for(word: *const u32, n: u32) {
    loop {
        let seen = unsafe { word.read_volatile() };
        if seen >= n {
            break;
        }
        futex(word, FUTEX_WAIT, seen, 0);
    }
}

/// One step on: only one thread counts each word at a time.
fn set(word: *mut u32) {
    unsafe { word.write_volatile(word.read_volatile() + 1) };
    futex(word, FUTEX_WAKE, 1, 0);
}

/// Waits 1 ms on QUEUED, times out, and once told, waits on it again.
extern "C" fn retrier() {
    let one_ms = [0u64, 1_000_000];
    futex(&raw const QUEUED, FUTEX_WAIT, 0, one_ms.as_ptr() as u64);
    set(&raw mut TIMED_OUT);
    wait_for(&raw const AGAIN, 1);
    set(&raw mut RETRIER_READY);
    futex(&raw const QUEUED, FUTEX_WAIT, 0, 0);
    unsafe { (&raw mut RETRIED_WOKE).write_volatile(1) };
    set(&raw mut WOKEN);
}

/// Waits on QUEUED once the retrier's wait timed out, before it waits again.
extern "C" fn later() {
    set(&raw mut LATER_READY);
    futex(&raw const QUEUED, FUTEX_WAIT, 0, 0);
    unsafe { (&raw mut LATER_WOKE).write_volatile(1) };
    set(&raw mut WOKEN);
}

extern "C" fn timed_waiter() {
    let word = 0u32;
    let one_ms = [0u64, 1_000_000];
    let ret = futex(&word, FUTEX_WAIT, 0, one_ms.as_ptr() as u64);
    unsafe { (&raw mut TIMED_RET).write_volatile(ret) };
}

extern "C" fn waiter() {
    set(&raw mut WAITER_READY);
    let first = futex(&raw const GATE, FUTEX_WAIT, 0, 0);
    unsafe { (&raw mut WAKE_RET).write_volatile(first) };
    while unsafe { (&raw const GATE).read_volatile() } == 0 {
        futex(&raw const GATE, FUTEX_WAIT, 0, 0);
    }
    unsafe { (&raw mut DONE).write_volatile(1) };
}

extern "C" fn child() {
    unsafe { SHARED = 42 };
    unsafe { OPENED = guest::open(c"data/hello.txt", O_RDONLY) };
}

/// /proc/self/task's link count: 2, and one per thread.
fn task_links() -> u64 {
    guest::stat(c"/proc/self/task/", 0).map_or(0, |st| st.st_nlink)
}

/// newfstatat of /proc/self/task/TID/ from an fd of /proc, as Chrome's
/// sandbox asks: 0 or an errno.
fn task_dir(tid: i64) -> i64 {
    let proc = guest::open(c"/proc/", O_RDONLY | O_DIRECTORY) as u64;
    let path = guest::path!("self/task/{tid}/");
    let path = path.cstr().as_ptr() as u64;
    let mut st: stat = unsafe { core::mem::zeroed() };
    let ret = guest::syscall4(__NR_newfstatat, proc, path, &raw mut st as u64, 0);
    guest::close(proc);
    ret
}

fn main() -> u64 {
    println!("/proc/self/task links, one thread: {}", task_links());
    let flags = guest::THREAD | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
    let top = unsafe { (&raw mut STACK).cast::<u64>().add(2048) } as u64;
    let tid = unsafe { guest::spawn(flags as u64, top, &raw mut TID, &raw mut TID, child) };
    println!("spawned: {}", tid > 0);
    // pthread_join: wait until the kernel zeroes TID at the thread's exit.
    loop {
        let t = unsafe { (&raw const TID).read_volatile() };
        if t == 0 {
            break;
        }
        futex(&raw const TID, FUTEX_WAIT, t, 0);
    }
    println!("joined, shared = {}", unsafe { SHARED });
    let mut buf = [0u8; 16];
    let n = guest::read(unsafe { OPENED } as u64, &mut buf);
    println!("read through the thread's fd: {:?}", core::str::from_utf8(&buf[..n.max(0) as usize]));
    // The fd is opened after the fork, so the child learns it by the pipe.
    let (r, w) = guest::pipe(0);
    let pid = guest::fork();
    if pid == 0 {
        let mut fd = [0u8; 8];
        guest::read(r, &mut fd);
        let fd = u64::from_le_bytes(fd);
        let none = -guest::syscall3(__NR_fcntl, fd, F_GETFD as u64, 0) == EBADF as i64;
        guest::exit(if none { 0 } else { 1 });
    }
    let after = guest::open(c"data/hello.txt", O_RDONLY);
    guest::write(w, &after.to_le_bytes());
    println!("a fork's copy lacks a later open: {}", guest::wait(pid) == 0);
    // Linux wakes a joiner before the thread's directory goes, so poll (as
    // Chrome does).
    let me = guest::syscall3(__NR_gettid, 0, 0, 0);
    let gone = (0..1000).any(|_| {
        guest::syscall3(__NR_sched_yield, 0, 0, 0);
        -task_dir(tid) == ENOENT as i64
    });
    println!("task dirs: mine {}, the joined thread's gone {gone}", task_dir(me));

    let word = 0u32;
    let one_second = [1u64, 0];
    let ret = futex(&word, FUTEX_WAIT, 0, one_second.as_ptr() as u64);
    println!("timed out: {}", -ret == ETIMEDOUT as i64);
    let none = [0u64, 0];
    let ret = futex(&word, FUTEX_WAIT, 0, none.as_ptr() as u64);
    println!("with no time to wait, at once: {}", -ret == ETIMEDOUT as i64);
    // Another thread's wait times out while this one sleeps.
    guest::thread(&raw mut STACK4, timed_waiter);
    guest::syscall3(__NR_sched_yield, 0, 0, 0); // it waits
    let ten_ms = [0u64, 10_000_000];
    let slept = guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    let timed = unsafe { (&raw const TIMED_RET).read_volatile() };
    println!(
        "another thread's timed out: {}, this one slept: {}",
        -timed == ETIMEDOUT as i64,
        slept == 0
    );

    // Wake a waiting thread, then compute without a syscall: it runs.
    guest::thread(&raw mut STACK2, waiter);
    wait_for(&raw const WAITER_READY, 1);
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0); // it waits
    println!("with the waiter too: {}", task_links());
    unsafe { (&raw mut GATE).write_volatile(1) };
    futex(&raw const GATE, FUTEX_WAKE, 1, 0);
    let ran = (0..100_000_000).any(|_| unsafe { (&raw const DONE).read_volatile() } == 1);
    println!("the woken thread ran while its waker computed: {ran}");
    let woke = unsafe { (&raw const WAKE_RET).read_volatile() };
    println!("its wait returned 0: {}", woke == 0);

    // A sleeper's time comes while this thread reads the clock (a syscall
    // each here, which moves virtual time on) and writes a pipe (each write
    // an event the sleeper looks again at): it wakes, though the threads
    // never all wait, and not before its time.
    guest::thread(&raw mut STACK, sleeper);
    let (rx, tx) = guest::pipe(0);
    let start = monotonic();
    let slept = || unsafe { (&raw const SLEPT).read_volatile() } == 1;
    while !slept() && monotonic() - start < 100_000_000 {
        guest::write(tx, b"x");
        guest::syscall3(__NR_sched_yield, 0, 0, 0); // the sleeper looks again
        guest::read(rx, &mut [0]);
    }
    println!("a sleeper woke while another thread ran: {}", slept());
    let slept_ns = unsafe { (&raw const SLEPT_NS).read_volatile() };
    println!("and slept its 1 ms: {}", slept_ns >= 1_000_000);

    // An absolute sleep (CPython's time.sleep): one already past returns at
    // once, one on the wall clock ends at its time there.
    let realtime = || {
        let mut ts = [0u64; 2];
        guest::syscall3(__NR_clock_gettime, CLOCK_REALTIME as u64, ts.as_mut_ptr() as u64, 0);
        ts[0] * 1_000_000_000 + ts[1]
    };
    let until = |clock: u32, ns: u64| {
        let ts = [ns / 1_000_000_000, ns % 1_000_000_000];
        let abs = TIMER_ABSTIME as u64;
        guest::syscall4(__NR_clock_nanosleep, clock as u64, abs, ts.as_ptr() as u64, 0)
    };
    let past = until(CLOCK_MONOTONIC, 0) == 0 && until(CLOCK_REALTIME, 1_000_000_000) == 0;
    let target = realtime() + 1_000_000;
    let on_time = until(CLOCK_REALTIME, target) == 0 && realtime() >= target;
    println!("absolute sleeps: a past one returns {past}, a wall-clock one at its time {on_time}");

    // select's microseconds past a second are seconds on Linux.
    let einval = |r: i64| -r == EINVAL as i64;
    let all = [([-1i64 as u64, 0], true), ([0, 1_000_000_000], false)].iter().all(|(t, tv)| {
        let t = t.as_ptr() as u64;
        einval(guest::syscall6(__NR_nanosleep, t, 0, 0, 0, 0, 0))
            && einval(futex(&word, FUTEX_WAIT, 0, t))
            && einval(guest::syscall6(__NR_ppoll, 0, 0, t, 0, 8, 0))
            && (!tv || einval(guest::syscall6(__NR_select, 0, 0, 0, 0, t, 0)))
    });
    println!("negative times, or past a second's ns, EINVAL: {all}");

    // FIFO: the retrier waited first, but its second wait came after the
    // later thread's. Only the step from a thread's word to its wait is
    // left to the host, 10 ms for a few instructions.
    guest::thread(&raw mut STACK5, retrier);
    wait_for(&raw const TIMED_OUT, 1);
    guest::thread(&raw mut STACK6, later);
    wait_for(&raw const LATER_READY, 1);
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    set(&raw mut AGAIN);
    wait_for(&raw const RETRIER_READY, 1);
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    let woke = || unsafe {
        ((&raw const RETRIED_WOKE).read_volatile(), (&raw const LATER_WOKE).read_volatile())
    };
    let first = futex(&raw const QUEUED, FUTEX_WAKE, 1, 0);
    wait_for(&raw const WOKEN, 1);
    let after_first = woke();
    let second = futex(&raw const QUEUED, FUTEX_WAKE, 1, 0);
    wait_for(&raw const WOKEN, 2);
    println!(
        "one futex's waiters in turn: woke {first} then {second}, (retrier, later) {:?} then {:?}",
        after_first,
        woke()
    );

    guest::thread(&raw mut STACK3, forever);
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    let woke = unsafe { (&raw const WOKE_FROM_FOREVER).read_volatile() } == 1;
    println!("a sleep for i64::MAX seconds still sleeps: {}", !woke);
    // A signal for the process, blocked by every thread, waits on one of
    // them; that thread exits, and another takes the signal (it had gone
    // with the thread, and a sigwait for it waited for good).
    let pid = guest::fork();
    if pid == 0 {
        let usr1 = 1u64 << (SIGUSR1 - 1);
        guest::syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, &raw const usr1 as u64, 0, 8, 0, 0);
        guest::thread(&raw mut STACK7, sigwaiter);
        let me = guest::syscall3(__NR_getpid, 0, 0, 0) as u64;
        guest::syscall3(__NR_kill, me, SIGUSR1 as u64, 0);
        guest::syscall3(__NR_exit, 0, 0, 0);
    }
    guest::wait(pid);
    // The same, sent while the other thread waits in sigtimedwait (the
    // signal on the sender's thread, the first, as every thread blocks it).
    let pid = guest::fork();
    if pid == 0 {
        let usr1 = 1u64 << (SIGUSR1 - 1);
        guest::syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, &raw const usr1 as u64, 0, 8, 0, 0);
        guest::thread(&raw mut STACK10, timedwaiter);
        let hundredth = [0u64, 10_000_000];
        guest::syscall6(__NR_nanosleep, hundredth.as_ptr() as u64, 0, 0, 0, 0, 0);
        let me = guest::syscall3(__NR_getpid, 0, 0, 0) as u64;
        guest::syscall3(__NR_kill, me, SIGUSR1 as u64, 0);
        let ten = [10u64, 0];
        guest::syscall6(__NR_nanosleep, ten.as_ptr() as u64, 0, 0, 0, 0, 0);
    }
    guest::wait(pid);
    // The same, the other thread already in sigsuspend as the first exits:
    // the signal handed on ends its wait (the thread was left waiting).
    let pid = guest::fork();
    if pid == 0 {
        guest::sigaction(SIGUSR1, caught as *const () as u64, 0);
        let usr1 = 1u64 << (SIGUSR1 - 1);
        guest::syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, &raw const usr1 as u64, 0, 8, 0, 0);
        let me = guest::syscall3(__NR_getpid, 0, 0, 0) as u64;
        guest::syscall3(__NR_kill, me, SIGUSR1 as u64, 0);
        guest::thread(&raw mut STACK9, suspender);
        let hundredth = [0u64, 10_000_000];
        guest::syscall6(__NR_nanosleep, hundredth.as_ptr() as u64, 0, 0, 0, 0, 0);
        guest::syscall3(__NR_exit, 0, 0, 0);
    }
    guest::wait(pid);
    // A signal tkill'd at a thread (glibc's pthread_cancel's SIGCANCEL is
    // one) that exits with it pending goes with it, as Linux's: no other
    // thread gets it.
    let pid = guest::fork();
    if pid == 0 {
        guest::sigaction(SIGUSR2, caught as *const () as u64, 0);
        let tid = guest::thread(&raw mut STACK8, exits_blocking);
        wait_for(&raw const BLOCKED, 1);
        let me = guest::syscall3(__NR_getpid, 0, 0, 0) as u64;
        guest::syscall3(__NR_tgkill, me, tid as u64, SIGUSR2 as u64);
        let half = [0u64, 500_000_000];
        guest::syscall6(__NR_nanosleep, half.as_ptr() as u64, 0, 0, 0, 0, 0);
        let got = unsafe { (&raw const CAUGHT).read_volatile() } == 1;
        println!("a signal tkill'd at a thread that exits reaches another: {got}");
        guest::syscall3(__NR_exit_group, 0, 0, 0);
    }
    guest::wait(pid);
    guest::syscall3(__NR_exit_group, 0, 0, 0); // and ends with the process
    0
}
