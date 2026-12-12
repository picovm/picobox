//! Reading the counter (rdtsc, cntvct_el0) would make the program nondeterministic, so the
//! kernel blocks it: this must trap and panic (natively it just works).

#![no_std]
#![no_main]

guest::entry!(main);

fn main() -> u64 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("rdtsc", out("eax") _, out("edx") _)
    };
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("mrs {}, cntvct_el0", out(reg) _)
    };
    0
}
