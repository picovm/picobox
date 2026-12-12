//! Hardware randomness would make the program nondeterministic, so the
//! VMM hides RDRAND from CPUID and KVM makes it an invalid instruction
//! (natively it just works).

#![no_std]
#![no_main]

guest::entry!(main);

#[cfg(target_arch = "x86_64")]
fn main() -> u64 {
    unsafe { core::arch::asm!("rdrand rax", out("rax") _) };
    0
}

#[cfg(target_arch = "aarch64")]
fn main() -> u64 {
    0
}
