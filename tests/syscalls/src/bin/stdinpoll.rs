//! stdin, two bytes written and its writer left open (the test's `Piped`):
//! a poll finds it readable, a read takes both, and a poll then waits out
//! its timeout, as nothing more comes.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

/// How many of stdin's pollfds are readable within `ms` (-1: no limit).
fn readable(ms: i64) -> i64 {
    let mut pfd = pollfd { fd: 0, events: POLLIN as i16, revents: 0 };
    syscall3(__NR_poll, &raw mut pfd as u64, 1, ms as u64)
}

fn main() -> u64 {
    println!("readable: {}", readable(-1));
    let mut buf = [0u8; 16];
    println!("read: {}", guest::read(0, &mut buf));
    println!("readable again: {}", readable(100));
    0
}
