//! Every thread blocked for good: a child waits on a futex nobody wakes,
//! and its parent waits for it. The child is killed, so the parent sees
//! it end (SIGKILL), also when the stuck thread is not the child's first
//! (which has exited, as pthread_exit leaves a process); then the parent
//! waits the same way, alone, and the run ends as killed (137). Linux
//! would wait forever, so this runs only in the VM.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];

extern "C" fn waiter() {
    wait_forever();
}

fn wait_forever() {
    let word = 0u32;
    guest::futex(&word, FUTEX_WAIT, 0, 0);
}

fn main() -> u64 {
    if guest::fork() == 0 {
        wait_forever();
        guest::exit(0);
    }
    let status = guest::wait(-1);
    println!("the stuck child was killed: {}", status & 0x7f == SIGKILL);
    if guest::fork() == 0 {
        guest::thread(&raw mut STACK, waiter);
        guest::exit(0); // this thread only: the waiter is left
    }
    let status = guest::wait(-1);
    println!("with its first thread gone: {}", status & 0x7f == SIGKILL);
    wait_forever();
    syscall3(__NR_exit, 0, 0, 0);
    0
}
