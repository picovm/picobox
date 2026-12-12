//! A futex wait with a timeout, through signals it ignores: a thread
//! waits 100 ms on a word nobody changes while the main thread, which
//! blocks SIGCHLD, so that its children's go to the waiter, forks one
//! every 60 ms. The wait times out at its time: not each signal's 100 ms
//! later (a fresh timeout at each retry), nor at a signal: like Linux,
//! which restarts it through restart_syscall with the deadline it set at
//! the start.

#![no_std]
#![no_main]

use guest::errno::ETIMEDOUT;
use guest::linux::*;
use guest::{futex, monotonic, println, syscall3};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut GOT: i64 = 1;
static mut WAITED: u64 = 0;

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
    let at_its_time = (100_000_000..200_000_000).contains(&waited);
    println!("timed out: {}, at its time: {at_its_time}", -got == ETIMEDOUT as i64);
    0
}
