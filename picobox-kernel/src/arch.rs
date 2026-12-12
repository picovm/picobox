//! The x86-64 CPU, as the kernel uses it: its setup (GDT, TSS, IDT, and
//! LSTAR; the VMM sets the other syscall MSRs, CR4, and XCR0), and
//! entering and leaving the kernel (the entry points, the program's saved
//! state, and exceptions, which main.rs's `handle_exception` handles).
//! The VMM enters `_start` here in 64-bit mode, in the higher half (its
//! side is picobox-vmm's `create_vcpu`); page tables are paging.rs's. We
//! use Linux's segment selectors so that programs see the same cs and ss.
//!
//! Sections, in order:
//! - Setup: the segment selectors, GDT, TSS, and IDT, and `init`.
//! - Entering and leaving the kernel: `_start`, the syscall and exception
//!   entries, `enter_user`.
//! - The saved registers: `Regs`.
//! - A thread's CPU state: `Context` (the xsave area, fs's and gs's bases).
//! - The direct map: `phys`.
//! - Copying and filling memory: `memcpy`, `memset`.

use crate::BREAKPOINT;
use core::arch::{asm, naked_asm};
use core::ffi::c_void;
use core::mem::offset_of;
use picobox_abi::*;

// ## Setup

/// A selector names a GDT entry (`GDT` maps them): it is the entry's index
/// times 8, with the privilege it is used at (RPL: 0 for the kernel, 3 for
/// a program) in its low two bits. `sysret` doesn't read the GDT: it takes
/// STAR's user base (`USER32_CS`, entry 4) and sets cs to the base plus 16
/// and ss to the base plus 8, so the user segments must sit in that order.
/// Programs see cs 0x33 and ss 0x2b in their signal frames, as on Linux.
pub const USER_DS: u64 = USER32_CS + 8; // 0x2b
pub const USER_CS: u64 = USER32_CS + 16; // 0x33

/// The GDT, the table that segment selectors index. It has Linux's layout:
/// entries 2, 3, 5, and 6 are kernel code, kernel data, user data, and user
/// code (64-bit); entry 4 is the 32-bit code segment sysret would use for a
/// 32-bit program, unused but holding its place; entries 8-9 are the TSS,
/// filled in by `init`; entry 0 must be null. In each descriptor, the base
/// (0) and the limit (0xfffff in 4 KiB units, meaning all memory, split in
/// two fields) are ignored in long mode. What matters is the access byte at
/// bit 40: 0x9a is present, DPL 0, code, readable; 0x92 is the same for
/// data, writable; 0xfa and 0xf2 are these at DPL 3. The flags nibble at
/// bit 52 matters too: 0xa is G and L (64-bit code), 0xc is G and DB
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
/// The 64-bit TSS. It was once a task-switching structure; now it holds
/// only the stacks the CPU switches to, so a fault or interrupt in user
/// mode pushes its frame on rsp0, never on the program's stack (which may
/// be bad). Only rsp0 and the I/O map base are used.
#[repr(C, packed)]
struct Tss {
    _reserved: u32 = 0,
    /// Where faults in user mode switch to.
    rsp0: u64 = 0,
    /// rsp1, rsp2, ist1-7, and reserved words.
    _unused: [u64; 11] = [0; 11],
    _reserved_2: u16 = 0,
    /// Where the bitmap of ports a program may use starts. It points past
    /// the end, so there is no bitmap and a program's `in`/`out` faults
    /// (only the kernel reaches the VMM's port).
    iomap_base: u16 = size_of::<Tss>() as u16,
}
static mut TSS: Tss = Tss { .. };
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
        for vector in 0..EXCEPTIONS {
            // Each exception's stub (exception_stubs, below).
            let handler = exception_stubs as *const () as u64 + (STUB_SIZE * vector) as u64;
            // A gate: handler bits 0-15, its cs, its type, handler bits
            // 16-31; then bits 32-63. DPL 0 but for int3: a program's `int n`
            // faults.
            let gate =
                if vector as u64 == BREAKPOINT { USER_INTERRUPT_GATE } else { INTERRUPT_GATE };
            IDT[2 * vector] = (handler & 0xffff)
                | (KERNEL_CS << 16)
                | (gate << 40)
                | (((handler >> 16) & 0xffff) << 48);
            IDT[2 * vector + 1] = handler >> 32;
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

        // `syscall`'s entry point, the one MSR the VMM can't know. (The VMM
        // sets EFER's SCE, STAR, and SFMASK, with CR4 and XCR0, in its
        // `create_vcpu`.)
        wrmsr(MSR_LSTAR, syscall_entry as *const () as u64);
    }
}

// wrmsr takes the MSR's number in ecx and its value split in edx:eax. It is
// unsafe because an MSR the CPU lacks, or a value it refuses (a
// non-canonical base), faults in the kernel.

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

/// The VMM starts the vCPU here, with no stack (build.rs places the .boot
/// section first, at KERNEL_SLOT's start). The kernel's one stack is the
/// RAM below its image, down to the second page of the first GiB, so rsp
/// starts at the image's first byte; stacks grow down. All that room, as
/// the kernel recurses (a vnode's parents let go, a path's walk): 20,000
/// nested directories once overflowed a smaller one (tests/syscalls'
/// deepdirs.rs).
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

/// A program's `syscall` lands here (LSTAR, set by `init`) in kernel mode,
/// but the CPU does little else: it puts the program's rip in rcx and its
/// rflags in r11, and leaves rsp on the program's stack (an exception would
/// have switched to TSS rsp0 and pushed the frame itself). With one CPU and
/// one kernel stack there is no swapgs (Linux's way of reaching per-CPU
/// data): stacks are switched through a fixed location, USER_RSP. All the
/// program's registers are saved as a Regs, which is all of a process's
/// state (switching processes swaps it). A Regs is laid out as an
/// exception's frame, so that a syscall can leave by iret as an exception
/// does: the CPU's frame (ss, rsp, rflags, cs, rip), a vector and error
/// code (0 here), then the registers.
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

