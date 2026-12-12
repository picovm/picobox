//! The x86-64 CPU, as the kernel uses it: its setup (GDT, TSS, IDT, and
//! LSTAR; the VMM sets the other syscall MSRs, CR4, and XCR0), and
//! entering and leaving the kernel (the entry points, the program's saved
//! state, and exceptions). The VMM enters `_start` here in 64-bit mode, in
//! the higher half (its side is picobox-vmm's `create_vcpu`); page tables
//! are paging.rs's. We use Linux's segment selectors so that programs see
//! the same cs and ss.
//!
//! Sections, in order:
//! - Setup: the segment selectors, GDT, TSS, and IDT, and `init`.
//! - Entering and leaving the kernel: `_start`, the syscall and exception
//!   entries, `enter_user`.
//! - The saved registers: `Regs`.
//! - A thread's CPU state: `Context` (the xsave area, fs's and gs's bases),
//!   `arch_prctl`.
//! - Exceptions: `handle_exception`.

use core::arch::{asm, naked_asm};
use core::mem::offset_of;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::*;

// ## Setup

/// A selector names a GDT entry (`GDT` maps them): its index times 8, with
/// the privilege it is used at (RPL, 0 the kernel, 3 a program) in its low
/// two bits. `sysret` doesn't read the GDT: from STAR's user base
/// (`USER32_CS`, entry 4) it sets cs to the base plus 16 and ss to it plus
/// 8, so the user segments must sit in that order. Programs see cs 0x33
/// and ss 0x2b, as on Linux, in their signal frames.
pub const USER_DS: u64 = USER32_CS + 8; // 0x2b
pub const USER_CS: u64 = USER32_CS + 16; // 0x33

/// The GDT, the table segment selectors index. Linux's layout: entries 2,
/// 3, 5, 6 are kernel code, kernel data, user data, user code (64-bit); 4
/// is the 32-bit code segment sysret would use for a 32-bit program,
/// unused but holding its place; 8-9 the TSS, filled in by `init`; entry 0
/// must be null. In each descriptor, base (0) and limit (0xfffff in 4 KiB
/// units: all, split in two fields) are ignored in long mode. What matters
/// is the byte at bit 40, access: 0x9a present, DPL 0, code, readable;
/// 0x92 the same for data, writable; 0xfa and 0xf2 these at DPL 3. And the
/// nibble at bit 52, flags: 0xa is G and L (64-bit code), 0xc is G and DB
/// (32-bit data).
static mut GDT: [u64; 10] = [
    0,
    0,
    0x00af_9a00_0000_ffff, // kernel code
    0x00cf_9200_0000_ffff, // kernel data
    0,
    0x00cf_f200_0000_ffff, // user data
    0x00af_fa00_0000_ffff, // user code
    0,
    0,
    0,
];
/// The TSS's GDT entry, and its selector.
const TSS_ENTRY: usize = 8;
const TSS_SELECTOR: u64 = TSS_ENTRY as u64 * 8;
/// The TSS descriptor's access byte: present, DPL 0, an available 64-bit
/// TSS.
const TSS_AVAILABLE: u64 = 0x89;
/// The 64-bit TSS. Once a task-switching structure; now it holds only the
/// stacks the CPU switches to: a fault or interrupt in user mode pushes
/// its frame on rsp0, never on the program's stack (which may be bad).
/// Only rsp0 and the I/O map base are used.
#[repr(C, packed)]
struct Tss {
    _reserved: u32,
    /// Where faults in user mode switch to.
    rsp0: u64,
    /// rsp1, rsp2, ist1-7, and reserved words.
    _unused: [u64; 11],
    _reserved_2: u16,
    /// Where the bitmap of ports a program may use starts: past the end,
    /// none, so a program's `in`/`out` faults (only the kernel reaches
    /// the VMM's port).
    iomap_base: u16,
}
static mut TSS: Tss = Tss {
    _reserved: 0,
    rsp0: 0,
    _unused: [0; 11],
    _reserved_2: 0,
    iomap_base: size_of::<Tss>() as u16,
};
/// The CPU's own exceptions, vectors 0-31: all there is to handle here.
const EXCEPTIONS: usize = 32;
/// The IDT: for each vector (an exception's or interrupt's number), the
/// gate to its handler, 16 bytes in long mode, so two words each.
static mut IDT: [u64; 2 * EXCEPTIONS] = [0; 2 * EXCEPTIONS];
/// A gate's access byte: present, DPL 0, an interrupt gate (which also
/// clears IF on entry, though nothing interrupts the guest: no timer, no
/// devices).
const INTERRUPT_GATE: u64 = 0x8e;
/// The same at DPL 3, for `int3` (a breakpoint), which a program may raise.
const USER_INTERRUPT_GATE: u64 = 0xee;

