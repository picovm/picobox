//! Waits that time out while this thread runs on, between two markers
//! (getppid): a thread polls an empty pipe for 100 us, another waits on a
//! futex for 100 us, and this thread reads the clock (each read moves
//! virtual time 1 us) until both have ended, then makes 2,000 syscalls more,
//! two slices' worth of turns for the others. The test checks, in the
//! trace, that each wait ended once, with its result, and ran no more.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

static mut STACKS: [[u64; 2048]; 2] = [[0; 2048]; 2];
static mut EMPTY: u64 = 0;
static mut RESULTS: [i64; 2] = [1; 2];
/// Natively the two may end at once, on two CPUs.
static DONE: AtomicU32 = AtomicU32::new(0);

const TIMEOUT: [u64; 2] = [0, 100_000];

extern "C" fn poller() {
    let mut poll = pollfd { fd: unsafe { EMPTY } as i32, events: POLLIN as i16, revents: 0 };
    let p = (&raw mut poll) as u64;
    done(0, guest::syscall6(__NR_ppoll, p, 1, TIMEOUT.as_ptr() as u64, 0, 8, 0));
}

extern "C" fn futex_waiter() {
    let word = 0u32;
    done(1, guest::futex(&word, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, TIMEOUT.as_ptr() as u64));
}

/// The wait's result kept; then wait for good, as an exit once woke every
/// blocked thread (`wake_all`, gone).
fn done(i: usize, result: i64) {
    unsafe { (&raw mut RESULTS[i]).write_volatile(result) };
    DONE.fetch_add(1, SeqCst);
    let never = 0u32;
    guest::futex(&never, FUTEX_WAIT, 0, 0);
}

fn main() -> u64 {
    let (empty, _writer) = guest::pipe(0);
    unsafe { EMPTY = empty };
    guest::thread(unsafe { &raw mut STACKS[0] }, poller);
    syscall3(__NR_sched_yield, 0, 0, 0); // it polls, and waits
    guest::thread(unsafe { &raw mut STACKS[1] }, futex_waiter);
    syscall3(__NR_sched_yield, 0, 0, 0); // it waits
    syscall3(__NR_getppid, 0, 0, 0);
    // No yield: one with nothing to run would jump time, and loop there
    // for good if a passed deadline left its thread not runnable. A cap,
    // so a wait that never ends fails the test and doesn't hang it.
    let cap = guest::monotonic() + 1_000_000_000;
    while DONE.load(SeqCst) < 2 && guest::monotonic() < cap {
        core::hint::spin_loop();
    }
    for _ in 0..2000 {
        syscall3(__NR_getpid, 0, 0, 0);
    }
    syscall3(__NR_getppid, 0, 0, 0);
    let [poll, futex] = unsafe { (&raw const RESULTS).read_volatile() };
    println!("poll {poll}, futex {futex}");
    syscall3(__NR_exit_group, 0, 0, 0); // the threads still wait
    0
}
