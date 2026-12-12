//! A lone thread yields under a 2 s alarm, as stress-ng does: each yield
//! lets 1 ms pass, so about 2,000 come before SIGALRM, not one.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

static mut FIRED: bool = false;

extern "C" fn fired(_sig: i32) {
    unsafe { FIRED = true };
}

fn main() -> u64 {
    guest::sigaction(SIGALRM, fired as *const () as u64, 0);
    syscall6(__NR_alarm, 2, 0, 0, 0, 0, 0);
    let mut yields = 0;
    while !unsafe { core::ptr::read_volatile(&raw const FIRED) } {
        syscall6(__NR_sched_yield, 0, 0, 0, 0, 0, 0);
        yields += 1;
    }
    println!("{yields}");
    0
}
