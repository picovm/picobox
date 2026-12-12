//! An alarm too far off to come (tv_sec i64::MAX) is no deadline: with
//! every thread blocked on it, the run ends as killed (137). Linux would
//! wait forever, so this runs only in the VM.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

fn main() -> u64 {
    println!("set");
    if guest::fork() == 0 {
        let far = [0u64, 0, i64::MAX as u64, 0]; // it_interval, it_value
        syscall6(__NR_setitimer, ITIMER_REAL as u64, far.as_ptr() as u64, 0, 0, 0, 0);
        syscall6(__NR_pause, 0, 0, 0, 0, 0, 0);
        guest::exit(0);
    }
    println!("the child ended: status {:#x}", guest::wait(-1));
    0
}
