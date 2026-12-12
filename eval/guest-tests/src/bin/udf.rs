//! An undefined instruction: the kernel must panic (natively: SIGILL).

#![no_std]
#![no_main]

guest::entry!(main);

fn main() -> u64 {
    unsafe { core::arch::asm!("ud2") };
    0
}
