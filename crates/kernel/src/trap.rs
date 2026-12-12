//! Entering and leaving the kernel: the entry points, the program's saved
//! state, and exceptions.

use crate::cpu::{MSR_FS_BASE, RFLAGS_DF, RFLAGS_IF, USER_CS, USER_DS, wrmsr};
use core::arch::{asm, global_asm};
use core::mem::offset_of;
use kernook_abi::{RFLAGS_RESERVED, XSAVE_SIZE};
use linux_raw_sys::general::{
    ARCH_SET_FS, FPE_INTDIV, SEGV_ACCERR, SEGV_MAPERR, SI_KERNEL, SIGFPE, SIGSEGV,
};

global_asm!(
    r#"
    .section .boot, "ax"        // placed first, at KERNEL_ADDR (see build.rs)
    // The VMM starts the vCPU here, with no stack. The kernel's one stack is
    // the RAM below its image (down toward the boot page tables), so rsp
    // starts at the image's first byte; stacks grow down.
    .global _start
_start:
    lea     rsp, [rip + _start]
    call    kmain               // main.rs

    .text
    // A program's `syscall` lands here (LSTAR, cpu.rs) in kernel mode, but
    // the CPU does little else: rcx = the program's rip, r11 = its rflags,
    // and rsp still its stack (an exception would have switched to TSS
    // rsp0 and pushed the frame itself). One CPU and one kernel stack, so
    // no swapgs (Linux's way of reaching per-CPU data): switch stacks
    // through a fixed location, user_rsp. Save all the program's registers
    // as a TrapFrame, which is all of a process's state (switching
    // processes swaps it), laid out as an exception's, so that one return
    // path serves both: the CPU's frame (ss, rsp, rflags, cs, rip), a
    // vector and error code (0 here), the registers.
    .global syscall_entry
syscall_entry:
    mov     [rip + user_rsp], rsp
    lea     rsp, [rip + _start]
    push    {user_ds}
    push    qword ptr [rip + user_rsp]
    push    r11
    push    {user_cs}
    push    rcx
    push    0
    push    0
    .irp    r, r15,r14,r13,r12,r11,r10,r9,r8,rbp,rdi,rsi,rdx,rcx,rbx,rax
    push    \r
    .endr
    // The frame's address is handle_syscall's argument (rdi, the C ABI's
    // first). 22 words is 176 bytes, a multiple of 16, so rsp is 16-byte
    // aligned at the call, as the ABI requires (SSE spills assume it).
    mov     rdi, rsp
    call    handle_syscall
    // Return to the program the TrapFrame at rsp describes: by sysret,
    // which is fast but loads rip from rcx and rflags from r11, so only
    // when the frame's rcx and r11 hold them (after a plain syscall they
    // do: the syscall instruction put them there); else (back from a
    // signal handler, or a new program) by iret, which pops rip, cs,
    // rflags, rsp, and ss from the stack, as from an exception. Linux
    // decides so too.
    .global syscall_return
syscall_return:
    .irp    r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    pop     \r
    .endr
    add     rsp, {rip} - {vector}  // to the CPU's frame
    cmp     rcx, [rsp]          // rip
    jne     by_iret
    cmp     r11, [rsp + {rflags} - {rip}]
    jne     by_iret
    mov     rsp, [rsp + {rsp} - {rip}]
    sysretq

    // One 16-byte stub per CPU exception (vector n at exception_stubs +
    // 16n, which cpu.rs puts in the IDT): push an error code if the CPU
    // didn't, and the vector number. Then save the registers as a
    // TrapFrame and handle it; if that returns (a page fault was
    // resolved), resume. A fault in user mode switches to the kernel stack
    // (TSS rsp0). Only some exceptions come with an error code: double
    // fault (8), the segment and protection faults (10-14: invalid TSS,
    // segment not present, stack, general protection, page fault),
    // alignment check (17), control protection (21), and AMD's 29 and 30;
    // the stubs push a 0 for the rest, so every frame has the same layout.
    .balign 16
    .global exception_stubs
exception_stubs:
    .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    .balign 16
    .if     \n != 8 && (\n < 10 || \n > 14) && \n != 17 && \n != 21 && \n != 29 && \n != 30
    push    0
    .endif
    push    \n
    jmp     exception
    .endr
exception:
    .irp    r, r15,r14,r13,r12,r11,r10,r9,r8,rbp,rdi,rsi,rdx,rcx,rbx,rax
    push    \r
    .endr
    mov     rdi, rsp            // 22 words on a 16-byte aligned stack
    call    handle_exception
    .irp    r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    pop     \r
    .endr
    add     rsp, {rip} - {vector}  // past the vector and error code
by_iret:
    iretq

    .bss
    // The program's rsp while syscall_entry switches stacks: one CPU, so
    // one slot (Linux keeps it per CPU).
user_rsp:
    .quad   0
"#,
    user_cs = const USER_CS,
    user_ds = const USER_DS,
    vector = const offset_of!(TrapFrame, vector),
    rip = const offset_of!(TrapFrame, rip),
    rflags = const offset_of!(TrapFrame, rflags),
    rsp = const offset_of!(TrapFrame, rsp),
);

