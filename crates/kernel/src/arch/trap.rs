//! Entering and leaving the kernel: the entry points, the program's saved
//! state, and exceptions.

use super::{MSR_FS_BASE, MSR_GS_BASE, RFLAGS_DF, RFLAGS_IF, RFLAGS_RESERVED, wrmsr};
use crate::proc::Fault;
use core::arch::{asm, global_asm};
use linux_raw_sys::general::{
    ARCH_SET_FS, FPE_INTDIV, SEGV_ACCERR, SEGV_MAPERR, SI_KERNEL, SIGFPE, SIGKILL, SIGSEGV,
};

global_asm!(
    r#"
    .section .boot, "ax"        // placed first, at KERNEL_ADDR (see build.rs)
    .global _start
_start:
    lea     rsp, [rip + _start] // kernel stack grows down from our image
    call    kmain

    .text
    // syscall: rcx = the program's rip, r11 = its rflags, rsp still its
    // stack. One CPU and one kernel stack, so no swapgs: switch stacks
    // through a fixed location. Save all the program's registers as a
    // TrapFrame, which is all of a process's state: switching processes
    // swaps it.
    .global syscall_entry
syscall_entry:
    mov     [rip + user_rsp], rsp
    lea     rsp, [rip + _start]
    push    qword ptr [rip + user_rsp]
    push    r11
    push    rcx
    .irp    r, r15,r14,r13,r12,r11,r10,r9,r8,rbp,rdi,rsi,rdx,rcx,rbx,rax
    push    \r
    .endr
    mov     rdi, rsp            // 18 words on a 16-byte aligned stack
    call    handle_syscall
    // Return to the program the TrapFrame at rsp describes: by sysret,
    // which loads rip from rcx and rflags from r11, unless those must keep
    // other values (back from a signal handler), as Linux decides; then by
    // iret, through a frame built in iret_frame.
    .global syscall_return
syscall_return:
    mov     rax, [rsp + 2*8]
    cmp     rax, [rsp + 15*8]
    jne     1f
    mov     rax, [rsp + 10*8]
    cmp     rax, [rsp + 16*8]
    jne     1f
    .irp    r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    pop     \r
    .endr
    pop     rcx                 // rip
    pop     r11                 // rflags
    pop     rsp
    sysretq
1:
    mov     rax, [rsp + 15*8]
    mov     [rip + iret_frame], rax
    mov     qword ptr [rip + iret_frame + 8], {user_cs}
    mov     rax, [rsp + 16*8]
    mov     [rip + iret_frame + 16], rax
    mov     rax, [rsp + 17*8]
    mov     [rip + iret_frame + 24], rax
    mov     qword ptr [rip + iret_frame + 32], {user_ds}
    .irp    r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    pop     \r
    .endr
    lea     rsp, [rip + iret_frame]
    iretq

    // One 16-byte stub per CPU exception: push an error code if the CPU
    // didn't, and the vector number. Then save the registers as an
    // ExceptionFrame and handle it; if that returns (a page fault was
    // resolved), resume. A fault in user mode switches to the kernel stack
    // (TSS rsp0).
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
    add     rsp, 16             // vector and error code
    iretq

    .bss
user_rsp:
    .quad   0
iret_frame:
    .quad   0, 0, 0, 0, 0
"#,
    user_cs = const super::USER_CS,
    user_ds = const super::USER_DS,
);

unsafe extern "C" {
    pub fn _start();
    pub fn syscall_entry();
    pub fn exception_stubs();
}

/// arch_prctl's code for gs's base, which linux-raw-sys lacks.
const ARCH_SET_GS: u32 = 0x1001;

/// The TLS pointer: fs's base, or gs's (Wine keeps a Windows thread's TEB
/// there). Kept in the thread's `fpu` too: with CR4.FSGSBASE off, only this
/// and clone set a base, so a switch needn't read them back.
pub fn arch_prctl(fpu: &mut FpuState, code: u64, addr: u64) -> crate::Result<u64> {
    let (base, msr) = match code as u32 {
        ARCH_SET_FS => (&mut fpu.fs_base, MSR_FS_BASE),
        ARCH_SET_GS => (&mut fpu.gs_base, MSR_GS_BASE),
        _ => {
            crate::host::missing(format_args!("arch_prctl {code:#x} (EINVAL)"));
            return Err(linux_raw_sys::errno::EINVAL);
        }
    };
    *base = addr;
    unsafe { wrmsr(msr, addr) };
    Ok(0)
}

/// Start running the program `frame` describes, in user mode.
pub fn enter_user(frame: &TrapFrame) -> ! {
    unsafe { asm!("mov rsp, {}", "jmp syscall_return", in(reg) frame, options(noreturn)) }
}

/// The program's registers, saved by `syscall_entry`: with the FpuState,
/// all of a process's state. Linux syscall ABI: number in rax, arguments
/// in rdi, rsi, rdx, r10, r8, r9, result in rax.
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
    rip: u64,
    rflags: u64,
    pub rsp: u64,
}

