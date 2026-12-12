//! A read of 0 bytes from stdin with nothing come yet is 0 at once, as
//! Linux's, not a wait for input (the test runs it with stdin never
//! written, a live environment's between commands). If it waits, the
//! alarm ends it natively; in the VM, whose clock stands still in the idle
//! wait (`NothingYet`'s `now`), the tier's timeout does.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

fn main() -> u64 {
    syscall3(__NR_alarm, 1, 0, 0);
    let mut buf = [0u8; 8];
    println!("a read of 0 bytes of stdin: {}", guest::read(0, &mut buf[..0]));
    0
}
