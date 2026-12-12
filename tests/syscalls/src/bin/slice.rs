//! What a thread's slice counts, each loop running until a new thread
//! sets its flag: a loop with no syscall keeps the vCPU until its tries
//! run out (scheduling is cooperative), while a loop reading the TSC lets
//! the thread in within a slice (an emulated rdtsc moves the clock as a
//! syscall does).

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use guest::println;

guest::entry!(main);

static SPUN: AtomicBool = AtomicBool::new(false);
static READ: AtomicBool = AtomicBool::new(false);
static mut SPUN_STACK: [u64; 2048] = [0; 2048];
static mut READ_STACK: [u64; 2048] = [0; 2048];

/// A bound, so the spinning ends: a fraction of a second.
const TRIES: u64 = 1 << 28;
/// Far more reads than a slice's syscalls.
const READS: u64 = 1 << 20;

extern "C" fn set_spun() {
    SPUN.store(true, Relaxed);
}

extern "C" fn set_read() {
    READ.store(true, Relaxed);
}

fn main() -> u64 {
    guest::thread(&raw mut SPUN_STACK, set_spun);
    let seen = (0..TRIES).any(|_| SPUN.load(Relaxed));
    println!("the thread ran while a loop spun: {seen}");
    guest::thread(&raw mut READ_STACK, set_read);
    let seen = (0..READS).any(|_| {
        // SAFETY: rdtsc reads a register pair, nothing else.
        unsafe { core::arch::x86_64::_rdtsc() };
        READ.load(Relaxed)
    });
    println!("the thread ran while a loop read the TSC: {seen}");
    0
}
