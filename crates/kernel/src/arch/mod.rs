//! x86-64: the VMM enters `_start` (trap.rs) in 64-bit mode, in the higher
//! half. We install our own GDT, TSS, and IDT, using Linux's segment
//! selectors so that programs see the same cs and ss.

use core::arch::asm;

const KERNEL_CS: u64 = 0x10;
const KERNEL_DS: u64 = 0x18;
/// sysret loads cs = this + 16 and ss = this + 8, with RPL 3.
const USER32_CS: u64 = 0x23;
pub const USER_DS: u64 = USER32_CS + 8; // 0x2b
pub const USER_CS: u64 = USER32_CS + 16; // 0x33
const TSS_SEL: u64 = 0x40;

mod paging;
mod trap;

pub use paging::*;
pub use trap::*;
use trap::{_start, exception_stubs, syscall_entry};

/// Linux's layout: entries 2, 3, 5, 6 are kernel code, kernel data, user
/// data, user code (64-bit); 8-9 the TSS, filled in by `init`.
static mut GDT: [u64; 10] = [
    0,
    0,
    0x00af_9a00_0000_ffff, // kernel code: present, DPL 0, 64-bit
    0x00cf_9200_0000_ffff, // kernel data
    0,
    0x00cf_f200_0000_ffff, // user data: DPL 3
    0x00af_fa00_0000_ffff, // user code: DPL 3, 64-bit
    0,
    0,
    0,
];
/// 64-bit TSS (104 bytes); only rsp0 and the I/O map base are used.
static mut TSS: [u32; 26] = [0; 26];
static mut IDT: [u64; 64] = [0; 64];

/// The operand of lgdt and lidt.
#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

fn table_pointer<T>(table: *const T) -> TablePointer {
    TablePointer { limit: (size_of::<T>() - 1) as u16, base: table as u64 }
}

pub fn init() {
    let stack = _start as *const () as u64;
    let tss = &raw mut TSS as u64;
    unsafe {
        TSS[1] = stack as u32; // rsp0: where faults in user mode switch to
        TSS[2] = (stack >> 32) as u32;
        TSS[25] = 104 << 16; // I/O map base past the end: no I/O ports
        // The TSS descriptor: limit, base bits 0-23, type (0x89: present,
        // available 64-bit TSS), base bits 24-31; then base bits 32-63.
        GDT[8] = 103 | (tss & 0xff_ffff) << 16 | 0x89 << 40 | (tss >> 24 & 0xff) << 56;
        GDT[9] = tss >> 32;
        for v in 0..32 {
            let h = exception_stubs as *const () as u64 + 16 * v as u64;
            // A gate: handler bits 0-15, its cs, type (0x8e: present,
            // interrupt gate, DPL 0), handler bits 16-31; then bits 32-63.
            IDT[2 * v] = h & 0xffff | KERNEL_CS << 16 | 0x8e << 40 | (h >> 16 & 0xffff) << 48;
            IDT[2 * v + 1] = h >> 32;
        }
        let (gdt, idt) = (table_pointer(&raw const GDT), table_pointer(&raw const IDT));
        asm!(
            "lgdt [{gdt}]",
            "lidt [{idt}]",
            "push {cs}",            // reload cs with a far return
            "lea {t}, [rip + 2f]",
            "push {t}",
            "retfq",
            "2:",
            "mov ss, {ds:x}",
            "xor {t:e}, {t:e}",     // the program starts with null data segments
            "mov ds, {t:x}",
            "mov es, {t:x}",
            "mov fs, {t:x}",
            "mov gs, {t:x}",
            "ltr {tss:x}",
            gdt = in(reg) &gdt,
            idt = in(reg) &idt,
            cs = in(reg) KERNEL_CS,
            ds = in(reg) KERNEL_DS,
            tss = in(reg) TSS_SEL,
            t = out(reg) _,
        );

        wrmsr(0xc000_0080, rdmsr(0xc000_0080) | 1); // EFER.SCE: enable syscall
        wrmsr(0xc000_0081, USER32_CS << 48 | KERNEL_CS << 32); // STAR
        wrmsr(0xc000_0082, syscall_entry as *const () as u64); // LSTAR
        wrmsr(0xc000_0084, 0x4_7700); // SFMASK: clear TF, IF, DF, NT, AC like Linux

        // Let the program use SSE (OSFXSR, OSXMMEXCPT) and, as Linux does,
        // the extended state the CPU has (OSXSAVE; programs read XCR0 with
        // xgetbv); rdtsc in user mode faults (TSD), so that it reads virtual
        // time.
        asm!(
            "mov {t}, cr4",
            "or {t}, {bits}",
            "mov cr4, {t}",
            t = out(reg) _,
            bits = in(reg) 1u64 << 9 | 1 << 10 | 1 << 18 | 1 << 2,
        );
        // x87, SSE, AVX, and AVX-512 (opmask, upper ZMM halves, ZMM16-31),
        // those the CPU has; not features a program must ask Linux for.
        let xcr0 = core::arch::x86_64::__cpuid_count(0xd, 0).eax as u64 & 0b1110_0111;
        asm!("xsetbv", in("ecx") 0, in("eax") xcr0 as u32, in("edx") 0);
        let size = core::arch::x86_64::__cpuid_count(0xd, 0).ebx as usize;
        assert!(size <= XSAVE_SIZE, "xsave area of {size} bytes");
    }
}

unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi) };
    (hi as u64) << 32 | lo as u64
}

unsafe fn wrmsr(msr: u32, value: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32) };
}
