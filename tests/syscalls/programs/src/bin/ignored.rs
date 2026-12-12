//! A futex wait with a timeout, through signals it ignores: a thread
//! waits 100 ms on a word nobody changes while the main thread, which
//! blocks SIGCHLD, so that its children's go to the waiter, forks one
//! every 60 ms. The wait times out at its time, not each signal's 100 ms
//! later.

#![no_std]
#![no_main]

use guest::errno::ETIMEDOUT;
use guest::linux::*;
use guest::{futex, println, syscall3};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut GOT: i64 = 1;
static mut WAITED: u64 = 0;

fn monotonic() -> u64 {
    let mut ts = [0u64; 2];
    syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, ts.as_mut_ptr() as u64, 0);
    ts[0] * 1_000_000_000 + ts[1]
}

extern "C" fn waiter() {
    let word = 0u32;
    let timeout = [0u64, 100_000_000];
    let start = monotonic();
    let got = futex(&word, FUTEX_WAIT, 0, timeout.as_ptr() as u64);
    unsafe { (&raw mut WAITED).write_volatile(monotonic() - start) };
    unsafe { (&raw mut GOT).write_volatile(got) };
}

fn main() -> u64 {
    guest::thread(&raw mut STACK, waiter);
    let chld = 1u64 << (SIGCHLD - 1);
    guest::syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, (&raw const chld) as u64, 0, 8, 0, 0);
    syscall3(__NR_sched_yield, 0, 0, 0); // it waits
    let sixty_ms = [0u64, 60_000_000];
    for _ in 0..5 {
        if guest::fork() == 0 {
            guest::exit(0); // its SIGCHLD goes to the waiter
        }
        guest::syscall6(__NR_nanosleep, sixty_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    }
    let (got, waited) =
        unsafe { ((&raw const GOT).read_volatile(), (&raw const WAITED).read_volatile()) };
    println!("timed out: {}, at its time: {}", -got == ETIMEDOUT as i64, waited < 200_000_000);
    0
}
