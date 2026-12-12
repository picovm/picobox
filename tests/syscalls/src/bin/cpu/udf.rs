//! An undefined instruction: SIGILL, as natively; as pid 1 too.

pub fn run() -> u64 {
    unsafe { core::arch::asm!("ud2") };
    0
}
