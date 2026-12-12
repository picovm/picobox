//! rdtsc must work, as programs use it (glibc's ld.so does), but read
//! virtual time: the kernel traps and emulates it, so two runs in the VM
//! see the same values.

#![no_std]
#![no_main]

guest::entry!(main);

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
    0
}
