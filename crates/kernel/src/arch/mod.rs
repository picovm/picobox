//! x86-64: the VMM enters `_start` (trap.rs) in 64-bit mode, in the higher
//! half. We install our own GDT, TSS, and IDT, using Linux's segment
//! selectors so that programs see the same cs and ss.

use core::arch::asm;
use worldline_abi::{KERNEL_CS, KERNEL_DS, MSR_LSTAR, MSR_SFMASK, MSR_STAR};

/// sysret loads cs = this + 16 and ss = this + 8, with RPL 3.
const USER32_CS: u64 = 0x23;
pub const USER_DS: u64 = USER32_CS + 8; // 0x2b
pub const USER_CS: u64 = USER32_CS + 16; // 0x33
const TSS_SEL: u64 = 0x40;

const MSR_EFER: u32 = 0xc000_0080;
const MSR_FS_BASE: u32 = 0xc000_0100;
const MSR_GS_BASE: u32 = 0xc000_0101;
const EFER_SCE: u64 = 1 << 0;

/// rflags' bit 1, always set.
const RFLAGS_RESERVED: u64 = 1 << 1;
const RFLAGS_TF: u64 = 1 << 8;
const RFLAGS_IF: u64 = 1 << 9;
const RFLAGS_DF: u64 = 1 << 10;
const RFLAGS_IOPL: u64 = 3 << 12;
const RFLAGS_NT: u64 = 1 << 14;
const RFLAGS_AC: u64 = 1 << 18;

const CR4_TSD: u64 = 1 << 2;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
const CR4_OSXSAVE: u64 = 1 << 18;

/// CPUID's leaf of the xsave state components.
const CPUID_XSAVE: u32 = 0xd;
const XCR0_X87: u64 = 1 << 0;
const XCR0_SSE: u64 = 1 << 1;
const XCR0_AVX: u64 = 1 << 2;
const XCR0_OPMASK: u64 = 1 << 5;
const XCR0_ZMM_HI256: u64 = 1 << 6;
const XCR0_HI16_ZMM: u64 = 1 << 7;

/// Descriptor types: present, DPL 0.
const TSS_AVAILABLE: u64 = 0x89;
const INTERRUPT_GATE: u64 = 0x8e;

mod paging;
mod trap;

pub use paging::*;
pub use trap::*;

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
/// The 64-bit TSS; only rsp0 and the I/O map base are used.
#[repr(C, packed)]
struct Tss {
    _reserved: u32,
    /// Where faults in user mode switch to.
    rsp0: u64,
    /// rsp1, rsp2, ist1-7, and reserved words.
    _unused: [u64; 11],
    _reserved_2: u16,
    /// Past the end: no I/O ports.
    iomap_base: u16,
}
static mut TSS: Tss = Tss {
    _reserved: 0,
    rsp0: 0,
    _unused: [0; 11],
    _reserved_2: 0,
    iomap_base: size_of::<Tss>() as u16,
};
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
        TSS.rsp0 = stack;
        // The TSS descriptor: limit, base bits 0-23, type, base bits 24-31;
        // then base bits 32-63.
        let limit = size_of::<Tss>() as u64 - 1;
        GDT[8] = limit | (tss & 0xff_ffff) << 16 | TSS_AVAILABLE << 40 | (tss >> 24 & 0xff) << 56;
        GDT[9] = tss >> 32;
        for v in 0..32 {
            let h = exception_stubs as *const () as u64 + 16 * v as u64;
            // A gate: handler bits 0-15, its cs, type, handler bits 16-31;
            // then bits 32-63.
            IDT[2 * v] =
                h & 0xffff | KERNEL_CS << 16 | INTERRUPT_GATE << 40 | (h >> 16 & 0xffff) << 48;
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

        wrmsr(MSR_EFER, rdmsr(MSR_EFER) | EFER_SCE);
        wrmsr(MSR_STAR, USER32_CS << 48 | KERNEL_CS << 32);
        wrmsr(MSR_LSTAR, syscall_entry as *const () as u64);
        // What syscall clears in rflags, as in Linux.
        let cleared = RFLAGS_TF | RFLAGS_IF | RFLAGS_DF | RFLAGS_IOPL | RFLAGS_NT | RFLAGS_AC;
        wrmsr(MSR_SFMASK, cleared);

        // Let the program use SSE (OSFXSR, OSXMMEXCPT) and, as Linux does,
        // the extended state the CPU has (OSXSAVE; programs read XCR0 with
        // xgetbv); rdtsc in user mode faults (TSD), so that it reads virtual
        // time.
        asm!(
            "mov {t}, cr4",
            "or {t}, {bits}",
            "mov cr4, {t}",
            t = out(reg) _,
            bits = in(reg) CR4_OSFXSR | CR4_OSXMMEXCPT | CR4_OSXSAVE | CR4_TSD,
        );
        // x87, SSE, AVX, and AVX-512 (opmask, upper ZMM halves, ZMM16-31),
        // those the CPU has; not features a program must ask Linux for.
        let wanted = XCR0_X87 | XCR0_SSE | XCR0_AVX | XCR0_OPMASK | XCR0_ZMM_HI256 | XCR0_HI16_ZMM;
        let xcr0 = core::arch::x86_64::__cpuid_count(CPUID_XSAVE, 0).eax as u64 & wanted;
        asm!("xsetbv", in("ecx") 0, in("eax") xcr0 as u32, in("edx") 0);
        let size = core::arch::x86_64::__cpuid_count(CPUID_XSAVE, 0).ebx as usize;
        assert!(size <= XSAVE_SIZE, "xsave area of {size} bytes");
    }
}

/// SSE3, in CPUID leaf 1's ecx.
const CPUID_SSE3: u32 = 1 << 0;

/// /proc/cpuinfo: CPU 0, and of its flags only SSE3's ("pni"), without
/// which Debian's chromium launcher won't start.
pub fn cpuinfo() -> &'static str {
    if core::arch::x86_64::__cpuid(1).ecx & CPUID_SSE3 != 0 {
        "processor\t: 0\nflags\t\t: pni\n\n"
    } else {
        "processor\t: 0\nflags\t\t:\n\n"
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
