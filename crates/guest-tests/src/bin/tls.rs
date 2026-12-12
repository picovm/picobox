//! Set the thread pointer (x86-64: arch_prctl ARCH_SET_FS) and read
//! through it, as libc does for errno and thread-local variables.

#![no_std]
#![no_main]

guest::entry!(main);

static mut TLS: u64 = 0x1234_5678;

#[cfg(target_arch = "x86_64")]
fn main() -> u64 {
    let ret = guest::syscall3(
        guest::linux::__NR_arch_prctl,
        0x1002,
        &raw mut TLS as u64,
        0,
    );
    let value: u64;
    unsafe { core::arch::asm!("mov {}, fs:0", out(reg) value) };
    guest::println!("arch_prctl {ret}, fs:0 = {value:#x}");
    0
}

#[cfg(target_arch = "aarch64")]
fn main() -> u64 {
    0 // EL0 sets TPIDR_EL0 itself
}