/// The operand of lgdt and lidt: the table's size less one, and where.
#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

fn table_pointer<T>(table: *const T) -> TablePointer {
    TablePointer { limit: (size_of::<T>() - 1) as u16, base: table as u64 }
}

pub fn init() {
    // The one kernel stack, below the kernel's image (_start, below).
    let stack = _start as *const () as u64;
    let tss = &raw mut TSS as u64;
    // SAFETY: once, at boot, before anything else uses the tables (no
    // reference to the `static mut`s is made, only their places written
    // and their addresses taken). The tables are then valid for lgdt,
    // lidt and ltr: the GDT's entries match the selectors in use, each
    // gate points at its stub; LSTAR exists and takes a canonical address.
    unsafe {
        TSS.rsp0 = stack;
        // The TSS descriptor, two entries: limit, base bits 0-23, its type,
        // base bits 24-31; then base bits 32-63. The fields are split where
        // 32-bit x86 put them.
        let limit = size_of::<Tss>() as u64 - 1;
        GDT[TSS_ENTRY] = limit
            | ((tss & 0xff_ffff) << 16)
            | (TSS_AVAILABLE << 40)
            | (((tss >> 24) & 0xff) << 56);
        GDT[TSS_ENTRY + 1] = tss >> 32;
        for v in 0..EXCEPTIONS {
            // Each exception's stub (exception_stubs, below).
            let h = exception_stubs as *const () as u64 + (STUB_SIZE * v) as u64;
            // A gate: handler bits 0-15, its cs, its type, handler bits
            // 16-31; then bits 32-63. DPL 0 but for int3: a program's `int n`
            // faults.
            let gate = if v as u64 == BREAKPOINT { USER_INTERRUPT_GATE } else { INTERRUPT_GATE };
            IDT[2 * v] =
                (h & 0xffff) | (KERNEL_CS << 16) | (gate << 40) | (((h >> 16) & 0xffff) << 48);
            IDT[2 * v + 1] = h >> 32;
        }
        let (gdt, idt) = (table_pointer(&raw const GDT), table_pointer(&raw const IDT));
        // Load the tables and the TSS. The segment registers stay as the
        // VMM set them (picobox-vmm's `create_vcpu`): they already hold
        // what this GDT's entries say. A program starts with null data
        // segments anyway: iret into user mode nulls the kernel's.
        asm!(
            "lgdt [{gdt}]",
            "lidt [{idt}]",
            "ltr {tss:x}",
            gdt = in(reg) &gdt,
            idt = in(reg) &idt,
            tss = in(reg) TSS_SELECTOR,
        );

        // `syscall`'s entry, the one MSR the VMM can't know (it sets EFER's
        // SCE, STAR, and SFMASK, with CR4 and XCR0: its `create_vcpu`).
        wrmsr(MSR_LSTAR, syscall_entry as *const () as u64);
    }
}

// wrmsr: the MSR's number in ecx, its value split in edx:eax. Unsafe: an
// MSR the CPU lacks, or a value it refuses (a non-canonical base), faults
// in the kernel.

unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: the caller's (above).
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32) };
}

// ## Entering and leaving the kernel

/// The registers, in Regs's order: `saved!(push)` pushes them
/// (r15 first, so rax ends lowest, at the frame's start) and `saved!(pop)`
/// pops them, each a string of instructions.
macro_rules! saved {
    ($op:ident) => { saved!($op: rax rbx rcx rdx rsi rdi rbp r8 r9 r10 r11 r12 r13 r14 r15) };
    (pop: $($r:ident)*) => { concat!($("pop ", stringify!($r), "\n"),*) };
    (push:) => { "" };
    (push: $r:ident $($rest:ident)*) => {
        concat!(saved!(push: $($rest)*), "push ", stringify!($r), "\n")
    };
}

