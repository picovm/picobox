//! Two busy threads, neither of which blocks: each makes syscalls
//! (getppid) and counts them until both have made `ROUNDS`. Both must
//! progress: a thread that never blocks gives the CPU up after a slice's
//! worth of syscalls (`sched::SLICE`, 10 µs of virtual time each), so the other gets its turns. A run
//! that never gives one a turn makes the other stop at `MOST`.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use guest::linux::*;
use guest::{println, syscall3, thread};

guest::entry!(main);

const ROUNDS: u64 = 10_000;
/// Natively the two run at once, done in about `ROUNDS` each.
const MOST: u64 = 10_000_000;

static COUNTS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static OTHER_DONE: AtomicBool = AtomicBool::new(false);
static OTHER_SAW: AtomicBool = AtomicBool::new(false);
static mut STACK: [u64; 2048] = [0; 2048];

/// Thread `me`'s loop: whether it saw both reach `ROUNDS`.
fn spin(me: usize) -> bool {
    for _ in 0..MOST {
        syscall3(__NR_getppid, 0, 0, 0);
        COUNTS[me].fetch_add(1, SeqCst);
        let both = COUNTS.iter().all(|count| count.load(SeqCst) >= ROUNDS);
        if both {
            return true;
        }
    }
    false
}

extern "C" fn other() {
    OTHER_SAW.store(spin(1), SeqCst);
    OTHER_DONE.store(true, SeqCst);
    syscall3(__NR_exit, 0, 0, 0);
}

fn main() -> u64 {
    thread(&raw mut STACK, other);
    let saw = spin(0);
    while !OTHER_DONE.load(SeqCst) {
        syscall3(__NR_sched_yield, 0, 0, 0);
    }
    println!("both progressed: {saw} {}", OTHER_SAW.load(SeqCst));
    0
}