unsafe extern "C" {
    pub fn _start();
    pub fn syscall_entry();
    pub fn exception_stubs();
}

/// Only setting the TLS pointer (fs's base). Kept in the thread's `fpu`
/// too: with CR4.FSGSBASE off, only this and clone set it, so a switch
/// needn't read it back.
pub fn arch_prctl(fpu: &mut FpuState, code: u64, addr: u64) -> crate::Result<u64> {
    if code != u64::from(ARCH_SET_FS) {
        crate::vmm::missing(format_args!("arch_prctl {code:#x}"));
        return Err(linux_raw_sys::errno::EINVAL);
    }
    fpu.fs_base = addr;
    unsafe { wrmsr(MSR_FS_BASE, addr) };
    Ok(0)
}

/// Start running the program `frame` describes, in user mode.
pub fn enter_user(frame: &TrapFrame) -> ! {
    unsafe { asm!("mov rsp, {}", "jmp syscall_return", in(reg) frame, options(noreturn)) }
}

/// The program's registers, saved by `syscall_entry` or an exception's
/// stub, in one layout (as Linux's pt_regs): with the FpuState, all of a
/// process's state. Linux syscall ABI: number in rax, arguments in rdi,
/// rsi, rdx, r10, r8, r9, result in rax.
#[derive(Clone, Default)]
#[repr(C)]
pub struct TrapFrame {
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
    vector: u64,
    error: u64,
    /// The CPU's frame, as iret takes it.
    rip: u64,
    cs: u64,
    rflags: u64,
    pub rsp: u64,
    ss: u64,
}

impl TrapFrame {
    /// A new program: zeroed registers, as Linux does, and IF.
    pub fn new(entry: u64, sp: u64) -> Self {
        let rflags = RFLAGS_IF | RFLAGS_RESERVED;
        TrapFrame {
            rip: canonical(entry),
            cs: USER_CS,
            rflags,
            rsp: sp,
            ss: USER_DS,
            ..Default::default()
        }
    }

