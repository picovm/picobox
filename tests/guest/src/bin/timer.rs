//! rdtsc must work, as programs use it (glibc's ld.so does), but read
//! virtual time: the kernel traps and emulates it, so two runs in the VM
//! see the same values. A thread reading it while it waits for another
//! lets that one run (qemu's emulated CPU, waiting for its timer thread).

#![no_std]
#![no_main]

use guest::linux::*;

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut DONE: u32 = 0;

extern "C" fn other() {
    unsafe { (&raw mut DONE).write_volatile(1) };
    guest::syscall3(__NR_exit, 0, 0, 0);
}

fn main() -> u64 {
    let rdtsc = || {
        let (lo, hi): (u32, u32);
        unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
        (hi as u64) << 32 | lo as u64
    };
    let (a, b) = (rdtsc(), rdtsc());
    guest::println!("advances: {}", b > a);
    // Its steps vary, as a real TSC's do between reads with work between:
    // aws-lc's jitter entropy (hf_xet's TLS, with no RDRAND) aborts on a
    // timer whose steps never change.
    let mut deltas = [0u64; 3];
    for d in &mut deltas {
        *d = rdtsc().wrapping_neg().wrapping_add(rdtsc());
    }
    guest::println!("steps vary: {}", deltas[0] != deltas[1] || deltas[1] != deltas[2]);

    let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
    let top = unsafe { (&raw mut STACK).cast::<u64>().add(2048) } as u64;
    unsafe { guest::spawn(flags as u64, top, core::ptr::null_mut(), core::ptr::null_mut(), other) };
    // No syscall while it waits: only the TSC reads can let the other run.
    let mut reads = 0;
    while unsafe { (&raw const DONE).read_volatile() } == 0 && reads < 100_000 {
        rdtsc();
        reads += 1;
    }
    guest::println!("the other thread ran: {}", unsafe { (&raw const DONE).read_volatile() } == 1);
    0
}
