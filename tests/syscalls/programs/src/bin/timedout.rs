//! A poll that times out while another thread runs on: a thread polls an
//! empty pipe for 100 us, and the main thread makes syscalls past that and
//! on, between two markers (getppid), without blocking. The timed-out
//! thread waits its turn, and the test checks the main thread's syscalls
//! meanwhile don't each look at every thread's deadline again.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut EMPTY: u64 = 0;

extern "C" fn poller() {
    let mut poll = pollfd { fd: unsafe { EMPTY } as i32, events: POLLIN as i16, revents: 0 };
    let timeout = [0u64, 100_000];
    guest::syscall6(__NR_ppoll, (&raw mut poll) as u64, 1, timeout.as_ptr() as u64, 0, 8, 0);
}

fn main() -> u64 {
    let (empty, _writer) = guest::pipe(0);
    unsafe { EMPTY = empty };
    guest::thread(&raw mut STACK, poller);
    syscall3(__NR_sched_yield, 0, 0, 0); // the poller polls, and waits
    syscall3(__NR_getppid, 0, 0, 0);
    // Past its deadline (a clock read moves virtual time 1 us), then on:
    // fewer syscalls in all than a thread makes before it must yield.
    let mut ts = [0u64; 2];
    for _ in 0..200 {
        syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, ts.as_mut_ptr() as u64, 0);
    }
    for _ in 0..300 {
        syscall3(__NR_getpid, 0, 0, 0);
    }
    syscall3(__NR_getppid, 0, 0, 0);
    println!("done");
    0
}
