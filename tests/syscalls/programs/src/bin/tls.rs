//! Set the thread pointer (x86-64: arch_prctl ARCH_SET_FS) and read
//! through it, as libc does for errno and thread-local variables. Then
//! gs's base (ARCH_SET_GS), which Thunderbird's wasm2c sandboxes
//! ("segue") point at their memory: read through it, and kept across a
//! switch to a forked child, which inherits it.

#![no_std]
#![no_main]

use guest::linux::__NR_arch_prctl;
use guest::{println, syscall3};

guest::entry!(main);

const ARCH_SET_GS: u64 = 0x1001;
const ARCH_SET_FS: u64 = 0x1002;

static mut TLS: u64 = 0x1234_5678;
static mut SEGUE: u64 = 0x9abc_def0;

fn gs0() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("mov {}, gs:0", out(reg) value) };
    value
}

fn main() -> u64 {
    let ret = syscall3(__NR_arch_prctl, ARCH_SET_FS, &raw mut TLS as u64, 0);
    let value: u64;
    unsafe { core::arch::asm!("mov {}, fs:0", out(reg) value) };
    println!("arch_prctl {ret}, fs:0 = {value:#x}");

    let ret = syscall3(__NR_arch_prctl, ARCH_SET_GS, &raw mut SEGUE as u64, 0);
    println!("ARCH_SET_GS {ret}, gs:0 = {:#x}", gs0());
    let child = guest::fork();
    if child == 0 {
        println!("child: gs:0 = {:#x}", gs0());
        guest::exit(0);
    }
    guest::wait(child);
    println!("after the child: gs:0 = {:#x}", gs0());
    0
}
