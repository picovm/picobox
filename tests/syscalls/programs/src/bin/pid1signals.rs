//! pid 1 is spared a signal that would end it by default, sent while it
//! runs or while blocked and then unblocked, as Linux spares a namespace's
//! init; a fault still ends it. Runs only in the VM, where it is pid 1.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

fn main() -> u64 {
    let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64;
    syscall6(__NR_kill, me, SIGTERM as u64, 0, 0, 0, 0);
    println!("pid {me}: spared SIGTERM");
    let term = 1u64 << (SIGTERM - 1);
    syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, (&raw const term) as u64, 0, 8, 0, 0);
    syscall6(__NR_kill, me, SIGTERM as u64, 0, 0, 0, 0);
    syscall6(__NR_rt_sigprocmask, SIG_UNBLOCK as u64, (&raw const term) as u64, 0, 8, 0, 0);
    println!("spared it blocked, then unblocked");
    unsafe { core::ptr::read_volatile(core::ptr::null::<u64>()) };
    println!("not reached");
    0
}
