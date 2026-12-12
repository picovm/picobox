//! Deadlines. Four sleepers until one time on the monotonic clock, each
//! beginning that sleep after the one made after it, wake in the order
//! they were made, their slots' (not the order they began to wait). A
//! poll woken by a write before its 1 ms timeout polls again for 5 ms:
//! the first deadline went with its wait, so the test finds, in the
//! trace, the second poll tried only to wait and at its time. Checked in
//! the VM only, where the order is the run's (and the replay's, which
//! `run_in_vm` compares).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{futex, println, syscall3, syscall4, syscall6};

guest::entry!(main);

const SLEEPERS: usize = 4;
static mut STACKS: [[u64; 2048]; SLEEPERS + 1] = [[0; 2048]; SLEEPERS + 1];
/// Which sleeper this one is, as each is made.
static mut NEXT: usize = 0;
/// The sleepers' one deadline, a timespec on the monotonic clock.
static mut WHEN: [u64; 2] = [0; 2];
/// The sleepers' numbers, as they woke, and how many have.
static mut WOKE: [u8; SLEEPERS] = [0; SLEEPERS];
static mut WOKEN: usize = 0;
static mut POLLED: u64 = 0;
/// The poller's two results.
static mut POLLS: [i64; 2] = [9; 2];

fn stack(i: usize) -> *mut [u64; 2048] {
    unsafe { (&raw mut STACKS).cast::<[u64; 2048]>().add(i) }
}

fn sleep_us(us: u64) {
    let ts = [0, us * 1000];
    syscall3(__NR_nanosleep, ts.as_ptr() as u64, 0, 0);
}

/// Wait for good, as an exit once woke every blocked thread.
fn wait_for_good() {
    let never = 0u32;
    futex(&never, FUTEX_WAIT, 0, 0);
}

extern "C" fn sleeper() {
    let i = unsafe { NEXT };
    unsafe { NEXT += 1 };
    // The last made begins its sleep first.
    sleep_us(10 * (SLEEPERS - i) as u64);
    let when = (&raw const WHEN) as u64;
    syscall4(__NR_clock_nanosleep, CLOCK_MONOTONIC as u64, TIMER_ABSTIME as u64, when, 0);
    unsafe {
        WOKE[WOKEN] = b'0' + i as u8;
        WOKEN += 1;
    }
    wait_for_good();
}

fn poll(timeout_ns: u64) -> i64 {
    let mut fd = pollfd { fd: unsafe { POLLED } as i32, events: POLLIN as i16, revents: 0 };
    let ts = [0, timeout_ns];
    syscall6(__NR_ppoll, (&raw mut fd) as u64, 1, ts.as_ptr() as u64, 0, 8, 0)
}

extern "C" fn poller() {
    let first = poll(1_000_000);
    guest::read(unsafe { POLLED }, &mut [0]);
    let second = poll(5_000_000);
    unsafe { POLLS = [first, second] };
    wait_for_good();
}

fn main() -> u64 {
    let at = guest::monotonic() + 1_000_000;
    unsafe { WHEN = [at / 1_000_000_000, at % 1_000_000_000] };
    for i in 0..SLEEPERS {
        guest::thread(stack(i), sleeper);
    }
    // Every sleeper's into its last sleep after this, so at their deadline
    // this thread is the running one, not a sleeper (the running thread
    // isn't queued: it would go last).
    sleep_us(100);
    let (rx, tx) = guest::pipe(0);
    unsafe { POLLED = rx };
    guest::thread(stack(SLEEPERS), poller);
    syscall3(__NR_sched_yield, 0, 0, 0); // it polls, and waits
    guest::write(tx, b"x");
    syscall3(__NR_sched_yield, 0, 0, 0); // it reads, and polls again
    sleep_us(10_000); // past every deadline
    let woke = unsafe { (&raw const WOKE).read_volatile() };
    let polls = unsafe { (&raw const POLLS).read_volatile() };
    println!("woke {}, polls {polls:?}", core::str::from_utf8(&woke).unwrap());
    syscall3(__NR_exit_group, 0, 0, 0); // the threads still wait
    0
}
