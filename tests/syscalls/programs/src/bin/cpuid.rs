//! The CPU a program sees: every CPUID leaf that isn't zero, those past
//! the highest too, and XCR0. The VMM pins them, so that a run takes the
//! same paths on every host. It reads stdin first, where a test may fork
//! the VM.

#![no_std]
#![no_main]

use core::arch::x86_64::__cpuid_count;

guest::entry!(main);

/// Leaves with subleaves: the caches, the structured features, and xsave.
const INDEXED: [u32; 3] = [4, 7, 0xd];
const SUBLEAVES: u32 = 4;
const EXT: u32 = 0x8000_0000;
const HYPERVISOR: u32 = 0x4000_0000;

fn main() -> u64 {
    guest::read(0, &mut [0]);
    let max = __cpuid_count(0, 0).eax;
    let max_ext = __cpuid_count(EXT, 0).eax;
    for leaf in (0..=max).chain(EXT..=max_ext) {
        let subleaves = if INDEXED.contains(&leaf) { SUBLEAVES } else { 1 };
        (0..subleaves).for_each(|sub| show(leaf, sub));
    }
    // Past the highest leaves, KVM answers as Intel's CPUs do, with the
    // highest basic leaf's bytes: so leaves 0x15 and 0x16, the TSC's
    // frequency, said 832/7 on an 832 Hz crystal. They must all be zero.
    let past = (max + 1..=max.max(0x16) + 0x10)
        .chain(HYPERVISOR..=HYPERVISOR + 0x10)
        .chain(max_ext + 1..=max_ext + 0x10)
        .chain([0xc000_0000]);
    for leaf in past {
        (0..SUBLEAVES).for_each(|sub| show(leaf, sub));
    }
    let xcr0: u32;
    unsafe { core::arch::asm!("xgetbv", in("ecx") 0, out("eax") xcr0, out("edx") _) };
    guest::println!("xcr0: {xcr0:#x}");
    0
}

/// Leaf `leaf`'s subleaf `sub`, if it isn't zero.
fn show(leaf: u32, sub: u32) {
    let r = __cpuid_count(leaf, sub);
    if [r.eax, r.ebx, r.ecx, r.edx] != [0; 4] {
        guest::println!("{leaf:#x}.{sub}: {:x} {:x} {:x} {:x}", r.eax, r.ebx, r.ecx, r.edx);
    }
}