impl TrapFrame {
    /// A new program: zeroed registers, as Linux does, and IF.
    pub fn new(entry: u64, sp: u64) -> Self {
        let rflags = RFLAGS_IF | RFLAGS_RESERVED;
        TrapFrame { rip: canonical(entry), rsp: sp, rflags, ..Default::default() }
    }

    pub fn args(&self) -> [u64; 6] {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9]
    }

    /// Run the syscall again when the program resumes (rax still holds its
    /// number).
    pub fn restart_syscall(&mut self) {
        self.rip -= 2; // the syscall instruction
    }
    pub fn finish_syscall(&mut self, ret: u64) {
        self.rip += 2;
        self.rax = ret;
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
/// xsave saves them; see `init`), and the TLS pointers (fs's and gs's
/// bases, which `arch_prctl` keeps). Kernel code uses neither.
#[derive(Clone)]
#[repr(C, align(64))]
pub struct FpuState {
    xsave: [u8; XSAVE_SIZE],
    pub fs_base: u64,
    gs_base: u64,
}

/// Enough for x87, SSE, AVX, and AVX-512 (2.7 KiB).
pub const XSAVE_SIZE: usize = 4096;

/// Linux's FIX_EFLAGS, the rflags a program may change: AC, OF, DF, TF, SF,
/// ZF, AF, PF, CF, RF.
const FIX_EFLAGS: u64 = 0x50dd5;

/// MXCSR's offset in the xsave area, and its value at reset.
const MXCSR: usize = 24;
const MXCSR_DEFAULT: u32 = 0x1f80;

impl Default for FpuState {
    /// As after exec: every component in its initial state (the header's
    /// bitmap is zero), and SSE's reset control word.
    fn default() -> Self {
        let mut xsave = [0; XSAVE_SIZE];
        xsave[MXCSR..][..4].copy_from_slice(&MXCSR_DEFAULT.to_le_bytes());
        FpuState { xsave, fs_base: 0, gs_base: 0 }
    }
}

impl FpuState {
    pub fn save(&mut self) {
        let p = self.xsave.as_mut_ptr();
        unsafe { asm!("xsave64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
    }

    pub fn restore(&self) {
        let p = self.xsave.as_ptr();
        unsafe { asm!("xrstor64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
        unsafe { wrmsr(MSR_FS_BASE, self.fs_base) };
        unsafe { wrmsr(MSR_GS_BASE, self.gs_base) };
    }
}

/// A rip the program set: if not canonical, 0, where the program faults
/// (sysret and iret would fault in the kernel, sysret on the user's stack).
fn canonical(rip: u64) -> u64 {
    if (rip as i64) << 16 >> 16 == rip as i64 { rip } else { 0 }
}

/// The registers as a TrapFrame's first 15, then the CPU's frame.
#[repr(C)]
struct ExceptionFrame {
    rax: u64,
    _rbx: u64,
    rcx: u64,
    rdx: u64,
    _regs: [u64; 11],
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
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

impl ExceptionFrame {
    fn in_user_mode(&self) -> bool {
        self.cs & RPL == USER_RPL
    }

    /// As a TrapFrame, changed by `f`, and back.
    fn as_trap(&mut self, f: impl FnOnce(&mut TrapFrame)) {
        let mut t = TrapFrame::default();
        let (mine, theirs) =
            ((&raw mut *self).cast::<[u64; 15]>(), (&raw mut t).cast::<[u64; 15]>());
        unsafe { *theirs = *mine };
        (t.rip, t.rflags, t.rsp) = (self.rip, self.rflags, self.rsp);
        f(&mut t);
        unsafe { *mine = *theirs };
        (self.rip, self.rflags, self.rsp) = (t.rip, t.rflags, t.rsp);
    }
}

#[unsafe(no_mangle)]
extern "C" fn handle_exception(frame: &mut ExceptionFrame) {
    let cr2: u64;
    unsafe { asm!("mov {}, cr2", out(reg) cr2) };
    if frame.vector == PAGE_FAULT && crate::mm::page_fault(cr2, frame.error & PF_WRITE != 0) {
        // Out of memory (see frame::alloc_user): a program ends now; the
        // kernel's copy into its memory goes on, and it ends after.
        if crate::frame::out_of_memory() && frame.in_user_mode() {
            crate::log!("out of memory: a process killed");
            let fault =
                Fault { code: SI_KERNEL, addr: cr2, trapno: frame.vector, err: frame.error };
            return frame.as_trap(|t| crate::signal::fault(SIGKILL, fault, t));
        }
        return;
    }
    // rdtsc and rdtscp in user mode fault (CR4.TSD); they read virtual
    // time instead. glibc's ld.so uses rdtsc at startup.
    if frame.vector == GENERAL_PROTECTION && frame.in_user_mode() {
        let code = unsafe { core::slice::from_raw_parts(frame.rip as *const u8, 3) };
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
            let fault = Fault { code, addr, trapno: frame.vector, err: frame.error };
            return frame.as_trap(|t| crate::signal::fault(sig, fault, t));
        }
    }
    let mode = if frame.in_user_mode() { "user" } else { "kernel" };
    panic!(
        "exception {} in {mode} mode at rip={:#x}, error code {:#x}, cr2={cr2:#x}",
        frame.vector, frame.rip, frame.error
    );
}
