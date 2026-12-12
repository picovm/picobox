//! An alarm due while the program makes syscalls that never block (a
//! loop of clock reads, each a syscall of 10 us of virtual time) fires at the first
//! syscall past it, not when the thread's slice is up: the handler marks
//! its run with a getpid, which the test finds in the trace.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

static mut FIRED: bool = false;

extern "C" fn fired(_sig: i32) {
    syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0);
    unsafe { FIRED = true };
}

fn main() -> u64 {
    guest::sigaction(SIGALRM, fired as *const () as u64, 0);
    syscall6(__NR_getppid, 0, 0, 0, 0, 0, 0); // the test's mark
    let hundred_us = [0u64, 0, 0, 100]; // it_interval, it_value: timevals
    syscall6(__NR_setitimer, ITIMER_REAL as u64, hundred_us.as_ptr() as u64, 0, 0, 0, 0);
    while !unsafe { core::ptr::read_volatile(&raw const FIRED) } {
        guest::monotonic();
    }
    syscall6(__NR_getppid, 0, 0, 0, 0, 0, 0); // the test's mark
    println!("the alarm fired");
    0
}
