//! An undefined instruction: the kernel must panic (natively: SIGILL).

#![no_std]
#![no_main]

guest::entry!(main);

fn main() -> u64 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("ud2")
    };
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("udf #0")
    };
    0
}
