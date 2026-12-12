//! Set the thread pointer (x86-64: arch_prctl ARCH_SET_FS) and read
//! through it, as libc does for errno and thread-local variables; and gs's
//! base (ARCH_SET_GS), where Wine keeps a Windows thread's TEB.

#![no_std]
#![no_main]

guest::entry!(main);

static mut TLS: u64 = 0x1234_5678;

fn main() -> u64 {
    let ret = guest::syscall3(guest::linux::__NR_arch_prctl, 0x1002, &raw mut TLS as u64, 0);
    let value: u64;
    unsafe { core::arch::asm!("mov {}, fs:0", out(reg) value) };
    guest::println!("arch_prctl {ret}, fs:0 = {value:#x}");
    let ret = guest::syscall3(guest::linux::__NR_arch_prctl, 0x1001, &raw mut TLS as u64, 0);
    let gs: u64;
    unsafe { core::arch::asm!("mov {}, gs:0", out(reg) gs) };
    guest::println!("arch_prctl {ret}, gs:0 = {gs:#x}");
    0
}
