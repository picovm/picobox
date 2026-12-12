//! Every thread blocked for good: a child waits on a futex nobody wakes,
//! and its parent waits for it. The child is killed, so the parent sees
//! it end (SIGKILL); then the parent waits the same way, alone, and the
//! run ends as killed (137). Linux would wait forever, so this runs only
//! in the VM.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

fn wait_forever() {
    let word = 0u32;
    guest::syscall6(__NR_futex, &word as *const u32 as u64, FUTEX_WAIT as u64, 0, 0, 0, 0);
}

fn main() -> u64 {
    if guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0) == 0 {
        wait_forever();
        guest::exit(0);
    }
    let mut status = 0u32;
    guest::syscall6(__NR_wait4, u64::MAX, &raw mut status as u64, 0, 0, 0, 0);
    println!("the stuck child was killed: {}", status & 0x7f == SIGKILL);
    wait_forever();
    syscall3(__NR_exit, 0, 0, 0);
    0
}