/// The VMM starts the vCPU here (the .boot section is placed first, at
/// KERNEL_SLOT's start: build.rs), with no stack. The kernel's one stack is the
/// RAM below its image (down toward the boot page tables), so rsp starts
/// at the image's first byte; stacks grow down.
///
/// The naked functions here (`#[unsafe(naked)]`) are asm alone, with no
/// prologue: each relies on the CPU's state at its entry (said above
/// each) and on Regs's layout (`saved!`, the offsets it names).
#[unsafe(naked)]
#[unsafe(no_mangle)] // the linker's entry, which keeps what it reaches
#[unsafe(link_section = ".boot")]
extern "C" fn _start() -> ! {
    naked_asm!("lea rsp, [rip + {stack}]", "call {kmain}", stack = sym _start, kmain = sym crate::kmain)
}

/// The program's rsp while syscall_entry switches stacks: one CPU, so one
/// slot (Linux keeps it per CPU).
static mut USER_RSP: u64 = 0;

/// A program's `syscall` lands here (LSTAR, `init`) in kernel mode, but
/// the CPU does little else: rcx = the program's rip, r11 = its rflags,
/// and rsp still its stack (an exception would have switched to TSS
/// rsp0 and pushed the frame itself). One CPU and one kernel stack, so
/// no swapgs (Linux's way of reaching per-CPU data): switch stacks
/// through a fixed location, USER_RSP. Save all the program's registers
/// as a Regs, which is all of a process's state (switching processes
/// swaps it), laid out as an exception's, so that a syscall can leave by
/// iret as an exception does: the CPU's frame (ss, rsp, rflags, cs, rip),
/// a vector and error code (0 here), the registers.
#[unsafe(naked)]
extern "C" fn syscall_entry() -> ! {
    naked_asm!(
        "mov [rip + {user_rsp}], rsp",
        "lea rsp, [rip + {stack}]",
        "push {user_ds}",
        "push qword ptr [rip + {user_rsp}]",
        "push r11",
        "push {user_cs}",
        "push rcx",
        "push 0",
        "push 0",
        saved!(push),
        // The frame's address is handle_syscall's argument (rdi, the C
        // ABI's first). 22 words is 176 bytes, a multiple of 16, so rsp is
        // 16-byte aligned at the call, as the ABI requires (SSE spills
        // assume it).
        "mov rdi, rsp",
        "call {handle_syscall}",
        "jmp {syscall_return}",
        user_rsp = sym USER_RSP,
        stack = sym _start,
        user_ds = const USER_DS,
        user_cs = const USER_CS,
        handle_syscall = sym crate::handle_syscall,
        syscall_return = sym syscall_return,
    )
}

/// Return to the program the Regs at rsp describes: by sysret,
/// which is fast but loads rip from rcx and rflags from r11, so only
/// when the frame's rcx and r11 hold them (after a plain syscall they
/// do: the syscall instruction put them there); else (back from a
/// signal handler, or a new program) by iret, which pops rip, cs,
/// rflags, rsp, and ss from the stack, as from an exception. Linux
/// decides so too. rip is always canonical, which sysret needs (else it
/// faults in the kernel, on the program's stack): no mapping passes
/// `TASK_SIZE_MAX` (`mm::mmap`), and `rt_sigreturn` canonicalizes rip.
#[unsafe(naked)]
extern "C" fn syscall_return() -> ! {
    naked_asm!(
        saved!(pop),
        "add rsp, {rip} - {vector}", // to the CPU's frame
        "cmp rcx, [rsp]",            // rip
        "jne 2f",
        "cmp r11, [rsp + {rflags} - {rip}]",
        "jne 2f",
        "mov rsp, [rsp + {rsp} - {rip}]",
        "sysretq",
        "2: iretq",
        vector = const offset_of!(Regs, vector),
        rip = const offset_of!(Regs, rip),
        rflags = const offset_of!(Regs, rflags),
        rsp = const offset_of!(Regs, rsp),
    )
}

/// Each exception stub's size: `exception_stubs` aligns each to it.
const STUB_SIZE: usize = 16;

