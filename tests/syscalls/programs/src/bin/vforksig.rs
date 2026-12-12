//! A signal sent to a vfork parent while its child runs waits for the
//! child's exit: the parent's clone returns once, with the child's pid,
//! and then the handler runs (a parent run again early would make a
//! second child). The child sends it, then sleeps, so the parent could
//! run meanwhile.

#![no_std]
#![no_main]

use core::ptr::null_mut;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut CHILDREN: u32 = 0;
static mut HANDLED: u32 = 0;

extern "C" fn handler(_: i32) {
    unsafe { (&raw mut HANDLED).write_volatile(HANDLED + 1) };
}

extern "C" fn child() {
    unsafe { (&raw mut CHILDREN).write_volatile(CHILDREN + 1) };
    let parent = syscall3(__NR_getppid, 0, 0, 0);
    syscall3(__NR_kill, parent as u64, SIGUSR1 as u64, 0);
    let ten_ms = [0u64, 10_000_000];
    syscall3(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0);
}

fn main() -> u64 {
    guest::sigaction(SIGUSR1, handler as *const () as u64, 0);
    let flags = (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64;
    let top = unsafe { (&raw mut STACK).add(1) } as u64;
    let pid = unsafe { guest::spawn(flags, top, null_mut(), null_mut(), child) };
    let status = guest::wait(pid);
    println!("the child ran once: {}", unsafe { (&raw const CHILDREN).read_volatile() } == 1);
    println!("the handler ran once: {}", unsafe { (&raw const HANDLED).read_volatile() } == 1);
    println!("the child's status: {status:#x}");
    0
}
