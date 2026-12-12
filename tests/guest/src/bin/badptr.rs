//! Bad pointers passed to syscalls: each returns EFAULT, as on Linux (the
//! kernel checks no pointers: the fault in it ends the syscall).

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

/// An address no mapping covers.
const BAD: u64 = 8;

fn main() -> u64 {
    let efault = |ret: i64| ret == -(EFAULT as i64);
    let clock = syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, BAD, 0);
    println!("clock_gettime into a bad pointer: EFAULT {}", efault(clock));
    let uname = syscall3(__NR_uname, BAD, 0, 0);
    println!("uname into a bad pointer: EFAULT {}", efault(uname));
    let (r, w) = guest::pipe(0);
    guest::write(w, b"abc");
    println!("read into a bad pointer: EFAULT {}", efault(syscall3(__NR_read, r, BAD, 3)));
    // exit's clear of the tid at a bad address: EFAULT here, then the exit
    // again (as glibc's _exit loops), which ends the thread.
    let pid = guest::fork();
    if pid == 0 {
        syscall3(__NR_set_tid_address, BAD, 0, 0);
        loop {
            syscall3(__NR_exit, 3, 0, 0);
        }
    }
    println!("exit with a bad clear_tid: status {:#x}", guest::wait(pid));
    let path = syscall3(__NR_access, 0, F_OK as u64, 0);
    println!("access to a NULL path: EFAULT {}", efault(path));
    0
}
