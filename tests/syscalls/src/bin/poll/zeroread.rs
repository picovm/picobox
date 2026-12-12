//! A read of 0 bytes from stdin with nothing come yet is 0 at once, not
//! a wait for input (stdin never written, as between commands).

use guest::linux::*;
use guest::{println, syscall3};

pub fn run() -> u64 {
    syscall3(__NR_alarm, 1, 0, 0);
    let mut buf = [0u8; 8];
    println!("a read of 0 bytes of stdin: {}", guest::read(0, &mut buf[..0]));
    0
}
