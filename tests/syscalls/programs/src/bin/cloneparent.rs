//! A clone with CLONE_PARENT makes a sibling, not a child: its parent is
//! its caller's, which reaps it, and the caller has no child to wait for.
//! With an argument, pid 1 (in the VM; natively, a child of the harness)
//! clones so: EINVAL, as pid 1 has no parent to give, so against fixed text.

#![no_std]
#![no_main]

use guest::errno::ECHILD;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

fn main() -> u64 {
    let me = syscall3(__NR_getpid, 0, 0, 0);
    if guest::args().nth(1).is_some() {
        let flags = (CLONE_PARENT | SIGCHLD) as u64;
        println!("CLONE_PARENT by pid {me}: {}", syscall3(__NR_clone, flags, 0, 0));
        return 0;
    }
    let caller = guest::fork();
    if caller == 0 {
        let sibling = syscall3(__NR_clone, (CLONE_PARENT | SIGCHLD) as u64, 0, 0);
        if sibling == 0 {
            // Its code says whether its parent is its caller's (7) or not (8).
            let parent = syscall3(__NR_getppid, 0, 0, 0);
            guest::exit(if parent == me { 7 } else { 8 });
        }
        let none = -syscall3(__NR_wait4, u64::MAX, 0, 0) == ECHILD as i64;
        println!("the caller has no child: {none}");
        guest::exit(3);
    }
    let mut codes = [guest::wait(-1) >> 8, guest::wait(-1) >> 8];
    codes.sort_unstable();
    println!("reaped, their codes: {codes:?}");
    0
}
