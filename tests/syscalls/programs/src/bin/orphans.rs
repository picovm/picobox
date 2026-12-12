//! An orphan that ended before its parent did is pid 1's to reap at once,
//! its grandparent still alive: pid 1 waits for any child while its child
//! A lives on, and A's child B ends after its own child C has, unreaped.
//! Runs only in the VM, where it is pid 1.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

fn main() -> u64 {
    let a = guest::fork();
    if a == 0 {
        if guest::fork() == 0 {
            let c = guest::fork();
            if c == 0 {
                guest::exit(3);
            }
            // C ended, left a zombie (WNOWAIT), as B ends.
            let mut info = [0u8; 128];
            let flags = (WEXITED | WNOWAIT) as u64;
            syscall4(__NR_waitid, P_PID as u64, c as u64, info.as_mut_ptr() as u64, flags);
            guest::exit(0);
        }
        loop {
            syscall3(__NR_pause, 0, 0, 0);
        }
    }
    let mut status = 0u32;
    let reaped = syscall4(__NR_wait4, u64::MAX, (&raw mut status) as u64, 0, 0);
    println!("reaped an orphan: {}, its exit code {}", reaped != a, status >> 8);
    syscall3(__NR_kill, a as u64, SIGKILL as u64, 0);
    println!("A killed by {}", guest::wait(a) & 0x7f);
    0
}
