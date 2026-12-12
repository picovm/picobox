//! A lone thread yields in a loop under a 2 s alarm: each yield with
//! nothing else to run lets 1 ms of virtual time pass (`sched::idle`), so
//! about 2,000 yields come before SIGALRM, not one (stress-ng's link
//! stressor yields so, under its one-day alarm).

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