/// One stub per CPU exception (vector n at exception_stubs + n * STUB_SIZE,
/// which `init` puts in the IDT): push an error code if the CPU didn't,
/// and the vector number, then go on to `exception_entry`. Only some
/// exceptions come with an error code: double fault (8), the segment and
/// protection faults (10-14: invalid TSS, segment not present, stack,
/// general protection, page fault), alignment check (17), control
/// protection (21), and AMD's 29 and 30; the stubs push a 0 for the rest,
/// so every frame has the same layout. The first `.balign` aligns the
/// function's own section too, so stub 0 is at its start.
#[unsafe(naked)]
extern "C" fn exception_stubs() -> ! {
    naked_asm!(
        ".set n, 0",
        ".rept {exceptions}",
        ".balign {stub_size}",
        ".if n != 8 && (n < 10 || n > 14) && n != 17 && n != 21 && n != 29 && n != 30",
        "push 0",
        ".endif",
        "push n",
        "jmp {exception_entry}",
        ".set n, n + 1",
        ".endr",
        exceptions = const EXCEPTIONS,
        stub_size = const STUB_SIZE,
        exception_entry = sym exception_entry,
    )
}

/// Save the registers as a Regs and handle it; if that returns (a
/// page fault was resolved), resume. For a fault in user mode the CPU
/// has switched to the kernel stack (TSS rsp0).
#[unsafe(naked)]
extern "C" fn exception_entry() -> ! {
    naked_asm!(
        saved!(push),
        "cld", // the program's DF, which iretq gives back: the kernel's copies want it clear
        "mov rdi, rsp", // 22 words on a 16-byte aligned stack
        "call {handle_exception}",
        saved!(pop),
        "add rsp, {rip} - {vector}", // past the vector and error code
        "iretq",
        handle_exception = sym handle_exception,
        vector = const offset_of!(Regs, vector),
        rip = const offset_of!(Regs, rip),
    )
}

/// Start running the program `regs` describes, in user mode.
pub fn enter_user(regs: &Regs) -> ! {
    // SAFETY: syscall_return pops a Regs from rsp and leaves for user
    // mode; the kernel's stack above is abandoned, as the kernel enters
    // again at its top (TSS rsp0, `syscall_entry`).
    unsafe { asm!("mov rsp, {}", "jmp {}", in(reg) regs, sym syscall_return, options(noreturn)) }
}

// ## The saved registers

/// The program's registers, saved by `syscall_entry` or
/// `exception_entry`, in one layout (as Linux's pt_regs): with the rest of
/// `Context`, all of a thread's state. Linux syscall ABI: number in rax,
/// arguments in rdi, rsi, rdx, r10, r8, r9, result in rax.
#[derive(Clone, Default)]
#[repr(C)]
pub struct Regs {
    pub rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    /// An exception's vector and error code (pushed by its stub); 0 for a
    /// syscall.
    pub vector: u64,
    pub error: u64,
    /// The CPU's frame, as iret takes it.
    rip: u64,
    cs: u64,
    rflags: u64,
    pub rsp: u64,
    ss: u64,
}

/// The syscall instruction's length (0f 05): a syscall's rip is past it.
const SYSCALL_LEN: u64 = 2;

/// Linux's FIX_EFLAGS, the rflags a program may change: AC, OF, DF, TF, SF,
/// ZF, AF, PF, CF, RF.
const FIX_EFLAGS: u64 = 0x50dd5;

impl Regs {
    /// A new program: zeroed registers, as Linux does, and IF.
    pub fn new(entry: u64, sp: u64) -> Self {
        Regs {
            rip: canonical(entry),
            cs: USER_CS,
            rflags: RFLAGS_IF | RFLAGS_RESERVED,
            rsp: sp,
            ss: USER_DS,
            ..Default::default()
        }
    }

