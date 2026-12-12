//! A parent and its child hand off over two pipes, the child polling its
//! pipe with a zero-timeout select until the parent writes, as LMbench's
//! benchmp child does while its parent sets up; the child prints the most
//! empty polls any handoff took. First, alone, the parent polls its empty
//! pipe 100 times and prints the microseconds they took
//! (syscalls.rs's `a_zero_timeout_poll_lets_others_run`).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{exit, fork, monotonic, pipe, println, read, syscall6, wait, write};

guest::entry!(main);

const ROUNDS: usize = 20;

/// select on `fd` for reading, with a zero timeout: whether it is ready.
fn is_ready(fd: u64) -> bool {
    let mut set = [0u64; 16];
    set[fd as usize / 64] |= 1 << (fd % 64);
    let tv = [0u64; 2];
    let n = syscall6(__NR_select, fd + 1, set.as_mut_ptr() as u64, 0, 0, tv.as_ptr() as u64, 0);
    n == 1
}

fn main() -> u64 {
    let (ping_read, ping_write) = pipe(0);
    let (pong_read, pong_write) = pipe(0);
    let start = monotonic();
    for _ in 0..100 {
        is_ready(ping_read);
    }
    println!("{}", (monotonic() - start) / 1000);
    let child = fork();
    if child == 0 {
        let mut most = 0;
        for _ in 0..ROUNDS {
            let mut empty = 0;
            while !is_ready(ping_read) {
                empty += 1;
            }
            most = most.max(empty);
            read(ping_read, &mut [0; 1]);
            write(pong_write, &[0; 1]);
        }
        println!("{most}");
        exit(0);
    }
    for _ in 0..ROUNDS {
        write(ping_write, &[0; 1]);
        read(pong_read, &mut [0; 1]);
    }
    wait(child);
    0
}