/// Return to the program that the Regs at rsp describes. This uses sysret,
/// which is fast but loads rip from rcx and rflags from r11, so only when
/// the frame's rcx and r11 hold them (after a plain syscall they do,
/// because the syscall instruction put them there). Otherwise (back from a
/// signal handler, or for a new program) it uses iret, which pops rip, cs,
/// rflags, rsp, and ss from the stack, as from an exception. Linux decides
/// the same way. rip is always canonical, which sysret needs (else it
/// faults in the kernel, on the program's stack), because no mapping
/// passes `TASK_SIZE_MAX` (`mm::mmap`) and `rt_sigreturn` canonicalizes rip.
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
        handle_exception = sym crate::handle_exception,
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

/// The program's registers, saved by `syscall_entry` or `exception_entry`
/// in one layout, so that a signal works on the frame a fault or a syscall
/// saved. With the rest of `Context`, they are all of a thread's state.
/// The Linux syscall ABI puts the number in rax, the arguments in rdi, rsi,
/// rdx, r10, r8, and r9, and the result in rax.
#[derive(Clone, Default)]
#[repr(C)]
pub struct Regs {
    pub rax: u64,
    rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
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
    pub rip: u64,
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
            rip: canonical_or_zero(entry),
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

    pub fn is_in_user_mode(&self) -> bool {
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
    pub fn end_rewound_syscall(&mut self, ret: crate::Result<u64>) {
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
        s.rip = canonical_or_zero(s.rip);
    }

    /// Enter `handler(sig, info, uc)` with the stack at `sp`, which holds the
    /// address to return to; DF clear, as the ABI wants at a call.
    pub fn enter_handler(&mut self, handler: u64, sp: u64, args: [u64; 3]) {
        self.rip = canonical_or_zero(handler);
        self.rsp = sp;
        self.rax = 0;
        [self.rdi, self.rsi, self.rdx] = args;
        self.rflags &= !RFLAGS_DF;
    }
}

/// A rip the program set, or 0 if it is not canonical, so that the program
/// faults there (sysret and iret would fault in the kernel, sysret on the
/// user's stack). An address is canonical when bits 63-48 copy bit 47,
/// because x86-64 uses 48 address bits (the shifts sign-extend it).
fn canonical_or_zero(rip: u64) -> u64 {
    if (rip as i64) << 16 >> 16 == rip as i64 { rip } else { 0 }
}

// ## A thread's CPU state

/// A thread's CPU state while it is off the CPU: its registers; the FPU,
/// SSE, and AVX registers (as xsave saves them; see picobox-abi's XCR0);
/// the TLS pointer (fs's base); and gs's base, which `arch_prctl` keeps.
/// Kernel code uses none of the last three.
#[derive(Clone)]
#[repr(C, align(64))]
pub struct Context {
    xsave: [u8; XSAVE_SIZE],
    pub fs_base: u64,
    pub regs: Regs,
    pub gs_base: u64,
}

/// Offsets in the xsave area. MXCSR, SSE's control and status register
/// (its upper 16 bits reserved), is in the legacy part. The header holds
/// XSTATE_BV (the register sets the area holds) and XCOMP_BV (0 for the
/// standard form), then a reserved word.
const MXCSR: usize = 24;
pub(crate) const XSTATE_BV: usize = 512;
const XCOMP_BV: usize = 520;
/// MXCSR's reset value: every float exception masked, round to nearest.
const MXCSR_DEFAULT: u32 = 0x1f80;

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

    /// Take the registers a signal frame gives back (`None` means the
    /// initial state) if xrstor would accept them. Returns false for an
    /// area xrstor would fault on, which Linux's rt_sigreturn ends with
    /// SIGSEGV.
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

    pub fn write_bases(&self) {
        // SAFETY: both bases are canonical: 0, or an address in the
        // program's half (`arch_prctl` and clone's CLONE_SETTLS refuse others).
        unsafe { wrmsr(MSR_FS_BASE, self.fs_base) };
        // SAFETY: as above.
        unsafe { wrmsr(MSR_GS_BASE, self.gs_base) };
    }
}

// ## The direct map

/// The kernel's address for physical address `p`: the direct map, the
/// kernel's half, which the boot page tables map.
pub const fn phys(p: u64) -> *mut u8 {
    (DIRECT_MAP + p) as *mut u8
}

// ## Copying and filling memory

// The kernel's memcpy and memset, each one `rep movsb` or `rep stosb`, as
// Linux's are on a CPU with ERMS (enhanced rep movsb and stosb), which the
// guest's CPUID has. compiler_builtins' versions, which these replace
// (theirs are weak symbols), test only for the `ermsb` feature, which the
// precompiled core lacks, so they align and copy in three rep
// instructions; one rep movsb is 6-7% faster on fork's wall time.
// memmove is left to compiler_builtins, to keep this change small.
#[unsafe(naked)]
#[unsafe(no_mangle)]
unsafe extern "C" fn memcpy(dest: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    naked_asm!("mov rax, rdi", "mov rcx, rdx", "rep movsb", "ret")
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
unsafe extern "C" fn memset(dest: *mut c_void, c: i32, n: usize) -> *mut c_void {
    naked_asm!("mov eax, esi", "mov rcx, rdx", "mov rdx, rdi", "rep stosb", "mov rax, rdx", "ret")
}