    pub fn args(&self) -> [u64; 6] {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9]
    }

    fn in_user_mode(&self) -> bool {
        self.cs & 0b11 == 3 // the selector's privilege level (RPL): 3, a program's
    }

    /// Run the syscall again when the program resumes (rax still holds its
    /// number).
    pub fn rewind_syscall(&mut self) {
        self.rip -= SYSCALL_LEN;
    }
    /// A syscall's result as the program sees it: a value, or -errno.
    pub fn set_result(&mut self, ret: crate::Result<u64>) {
        self.rax = ret.unwrap_or_else(|e| -(e as i64) as u64);
    }
    /// End a syscall that was to run again.
    pub fn finish_syscall(&mut self, ret: crate::Result<u64>) {
        self.rip += SYSCALL_LEN;
        self.set_result(ret);
    }
    /// The registers in a signal frame's order (Linux's sigcontext): r8 to
    /// r15, rdi, rsi, rbp, rbx, rdx, rax, rcx, rsp, rip, rflags.
    pub fn sigcontext(&self) -> [u64; 18] {
        let s = self;
        [
            s.r8, s.r9, s.r10, s.r11, s.r12, s.r13, s.r14, s.r15, s.rdi, s.rsi, s.rbp, s.rbx,
            s.rdx, s.rax, s.rcx, s.rsp, s.rip, s.rflags,
        ]
    }

    /// Back from a signal handler. Of rflags, only what a program may
    /// change comes back.
    pub fn set_sigcontext(&mut self, r: [u64; 18]) {
        let s = self;
        [
            s.r8, s.r9, s.r10, s.r11, s.r12, s.r13, s.r14, s.r15, s.rdi, s.rsi, s.rbp, s.rbx,
            s.rdx, s.rax, s.rcx, s.rsp, s.rip,
        ] = r[..17].try_into().unwrap();
        s.rflags = (s.rflags & !FIX_EFLAGS) | (r[17] & FIX_EFLAGS);
        s.rip = canonical(s.rip);
    }

    /// Enter `handler(sig, info, uc)` with the stack at `sp`, which holds the
    /// address to return to; DF clear, as the ABI wants at a call.
    pub fn enter_handler(&mut self, handler: u64, sp: u64, args: [u64; 3]) {
        self.rip = canonical(handler);
        self.rsp = sp;
        self.rax = 0;
        [self.rdi, self.rsi, self.rdx] = args;
        self.rflags &= !RFLAGS_DF;
    }
}

/// A rip the program set: if not canonical, 0, where the program faults
/// (sysret and iret would fault in the kernel, sysret on the user's stack).
/// Canonical: x86-64 uses 48 address bits, and bits 63-48 must copy bit 47
/// (the shifts sign-extend it).
fn canonical(rip: u64) -> u64 {
    if (rip as i64) << 16 >> 16 == rip as i64 { rip } else { 0 }
}

// ## A thread's CPU state

/// A thread's CPU state while it is off the CPU: its registers, the FPU,
/// SSE, and AVX registers (as xsave saves them; picobox-abi's XCR0), the
/// TLS pointer (fs's base), and gs's base, which `arch_prctl` keeps.
/// Kernel code uses none of the last three.
#[derive(Clone)]
#[repr(C, align(64))]
pub struct Context {
    xsave: [u8; XSAVE_SIZE],
    pub fs_base: u64,
    pub regs: Regs,
    gs_base: u64,
}

/// arch_prctl's code for gs's base (Linux's asm/prctl.h; linux-raw-sys
/// has only ARCH_SET_FS).
const ARCH_SET_GS: u32 = 0x1001;
const ARCH_GET_GS: u32 = 0x1004;
/// Linux's highest user address plus one, less a guard page.
pub const TASK_SIZE_MAX: u64 = (1 << 47) - crate::frame::PAGE;

/// Offsets in the xsave area: MXCSR, SSE's control and status register (its
/// upper 16 bits reserved), in the legacy part; the header's XSTATE_BV (the
/// register sets the area holds) and XCOMP_BV (0: the standard form), then
/// a reserved word.
const MXCSR: usize = 24;
const XSTATE_BV: usize = 512;
const XCOMP_BV: usize = 520;
/// MXCSR's reset value: every float exception masked, round to nearest.
const MXCSR_DEFAULT: u32 = 0x1f80;

/// Setting the TLS pointer (fs's base), or gs's base (Thunderbird's
/// wasm2c sandboxes point it at their memory). Kept in the thread's `arch`
/// too: with CR4.FSGSBASE off, only this and clone set them, so a switch
/// needn't read them back.
pub fn arch_prctl(arch: &mut Context, code: u64, addr: u64) -> crate::Result<u64> {
    // Wine's exception path reads gs's base back, into `addr`.
    if code as u32 == ARCH_GET_GS {
        crate::user::write_struct(addr, &arch.gs_base)?;
        return Ok(0);
    }
    let base = match code as u32 {
        ARCH_SET_FS => &mut arch.fs_base,
        ARCH_SET_GS => &mut arch.gs_base,
        _ => return Err(missing!(EINVAL, "arch_prctl {code:#x}")),
    };
    // Past the program's half, as Linux refuses it: a non-canonical base
    // would fault our wrmsr.
    if addr >= TASK_SIZE_MAX {
        return Err(EPERM);
    }
    *base = addr;
    arch.write_bases();
    Ok(0)
}

