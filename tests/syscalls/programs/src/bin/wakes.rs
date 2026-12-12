//! Who a change wakes, between two markers (getppid): four threads each
//! blocked reading a pipe of its own, one write to the first's and the
//! second's write end closed; then a
//! sleeper (1 ms) beside this thread writing and reading a pipe of its own
//! and yielding, each write a change that wakes nothing of the sleeper's.
//! The test counts, in the trace, the reads that ran again for the one
//! write, and the sleeper's tries.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

const N: usize = 4;
static mut STACKS: [[u64; 2048]; N + 1] = [[0; 2048]; N + 1];
static mut READ_ENDS: [u64; N] = [0; N];
static mut NEXT: usize = 0;
static mut DONE: u32 = 0;

extern "C" fn reader() {
    let i = unsafe { (&raw mut NEXT).read_volatile() };
    unsafe { (&raw mut NEXT).write_volatile(i + 1) };
    guest::read(unsafe { READ_ENDS[i] }, &mut [0]);
    done();
}

/// One more done; then wait for good, as an exit would wake every
/// blocked thread.
fn done() {
    unsafe { (&raw mut DONE).write_volatile(DONE + 1) };
    let never = 0u32;
    guest::futex(&never, FUTEX_WAIT, 0, 0);
}

extern "C" fn sleeper() {
    let one_ms = [0u64, 1_000_000];
    guest::syscall6(__NR_nanosleep, one_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    done();
}

fn main() -> u64 {
    let mut writers = [0u64; N];
    for (i, w) in writers.iter_mut().enumerate() {
        let (r, tx) = guest::pipe(0);
        unsafe { READ_ENDS[i] = r };
        *w = tx;
        guest::thread(unsafe { &raw mut STACKS[i] }, reader);
        syscall3(__NR_sched_yield, 0, 0, 0); // it blocks
    }
    syscall3(__NR_getppid, 0, 0, 0);
    guest::write(writers[0], b"x");
    syscall3(__NR_sched_yield, 0, 0, 0); // the woken reader runs
    guest::close(writers[1]);
    syscall3(__NR_sched_yield, 0, 0, 0); // its reader reads the end
    guest::thread(unsafe { &raw mut STACKS[N] }, sleeper);
    syscall3(__NR_sched_yield, 0, 0, 0); // it sleeps
    let (rx, tx) = guest::pipe(0);
    let mut ts = [0u64; 2]; // a clock read moves virtual time on, 1 us
    while unsafe { (&raw const DONE).read_volatile() } < 3 {
        syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, ts.as_mut_ptr() as u64, 0);
        guest::write(tx, b"x");
        guest::read(rx, &mut [0]);
        syscall3(__NR_sched_yield, 0, 0, 0);
    }
    syscall3(__NR_getppid, 0, 0, 0);
    println!("two readers and the sleeper done: {}", unsafe { (&raw const DONE).read_volatile() });
    guest::syscall3(__NR_exit_group, 0, 0, 0); // the threads still wait
    0
}
