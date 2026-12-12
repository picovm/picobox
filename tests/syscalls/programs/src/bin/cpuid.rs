//! The CPU a program sees: every CPUID leaf that isn't zero, and XCR0. The
//! VMM pins them, so that a run takes the same paths on every host. It
//! reads stdin first, where a test may fork the VM.

#![no_std]
#![no_main]

use core::arch::x86_64::__cpuid_count;

guest::entry!(main);

/// Leaves with subleaves: the caches, the structured features, and xsave.
const INDEXED: [u32; 3] = [4, 7, 0xd];
const SUBLEAVES: u32 = 4;
const EXT: u32 = 0x8000_0000;

fn main() -> u64 {
    guest::read(0, &mut [0]);
    let max = __cpuid_count(0, 0).eax;
    let max_ext = __cpuid_count(EXT, 0).eax;
    for leaf in (0..=max).chain(EXT..=max_ext) {
        let subleaves = if INDEXED.contains(&leaf) { SUBLEAVES } else { 1 };
        for sub in 0..subleaves {
            let r = __cpuid_count(leaf, sub);
            if [r.eax, r.ebx, r.ecx, r.edx] != [0; 4] {
                guest::println!("{leaf:#x}.{sub}: {:x} {:x} {:x} {:x}", r.eax, r.ebx, r.ecx, r.edx);
            }
        }
    }
    let xcr0: u32;
    unsafe { core::arch::asm!("xgetbv", in("ecx") 0, out("eax") xcr0, out("edx") _) };
    guest::println!("xcr0: {xcr0:#x}");
    0
}
