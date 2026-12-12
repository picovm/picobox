//! A futex wait without a timeout that a handler with SA_RESTART
//! interrupts runs again after it: a wake that comes later, the word
//! unchanged, ends it with 0, and the wake counts it.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{futex, println, syscall3};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut WORD: u32 = 0;
static mut GOT: i64 = 1;
static mut DONE: u32 = 0;
static mut CAUGHT: u32 = 0;

extern "C" fn count(_: i32) {
    unsafe { (&raw mut CAUGHT).write_volatile(CAUGHT + 1) };
}

extern "C" fn waiter() {
    let got = futex(&raw const WORD, FUTEX_WAIT, 0, 0);
    unsafe { (&raw mut GOT).write_volatile(got) };
    unsafe { (&raw mut DONE).write_volatile(1) };
}

/// 10 ms, so the waiter is in its wait.
fn nap() {
    let ten_ms = [0u64, 10_000_000];
    syscall3(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0);
}

fn main() -> u64 {
    guest::sigaction(SIGUSR1, count as *const () as u64, SA_RESTART);
    let tid = guest::thread(&raw mut STACK, waiter);
    nap();
    let me = syscall3(__NR_getpid, 0, 0, 0);
    syscall3(__NR_tgkill, me as u64, tid as u64, SIGUSR1 as u64);
    nap();
    let woke = futex(&raw const WORD, FUTEX_WAKE, 1, 0);
    while unsafe { (&raw const DONE).read_volatile() } == 0 {
        nap();
    }
    let (got, caught) = unsafe { ((&raw const GOT).read_volatile(), CAUGHT) };
    println!("the wait: {got}, the handler ran: {}, woken: {woke}", caught == 1);
    0
}