    pub fn args(&self) -> [u64; 6] {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9]
    }

    fn in_user_mode(&self) -> bool {
        self.cs & RPL == USER_RPL
    }

    /// Run the syscall again when the program resumes (rax still holds its
    /// number).
    pub fn restart_syscall(&mut self) {
        self.rip -= 2; // the syscall instruction
    }
    /// A syscall's result as the program sees it: a value, or -errno.
    pub fn set_result(&mut self, ret: crate::Result<u64>) {
        self.rax = ret.unwrap_or_else(|e| -(e as i64) as u64);
    }
    /// End a syscall that was to run again.
    pub fn finish_syscall(&mut self, ret: crate::Result<u64>) {
        self.rip += 2;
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
        let rflags = self.rflags & !FIX_EFLAGS | r[17] & FIX_EFLAGS;
        let s = self;
        [
            s.r8, s.r9, s.r10, s.r11, s.r12, s.r13, s.r14, s.r15, s.rdi, s.rsi, s.rbp, s.rbx,
            s.rdx, s.rax, s.rcx, s.rsp, s.rip,
        ] = r[..17].try_into().unwrap();
        s.rflags = rflags;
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

/// The rest of a process's CPU state: the FPU, SSE, and AVX registers (as
/// xsave saves them; kernook-abi's XCR0), and the TLS pointer (fs's base,
/// which `arch_prctl` keeps). Kernel code uses neither.
#[derive(Clone)]
#[repr(C, align(64))]
pub struct FpuState {
    xsave: [u8; XSAVE_SIZE],
    pub fs_base: u64,
}

/// Linux's FIX_EFLAGS, the rflags a program may change: AC, OF, DF, TF, SF,
/// ZF, AF, PF, CF, RF.
const FIX_EFLAGS: u64 = 0x50dd5;

/// MXCSR, SSE's control and status register: its offset in the xsave area,
/// and its value at reset (every float exception masked, round to nearest).
const MXCSR: usize = 24;
const MXCSR_DEFAULT: u32 = 0x1f80;

impl Default for FpuState {
    /// As after exec: every component in its initial state (the header's
    /// bitmap is zero), and SSE's reset control word.
    fn default() -> Self {
        let mut xsave = [0; XSAVE_SIZE];
        xsave[MXCSR..][..4].copy_from_slice(&MXCSR_DEFAULT.to_le_bytes());
        FpuState { xsave, fs_base: 0 }
    }
}

impl FpuState {
    // xsave and xrstor take a mask of register sets in edx:eax: all ones,
    // every set XCR0 has on. The area must be 64-byte aligned (`align(64)`).
    pub fn save(&mut self) {
        let p = self.xsave.as_mut_ptr();
        unsafe { asm!("xsave64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
    }

    pub fn restore(&self) {
        let p = self.xsave.as_ptr();
        unsafe { asm!("xrstor64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
        unsafe { wrmsr(MSR_FS_BASE, self.fs_base) };
    }
}

/// A rip the program set: if not canonical, 0, where the program faults
/// (sysret and iret would fault in the kernel, sysret on the user's stack).
/// Canonical: x86-64 uses 48 address bits, and bits 63-48 must copy bit 47
/// (the shifts sign-extend it).
fn canonical(rip: u64) -> u64 {
    if (rip as i64) << 16 >> 16 == rip as i64 { rip } else { 0 }
}

const DIVIDE_ERROR: u64 = 0;
const GENERAL_PROTECTION: u64 = 13;
const PAGE_FAULT: u64 = 14;
/// A page fault's error code: the page was present (a protection fault),
/// and the access was a write.
const PF_PRESENT: u64 = 1 << 0;
const PF_WRITE: u64 = 1 << 1;
/// A selector's privilege level, in its low two bits: 3 is user mode.
const RPL: u64 = 0b11;
const USER_RPL: u64 = 3;

#[unsafe(no_mangle)]
extern "C" fn handle_exception(frame: &mut TrapFrame) {
    let cr2: u64;
    unsafe { asm!("mov {}, cr2", out(reg) cr2) };
    if frame.vector == PAGE_FAULT && crate::mm::page_fault(cr2, frame.error & PF_WRITE != 0) {
        return;
    }
    // rdtsc and rdtscp in user mode fault (CR4.TSD); they read virtual
    // time instead. glibc's ld.so uses rdtsc at startup.
    if frame.vector == GENERAL_PROTECTION && frame.in_user_mode() {
        // The faulting instruction's bytes: 0f 31 is rdtsc, 0f 01 f9 rdtscp
        // (which also gives the CPU's number in ecx). Either answers in
        // edx:eax, and the program goes on after it.
        let code = crate::user::bytes(frame.rip, 3).unwrap_or_default();
        let len = match code {
            [0x0f, 0x31, _] => 2,
            [0x0f, 0x01, 0xf9] => {
                frame.rcx = 0; // TSC_AUX: CPU 0
                3
            }
            _ => 0,
        };
        if len > 0 {
            let ns = crate::time::tsc();
            (frame.rax, frame.rdx) = (ns & 0xffff_ffff, ns >> 32);
            frame.rip += len;
            return;
        }
    }
    // Other faults in the program are signals: its handler runs (the JVM
    // reads address 0 for its null checks), or the process ends. An
    // undefined instruction still panics: RDRAND, which Intel's KVM traps,
    // must not pass unnoticed.
    if frame.in_user_mode() {
        let fault = match frame.vector {
            DIVIDE_ERROR => Some((SIGFPE, FPE_INTDIV, frame.rip)),
            GENERAL_PROTECTION => Some((SIGSEGV, SI_KERNEL, 0)),
            PAGE_FAULT if frame.error & PF_PRESENT == 0 => Some((SIGSEGV, SEGV_MAPERR, cr2)),
            PAGE_FAULT => Some((SIGSEGV, SEGV_ACCERR, cr2)),
            _ => None,
        };
        if let Some((sig, code, addr)) = fault {
            return crate::signal::fault(sig, code, addr, frame);
        }
    }
    let mode = if frame.in_user_mode() { "user" } else { "kernel" };
    panic!(
        "exception {} in {mode} mode at rip={:#x}, error code {:#x}, cr2={cr2:#x}",
        frame.vector, frame.rip, frame.error
    );
}
