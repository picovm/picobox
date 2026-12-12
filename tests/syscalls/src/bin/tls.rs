//! The fs and gs bases (arch_prctl), as libc uses fs and Thunderbird's
//! wasm2c sandboxes and Wine use gs: read through, inherited by a fork,
//! and EPERM outside the program's half (a non-canonical wrmsr faults).

#![no_std]
#![no_main]

use guest::linux::{__NR_arch_prctl, __NR_clone, CLONE_SETTLS, SIGCHLD};
use guest::{println, syscall3};

guest::entry!(main);

const ARCH_SET_GS: u64 = 0x1001;
const ARCH_SET_FS: u64 = 0x1002;
const ARCH_GET_GS: u64 = 0x1004;

static mut TLS: u64 = 0x1234_5678;
static mut SEGUE: u64 = 0x9abc_def0;
static mut CHILDS: u64 = 0x1111_2222;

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
    let mut base = 0u64;
    let ret = syscall3(__NR_arch_prctl, ARCH_GET_GS, &raw mut base as u64, 0);
    println!("ARCH_GET_GS {ret}, the base set: {}", base == &raw mut SEGUE as u64);
    let child = guest::fork();
    if child == 0 {
        println!("child: gs:0 = {:#x}", gs0());
        syscall3(__NR_arch_prctl, ARCH_SET_GS, &raw mut CHILDS as u64, 0);
        println!("child, its own: gs:0 = {:#x}", gs0());
        guest::exit(0);
    }
    guest::wait(child);
    println!("after the child: gs:0 = {:#x}", gs0());
    for code in [ARCH_SET_FS, ARCH_SET_GS] {
        let kernel_half = syscall3(__NR_arch_prctl, code, 1 << 63, 0);
        let past_the_end = syscall3(__NR_arch_prctl, code, 1 << 47, 0);
        println!("{code:#x} outside: {kernel_half} {past_the_end}");
    }
    let flags = (CLONE_SETTLS | SIGCHLD) as u64;
    let clone = guest::syscall6(__NR_clone, flags, 0, 0, 0, 1 << 63, 0);
    if clone == 0 {
        guest::exit(0);
    }
    println!("clone with its TLS outside: {clone}");
    0
}
