//! A futex waiter a signal it ignores interrupts (SIGCHLD, which the main
//! thread blocks, so it goes to the waiter): the waiter looks at the word
//! again, finds it changed (EAGAIN), and goes on, a waiter no more, so a
//! FUTEX_WAKE on the word after that finds none (and doesn't end its
//! syscall a second time). As on Linux, which wakes the waiter for the
//! signal (queued, as the main thread blocks it), drops it, and restarts
//! the wait, which finds the word changed. In the VM only: natively the
//! waiter has most often not begun its wait when the word changes.

#![no_std]
#![no_main]

use guest::errno::EAGAIN;
use guest::linux::*;
use guest::{futex, println, syscall3};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut WORD: u32 = 0;
static mut GOT: i64 = 1;
static mut AFTER: u32 = 0;

extern "C" fn waiter() {
    let got = futex(&raw const WORD, FUTEX_WAIT, 0, 0);
    unsafe { (&raw mut GOT).write_volatile(got) };
    let pid = syscall3(__NR_getpid, 0, 0, 0);
    unsafe { (&raw mut AFTER).write_volatile((pid > 0) as u32) };
}

fn main() -> u64 {
    let chld = 1u64 << (SIGCHLD - 1);
    guest::thread(&raw mut STACK, waiter);
    guest::syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, (&raw const chld) as u64, 0, 8, 0, 0);
    syscall3(__NR_sched_yield, 0, 0, 0); // it waits
    unsafe { (&raw mut WORD).write_volatile(1) }; // and no wake for it
    if guest::fork() == 0 {
        guest::exit(0); // its SIGCHLD goes to the waiter
    }
    let ten_ms = [0u64, 10_000_000];
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0); // the waiter runs
    guest::wait(-1);
    let woken = futex(&raw const WORD, FUTEX_WAKE, 1, 0);
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    let got = unsafe { (&raw const GOT).read_volatile() };
    let after = unsafe { (&raw const AFTER).read_volatile() };
    println!("the waiter got EAGAIN: {}", -got == EAGAIN as i64);
    println!("the wake found no waiter: {}", woken == 0);
    println!("and the waiter's next syscall ran: {}", after == 1);
    0
}
