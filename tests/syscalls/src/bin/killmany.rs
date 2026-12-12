//! A thousand children, each runnable (spinning on getpid), all sent
//! SIGKILL before any runs again: each ends as it is switched to, one
//! after another, and the parent reaps them all.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

const CHILDREN: usize = 1000;

fn main() -> u64 {
    let mut pids = [0i64; CHILDREN];
    for pid in &mut pids {
        *pid = guest::fork();
        if *pid == 0 {
            loop {
                syscall3(__NR_getpid, 0, 0, 0);
            }
        }
    }
    for &pid in &pids {
        syscall3(__NR_kill, pid as u64, SIGKILL as u64, 0);
    }
    let killed = pids.iter().filter(|&&pid| guest::wait(pid) == SIGKILL).count();
    println!("{killed} of {CHILDREN} killed");
    0
}
