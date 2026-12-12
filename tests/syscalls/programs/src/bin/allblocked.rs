//! Every thread blocked for good: a child waits on a futex nobody wakes,
//! and its parent waits for it. The run ends, as killed (137). Linux would
//! wait forever, so this runs only in the VM.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::println;

guest::entry!(main);

fn main() -> u64 {
    println!("stuck");
    if guest::fork() == 0 {
        let word = 0u32;
        guest::futex(&word, FUTEX_WAIT, 0, 0);
        guest::exit(0);
    }
    guest::wait(-1);
    println!("not reached");
    0
}
