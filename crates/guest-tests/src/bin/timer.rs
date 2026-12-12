//! rdtsc must work, as programs use it (glibc's ld.so does), but read
//! virtual time: the kernel traps and emulates it, so two runs in the VM
//! see the same values.

#![no_std]
#![no_main]

guest::entry!(main);

#[cfg(target_arch = "x86_64")]
fn main() -> u64 {
    let rdtsc = || {
        let (lo, hi): (u32, u32);
        unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
        (hi as u64) << 32 | lo as u64
    };
    let (a, b) = (rdtsc(), rdtsc());
    guest::println!("advances: {}", b > a);
    0
}

#[cfg(target_arch = "aarch64")]
fn main() -> u64 {
    0
}
