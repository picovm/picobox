//! Threads: one shares the memory and writes to it, then exits; the main
//! thread waits for it the way pthread_join does (a futex on the tid that
//! CLONE_CHILD_CLEARTID zeroes at exit). A futex wait nobody ends times out.
//! A thread woken by FUTEX_WAKE runs while its waker computes on (V8 hands
//! its optimizing compiler's work to a thread so). /proc/self/task's link
//! count is 2 and one per thread (Chrome's sandbox counts threads so), and
//! /proc/self/task/TID is there while that thread lives (Chrome's sandbox
//! waits for a stopped thread's to go).

#![no_std]
#![no_main]

use core::ptr::null_mut;
use guest::errno::*;
use guest::linux::*;
use guest::println;

guest::entry!(main);

static mut SHARED: u64 = 0;
static mut TID: u32 = 0;
static mut STACK: [u64; 2048] = [0; 2048];
static mut STACK2: [u64; 2048] = [0; 2048];
static mut GATE: u32 = 0;
static mut DONE: u32 = 0;

extern "C" fn waiter() {
    while unsafe { (&raw const GATE).read_volatile() } == 0 {
        futex(&raw const GATE, FUTEX_WAIT, 0, 0);
    }
    unsafe { (&raw mut DONE).write_volatile(1) };
}

extern "C" fn child() {
    unsafe { SHARED = 42 };
}

fn futex(addr: *const u32, op: u32, val: u32, timeout: u64) -> i64 {
    guest::syscall6(__NR_futex, addr as u64, op as u64, val as u64, timeout, 0, 0)
}

/// /proc/self/task's link count: 2, and one per thread.
fn task_links() -> u64 {
    guest::stat(c"/proc/self/task/", 0).map_or(0, |st| st.st_nlink)
}

/// newfstatat of /proc/self/task/TID/ from an fd of /proc, as Chrome's
/// sandbox asks: 0 or an errno.
fn task_dir(tid: i64) -> i64 {
    let proc = guest::open(c"/proc/", O_RDONLY | O_DIRECTORY) as u64;
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut n = tid;
    while i == digits.len() || n > 0 {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    let mut path = [0u8; 40];
    let len = 10 + 20 - i;
    path[..10].copy_from_slice(b"self/task/");
    path[10..len].copy_from_slice(&digits[i..]);
    path[len] = b'/';
    let mut st: stat = unsafe { core::mem::zeroed() };
    let ret = guest::syscall4(__NR_newfstatat, proc, path.as_ptr() as u64, &raw mut st as u64, 0);
    guest::close(proc);
    ret
}

fn main() -> u64 {
    println!("/proc/self/task links, one thread: {}", task_links());
    let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM;
    let flags = flags | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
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

    // Wake a waiting thread, then compute without a syscall: it runs.
    let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM;
    let top = unsafe { (&raw mut STACK2).cast::<u64>().add(2048) } as u64;
    unsafe { guest::spawn(flags as u64, top, null_mut(), null_mut(), waiter) };
    let ten_ms = [0u64, 10_000_000];
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0); // it waits
    println!("with the waiter too: {}", task_links());
    unsafe { (&raw mut GATE).write_volatile(1) };
    futex(&raw const GATE, FUTEX_WAKE, 1, 0);
    let ran = (0..100_000_000).any(|_| unsafe { (&raw const DONE).read_volatile() } == 1);
    println!("the woken thread ran while its waker computed: {ran}");
    0
}
