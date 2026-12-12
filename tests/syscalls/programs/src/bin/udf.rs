//! An undefined instruction: SIGILL, as natively; as pid 1 too.

#![no_std]
#![no_main]

guest::entry!(main);

fn main() -> u64 {
    unsafe { core::arch::asm!("ud2") };
    0
}
