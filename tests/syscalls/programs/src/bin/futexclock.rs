//! A futex handoff moves the clock by its program's calls alone: a waiter
//! woken N times, each wake's retry handing over the answer, costs the
//! wake and the end of the waiter's wait, 20 µs a round, not the retry's
//! 10 µs more; the first clock read and the waiter's exit add 20 µs. A
//! vfork parent's retry, which takes
//! its child's pid, is free too: the clone, the child's exit and the clock
//! read are 30 µs. A sleep a signal's handler ends, EINTR, is charged
//! too: an alarm of 1 s, the sleep it ends, the handler's return and the
//! clock read take 1 s and 30 µs. In the VM only: the clock is virtual
//! (time.md).

#![no_std]
#![no_main]

use core::ptr::null_mut;
use guest::errno::EINTR;
use guest::linux::*;
use guest::{futex, monotonic, println, syscall3};

guest::entry!(main);

const ROUNDS: u32 = 100;
static mut STACK: [u64; 2048] = [0; 2048];
static mut WORD: u32 = 0;
static mut CHILD_STACK: [u64; 2048] = [0; 2048];

extern "C" fn child() {}

extern "C" fn nothing(_: i32) {}

extern "C" fn waiter() {
    for round in 0..ROUNDS {
        while unsafe { (&raw const WORD).read_volatile() } == round {
            futex(&raw const WORD, FUTEX_WAIT, round, 0);
        }
    }
}

fn main() -> u64 {
    guest::thread(&raw mut STACK, waiter);
    syscall3(__NR_sched_yield, 0, 0, 0); // it waits
    let start = monotonic();
    for round in 1..=ROUNDS {
        unsafe { (&raw mut WORD).write_volatile(round) };
        futex(&raw const WORD, FUTEX_WAKE, 1, 0); // the waiter runs, then waits again or exits
    }
    let end = monotonic();
    println!("{} rounds: {} us", ROUNDS, (end - start) / 1000);
    let flags = (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64;
    let top = unsafe { (&raw mut CHILD_STACK).add(1) } as u64;
    let start = monotonic();
    let pid = unsafe { guest::spawn(flags, top, null_mut(), null_mut(), child) };
    let end = monotonic();
    let reaped = syscall3(__NR_wait4, pid as u64, 0, 0);
    println!("vfork: {} us, its pid the child's: {}", (end - start) / 1000, reaped == pid);
    guest::sigaction(SIGALRM, nothing as *const () as u64, 0);
    let start = monotonic();
    syscall3(__NR_alarm, 1, 0, 0);
    let ten_s = [10u64, 0];
    let slept = syscall3(__NR_nanosleep, ten_s.as_ptr() as u64, 0, 0);
    let end = monotonic();
    println!(
        "a sleep the alarm ends: {} us, EINTR: {}",
        (end - start) / 1000,
        -slept == EINTR as i64
    );
    0
}
