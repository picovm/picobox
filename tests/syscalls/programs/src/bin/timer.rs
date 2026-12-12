//! rdtsc and rdtscp must work, as programs use them (glibc's ld.so uses
//! rdtsc), but read virtual time: the kernel traps and emulates them, so
//! two runs in the VM see the same values.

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
    // rdtscp reads the same clock, and its CPU number (TSC_AUX) is 0, the
    // only CPU.
    let rdtscp = || {
        let (lo, hi, cpu): (u32, u32, u32);
        unsafe {
            core::arch::asm!("rdtscp", out("eax") lo, out("edx") hi, inout("ecx") u32::MAX => cpu);
        };
        ((hi as u64) << 32 | lo as u64, cpu)
    };
    let before = rdtsc();
    let (t, cpu) = rdtscp();
    let after = rdtsc();
    guest::println!("rdtscp between rdtsc's reads: {}", before < t && t < after);
    guest::println!("rdtscp's CPU: {cpu}");
    // The emulation steps past all 3 of rdtscp's bytes: its last, f9, is
    // stc on its own, so a step of 2 would leave the carry flag set.
    let carry: u8;
    unsafe {
        core::arch::asm!("clc", "rdtscp", "setc {}", out(reg_byte) carry,
            out("eax") _, out("edx") _, out("ecx") _);
    };
    guest::println!("rdtscp leaves the carry flag: {}", carry == 0);
    // Virtual time: within a millisecond of the monotonic clock, as the
    // kernel answers it (trapped by CR4.TSD), where a real TSC counts cycles
    // since the host booted.
    let (monotonic, tsc) = (guest::monotonic(), rdtsc());
    guest::println!("the monotonic clock: {}", tsc.wrapping_sub(monotonic) < 1_000_000);
    0
}
