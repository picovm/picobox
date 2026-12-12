//! FUTEX_WAIT_BITSET's timeout is a time, not a duration: on
//! CLOCK_MONOTONIC, or with FUTEX_CLOCK_REALTIME on the wall clock (glibc's
//! pthread_cond_timedwait and sem_timedwait wait so). A wait on each clock,
//! on a word nobody changes, until 50 ms from now times out then, not
//! before (the monotonic time read on the wall clock is long past) or
//! later (taken as a duration, or the wall clock's time read on the
//! monotonic); one until a time long past times out at once. A sleep first
//! moves the clock on 200 ms: the VM's starts at 0, where a monotonic time
//! of about 50 ms read as a duration would wait about 50 ms too.

#![no_std]
#![no_main]

use guest::errno::ETIMEDOUT;
use guest::linux::*;
use guest::{monotonic, println, syscall3, syscall6};

guest::entry!(main);

const MS: u64 = 1_000_000;

fn now(clock: u32) -> u64 {
    let mut ts = [0u64; 2];
    syscall3(__NR_clock_gettime, clock as u64, ts.as_mut_ptr() as u64, 0);
    ts[0] * 1_000_000_000 + ts[1]
}

/// Wait until `when` on the clock `flag` names: whether it timed out.
fn wait_until(flag: u32, when: u64) -> bool {
    let word = 0u32;
    let ts = [when / 1_000_000_000, when % 1_000_000_000];
    let op = FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG | flag;
    let got = syscall6(
        __NR_futex,
        (&raw const word) as u64,
        op as u64,
        0,
        ts.as_ptr() as u64,
        0,
        FUTEX_BITSET_MATCH_ANY as u64,
    );
    -got == ETIMEDOUT as i64
}

fn main() -> u64 {
    let sleep = [0u64, 200 * MS];
    syscall3(__NR_nanosleep, sleep.as_ptr() as u64, 0, 0);
    for (name, clock, flag) in
        [("monotonic", CLOCK_MONOTONIC, 0), ("realtime", CLOCK_REALTIME, FUTEX_CLOCK_REALTIME)]
    {
        // Read before the deadline is: the wait is then 50 ms at least.
        let start = monotonic();
        let timed_out = wait_until(flag, now(clock) + 50 * MS);
        let took = monotonic() - start;
        println!(
            "{name}: timed out {timed_out}, at its time {}",
            (50 * MS..200 * MS).contains(&took)
        );
        let start = monotonic();
        let timed_out = wait_until(flag, 0);
        let took = monotonic() - start;
        println!("{name}, long past: timed out {timed_out}, at once {}", took < 50 * MS);
    }
    0
}
