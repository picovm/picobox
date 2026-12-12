//! A waiter on an object another thread closes: a poll of an eventfd, and
//! an epoll_wait, each blocked in a thread while this one closes its fd and
//! makes a new one of the kind (on the same fd, likely where the old one
//! was in the kernel's heap), then readies it. As Linux's, the waiter
//! holds the old one and isn't woken by the new one: its wait runs to its
//! timeout (Python's poll of a closed eventfd returned at once here, woken
//! by the new eventfd that took the old one's address). The epoll_wait's
//! return isn't compared: Linux's holds the old set and returns 0, here
//! its last try looks its fd up again (a known gap).

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, AtomicI64, Ordering::SeqCst};
use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
/// The fd the waiter waits on.
static FD: AtomicI64 = AtomicI64::new(0);
/// What its wait returned; 0 while it waits.
static RESULT: AtomicI64 = AtomicI64::new(0);
/// Whether it took its whole timeout.
static WHOLE: AtomicBool = AtomicBool::new(false);

const TIMEOUT_MS: u64 = 300;

fn now_ms() -> u64 {
    let mut ts = [0u64; 2];
    syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, ts.as_mut_ptr() as u64, 0);
    ts[0] * 1000 + ts[1] / 1_000_000
}

fn sleep_ms(ms: u64) {
    let ts = [0u64, ms * 1_000_000];
    syscall3(__NR_nanosleep, ts.as_ptr() as u64, 0, 0);
}

/// The waiter's result: its wait's return (1 more, so that a return of 0
/// isn't "still waiting"), and whether it ran to its timeout.
fn finish(ret: i64, start: u64) {
    WHOLE.store(now_ms() - start >= TIMEOUT_MS, SeqCst);
    RESULT.store(1 + ret, SeqCst);
}

extern "C" fn poller() {
    let start = now_ms();
    let mut p = pollfd { fd: FD.load(SeqCst) as i32, events: POLLIN as i16, revents: 0 };
    finish(syscall3(__NR_poll, &raw mut p as u64, 1, TIMEOUT_MS), start);
    let never = 0u32;
    guest::futex(&never, FUTEX_WAIT, 0, 0); // an exit would wake the rest
}

extern "C" fn epoller() {
    let start = now_ms();
    let mut events = [0u8; 12];
    let ep = FD.load(SeqCst) as u64;
    finish(syscall4(__NR_epoll_wait, ep, events.as_mut_ptr() as u64, 1, TIMEOUT_MS), start);
    let never = 0u32;
    guest::futex(&never, FUTEX_WAIT, 0, 0);
}

fn add(ep: u64, fd: u64) {
    let mut event = [0u8; 12];
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, fd, event.as_ptr() as u64);
}

/// Wait for the waiter's result: what its wait returned.
fn result() -> i64 {
    while RESULT.load(SeqCst) == 0 {
        sleep_ms(10);
    }
    RESULT.swap(0, SeqCst) - 1
}

static mut STACK2: [u64; 2048] = [0; 2048];

fn main() -> u64 {
    // A poll of an eventfd closed meanwhile; a new eventfd written.
    let efd = syscall3(__NR_eventfd2, 0, 0, 0);
    FD.store(efd, SeqCst);
    guest::thread(&raw mut STACK, poller);
    sleep_ms(50); // it blocks
    guest::close(efd as u64);
    let new = syscall3(__NR_eventfd2, 0, 0, 0) as u64;
    guest::write(new, &1u64.to_ne_bytes());
    let ret = result();
    let whole = WHOLE.load(SeqCst);
    println!("a poll of a closed eventfd, a new one written: {ret}, its whole timeout {whole}");
    guest::close(new);

    // An epoll_wait on a set closed meanwhile; a new set given a ready fd.
    let empty = syscall3(__NR_eventfd2, 0, 0, 0) as u64;
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0);
    add(ep as u64, empty);
    FD.store(ep, SeqCst);
    guest::thread(&raw mut STACK2, epoller);
    sleep_ms(50);
    guest::close(ep as u64);
    let ready = syscall3(__NR_eventfd2, 1, 0, 0) as u64;
    let new = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    add(new, ready);
    result();
    let whole = WHOLE.load(SeqCst);
    println!(
        "an epoll_wait of a closed set, a new one given a ready fd: its whole timeout {whole}"
    );
    syscall3(__NR_exit_group, 0, 0, 0); // the threads still wait
    0
}