impl Default for Context {
    /// As after exec: every component in its initial state (the header's
    /// bitmap is zero), and SSE's reset control word.
    fn default() -> Self {
        let mut xsave = [0; XSAVE_SIZE];
        xsave[MXCSR..][..4].copy_from_slice(&MXCSR_DEFAULT.to_le_bytes());
        Context { xsave, fs_base: 0, gs_base: 0, regs: Regs::default() }
    }
}

impl Context {
    // xsave and xrstor take a mask of register sets in edx:eax: all ones,
    // every set XCR0 has on. The area must be 64-byte aligned (`align(64)`).
    pub fn save_fpu(&mut self) {
        let p = self.xsave.as_mut_ptr();
        // SAFETY: the area is 64-byte aligned and XSAVE_SIZE, all that
        // XCR0's sets take; xsave writes only it.
        unsafe { asm!("xsave64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
    }

    /// The registers as a signal frame holds them: the xsave area.
    pub fn area(&self) -> &[u8; XSAVE_SIZE] {
        &self.xsave
    }

    /// The registers a signal frame gives back (none: the initial state),
    /// if xrstor would take them; false for an area it would fault on,
    /// which Linux's rt_sigreturn ends with SIGSEGV.
    pub fn set_area(&mut self, area: Option<[u8; XSAVE_SIZE]>) -> bool {
        let Some(area) = area else {
            self.xsave = Context::default().xsave;
            return true;
        };
        let word = |at: usize| u64::from_le_bytes(area[at..][..8].try_into().unwrap());
        let mxcsr = u32::from_le_bytes(area[MXCSR..][..4].try_into().unwrap());
        let reserved = word(XCOMP_BV) | word(XCOMP_BV + 8);
        if mxcsr >> 16 != 0 || word(XSTATE_BV) & !XCR0 != 0 || reserved != 0 {
            return false;
        }
        self.xsave = area;
        true
    }

    pub fn restore_fpu_and_bases(&self) {
        let p = self.xsave.as_ptr();
        // SAFETY: as `save_fpu`'s; and the area is one xsave wrote, the initial
        // one, or one `set_area` checked has nothing xrstor faults on.
        unsafe { asm!("xrstor64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
        self.write_bases();
    }

    fn write_bases(&self) {
        // SAFETY: both bases are canonical: 0, or an address in the
        // program's half (`arch_prctl` and clone's CLONE_SETTLS refuse others).
        unsafe { wrmsr(MSR_FS_BASE, self.fs_base) };
        // SAFETY: as above.
        unsafe { wrmsr(MSR_GS_BASE, self.gs_base) };
    }
}

// ## Exceptions

const DIVIDE_ERROR: u64 = 0;
const DEBUG: u64 = 1;
const BREAKPOINT: u64 = 3;
const INVALID_OPCODE: u64 = 6;
const STACK_SEGMENT: u64 = 12;
const GENERAL_PROTECTION: u64 = 13;
pub const PAGE_FAULT: u64 = 14;
/// x87 (#MF, with CR0.NE) and SSE (#XM, with CR4.OSXMMEXCPT) exceptions
/// a program unmasked (feenableexcept).
const X87_FPU: u64 = 16;
const SIMD_FP: u64 = 19;
/// A page fault's error code: the page was present (a protection fault);
/// the access was a write.
const PF_PROT: u64 = 1 << 0;
const PF_WRITE: u64 = 1 << 1;
/// rdtsc and rdtscp, which fault in user mode (CR4.TSD) and are emulated;
/// rdtscp also gives the CPU's number in ecx.
const RDTSC: [u8; 2] = [0x0f, 0x31];
const RDTSCP: [u8; 3] = [0x0f, 0x01, 0xf9];
/// int 0x80, Linux's 32-bit syscall entry, a general-protection fault here.
const INT_80: [u8; 2] = [0xcd, 0x80];

extern "C" fn handle_exception(regs: &mut Regs) {
    let cr2: u64;
    // SAFETY: reads a register (the faulting address), no memory.
    unsafe { asm!("mov {}, cr2", out(reg) cr2) };
    // One `page_fault` refuses during a syscall (the kernel's, as no program
    // code runs then) or `user::on_its_own`, in the program's half, is
    // absorbed (`user::absorb`).
    let write = regs.error & PF_WRITE != 0;
    let paged = (regs.vector == PAGE_FAULT).then(|| crate::mm::page_fault(cr2, write));
    // RAM can't hold the page: in a syscall, which can't be abandoned half
    // done, or for pid 1, whose end is the run's, the run ends as before.
    if paged == Some(Err(SIGKILL)) {
        let pid_1 = crate::process::process().pid == 1;
        if !regs.in_user_mode() || pid_1 {
            crate::frame::out_of_memory();
        }
    }
    let absorbed = matches!(paged, Some(Err(_))) && crate::user::absorb(cr2);
    if paged == Some(Ok(())) || absorbed {
        return;
    }
    if regs.in_user_mode() {
        // rdtsc and rdtscp in user mode fault (CR4.TSD); they read virtual
        // time instead. glibc's ld.so uses rdtsc at startup. An int 0x80
        // faults too, and is logged.
        if regs.vector == GENERAL_PROTECTION {
            // The faulting instruction's bytes; both instructions answer in
            // edx:eax, and the program goes on after it.
            let code = crate::user::read_if_mapped::<[u8; 3]>(regs.rip).unwrap_or_default();
            let len = if code.starts_with(&RDTSC) {
                RDTSC.len()
            } else if code == RDTSCP {
                regs.rcx = 0; // TSC_AUX: CPU 0
                RDTSCP.len()
            } else {
                0
            };
            if len > 0 {
                let ns = crate::time::tsc();
                (regs.rax, regs.rdx) = (ns & 0xffff_ffff, ns >> 32);
                regs.rip += len as u64;
                return crate::sched::rdtsc_done(regs);
            }
            if code.starts_with(&INT_80) {
                missing!("int 0x80 from 64-bit code (SIGSEGV)");
            }
        }
        // Other faults in the program are signals: its handler runs (the JVM
        // reads address 0 for its null checks), or the process ends.
        let signal = match regs.vector {
            DIVIDE_ERROR => Some((SIGFPE, FPE_INTDIV, regs.rip)),
            // Linux's code names the first unmasked flag; "unknown" is enough
            // for a program that unmasked one.
            X87_FPU | SIMD_FP => Some((SIGFPE, FPE_FLTUNK, regs.rip)),
            DEBUG => Some((SIGTRAP, TRAP_TRACE, regs.rip)), // the trap flag (popf, sigreturn)
            BREAKPOINT => Some((SIGTRAP, SI_KERNEL, 0)),    // int3: Linux's code and address
            INVALID_OPCODE => {
                // Logged: RDRAND, which Intel's KVM traps, must not pass unnoticed.
                missing!("an undefined instruction (SIGILL)");
                Some((SIGILL, ILL_ILLOPN, regs.rip))
            }
            STACK_SEGMENT => Some((SIGBUS, SI_KERNEL, 0)), // a stack pointer not canonical
            GENERAL_PROTECTION => Some((SIGSEGV, SI_KERNEL, 0)),
            PAGE_FAULT if paged == Some(Err(SIGBUS)) => Some((SIGBUS, BUS_ADRERR, cr2)),
            PAGE_FAULT if paged == Some(Err(SIGKILL)) => Some((SIGKILL, SI_KERNEL, 0)),
            PAGE_FAULT if regs.error & PF_PROT == 0 => Some((SIGSEGV, SEGV_MAPERR, cr2)),
            PAGE_FAULT => Some((SIGSEGV, SEGV_ACCERR, cr2)),
            _ => None,
        };
        if let Some((sig, code, addr)) = signal {
            return crate::signal::fault(sig, code, addr, regs);
        }
        // The VMM's watchdog: the program ran on without a syscall.
        if regs.vector == PREEMPT_VECTOR as u64 {
            return crate::sched::preempted(regs);
        }
    }
    let mode = if regs.in_user_mode() { "user" } else { "kernel" };
    panic!(
        "exception {} in {mode} mode at rip={:#x}, error code {:#x}, cr2={cr2:#x}",
        regs.vector, regs.rip, regs.error
    );
}
