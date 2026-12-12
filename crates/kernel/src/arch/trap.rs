//! Entering and leaving the kernel: the entry points, the program's saved
//! state, syscall numbers, and exceptions.

use super::{rdmsr, wrmsr};
use core::arch::{asm, global_asm};
use linux_raw_sys::general::*;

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
    // Return to the program the TrapFrame at rsp describes.
    .global syscall_return
syscall_return:
    .irp    r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    pop     \r
    .endr
    pop     rcx                 // rip
    pop     r11                 // rflags
    pop     rsp
    sysretq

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
"#
);

unsafe extern "C" {
    pub fn _start();
    pub fn syscall_entry();
    pub fn exception_stubs();
}

/// x86-64's older syscalls, as the calls that replaced them.
pub fn translate(nr: u32, a: [u64; 6]) -> (u32, [u64; 6]) {
    let cwd = AT_FDCWD as u64;
    match nr {
        __NR_open => (__NR_openat, [cwd, a[0], a[1], a[2], 0, 0]),
        __NR_stat => (__NR_newfstatat, [cwd, a[0], a[1], 0, 0, 0]),
        __NR_lstat => (
            __NR_newfstatat,
            [cwd, a[0], a[1], AT_SYMLINK_NOFOLLOW as u64, 0, 0],
        ),
        __NR_readlink => (__NR_readlinkat, [cwd, a[0], a[1], a[2], 0, 0]),
        __NR_access => (__NR_faccessat, [cwd, a[0], a[1], 0, 0, 0]),
        __NR_mkdir => (__NR_mkdirat, [cwd, a[0], a[1], 0, 0, 0]),
        __NR_symlink => (__NR_symlinkat, [a[0], cwd, a[1], 0, 0, 0]),
        __NR_unlink => (__NR_unlinkat, [cwd, a[0], 0, 0, 0, 0]),
        __NR_rmdir => (__NR_unlinkat, [cwd, a[0], AT_REMOVEDIR as u64, 0, 0, 0]),
        __NR_rename => (__NR_renameat, [cwd, a[0], cwd, a[1], 0, 0]),
        __NR_chmod => (__NR_fchmodat, [cwd, a[0], a[1], 0, 0, 0]),
        __NR_dup2 => (__NR_dup3, [a[0], a[1], 0, 0, 0, 0]),
        __NR_getrlimit => (__NR_prlimit64, [0, a[0], 0, a[1], 0, 0]),
        __NR_faccessat2 => (__NR_faccessat, [a[0], a[1], a[2], 0, 0, 0]),
        __NR_epoll_create => (__NR_epoll_create1, [0; 6]),
        __NR_epoll_wait => (__NR_epoll_pwait, [a[0], a[1], a[2], a[3], 0, 0]),
        __NR_eventfd => (__NR_eventfd2, [a[0], 0, 0, 0, 0, 0]),
        __NR_pipe => (__NR_pipe2, [a[0], 0, 0, 0, 0, 0]),
        __NR_link => (__NR_linkat, [cwd, a[0], cwd, a[1], 0, 0]),
        __NR_fork => (__NR_clone, [SIGCHLD as u64, 0, 0, 0, 0, 0]),
        __NR_vfork => (
            __NR_clone,
            [(CLONE_VM | CLONE_VFORK | SIGCHLD) as u64, 0, 0, 0, 0, 0],
        ),
        _ => (nr, a),
    }
}

/// Syscalls only x86-64 has.
pub fn syscall(nr: u32, a: [u64; 6]) -> Option<crate::Result<u64>> {
    match nr {
        __NR_arch_prctl => Some(arch_prctl(a[0], a[1])),
        __NR_time => Some(crate::time::time(a[0])),
        __NR_poll => Some(crate::poll::poll(a[0], a[1], a[2])),
        __NR_select => Some(select(a)),
        _ => None,
    }
}

/// x86-64's select: pselect6 with a timeval (seconds, microseconds).
fn select(a: [u64; 6]) -> crate::Result<u64> {
    let timeout = (a[4] != 0).then(|| {
        let tv = crate::user_bytes(a[4], 16);
        let [secs, us] = [&tv[..8], &tv[8..]].map(|b| u64::from_le_bytes(b.try_into().unwrap()));
        secs * 1_000_000_000 + us * 1000
    });
    crate::poll::select(a[0], [a[1], a[2], a[3]], timeout)
}

/// Only setting the TLS pointer (fs base).
fn arch_prctl(code: u64, addr: u64) -> crate::Result<u64> {
    match code {
        0x1002 => unsafe { wrmsr(FS_BASE, addr) }, // ARCH_SET_FS
        _ => return Err(linux_raw_sys::errno::EINVAL),
    }
    Ok(0)
}

/// Start running the program `frame` describes, in user mode.
pub fn enter_user(frame: &TrapFrame) -> ! {
    unsafe { asm!("mov rsp, {}", "jmp syscall_return", in(reg) frame, options(noreturn)) }
}

/// The program's registers, saved by `syscall_entry`: with the Cpu state,
/// all of a process's state.
#[derive(Clone, Default)]
#[repr(C)]
pub struct TrapFrame {
    rax: u64,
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
    rsp: u64,
}

impl TrapFrame {
    /// A new program: zeroed registers, as Linux does, and IF.
    pub fn new(entry: u64, sp: u64) -> Self {
        TrapFrame {
            rip: entry,
            rsp: sp,
            rflags: 0x202,
            ..Default::default()
        }
    }

    /// Linux syscall ABI: number in rax, arguments in rdi, rsi, rdx, r10,
    /// r8, r9, result in rax.
    pub fn syscall_nr(&self) -> u64 {
        self.rax
    }

    pub fn args(&self) -> [u64; 6] {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9]
    }

    pub fn set_ret(&mut self, ret: u64) {
        self.rax = ret;
    }

    pub fn set_stack(&mut self, sp: u64) {
        self.rsp = sp;
    }

    /// Run the syscall again when the program resumes (rax still holds its
    /// number).
    pub fn restart_syscall(&mut self) {
        self.rip -= 2; // the syscall instruction
    }
}

/// The rest of a process's CPU state: the FPU, SSE, and AVX registers (as
/// xsave saves them; see `init`), and the TLS pointer. Kernel code uses
/// neither.
#[derive(Clone)]
#[repr(C, align(64))]
pub struct Cpu {
    xsave: [u8; XSAVE_SIZE],
    fs_base: u64,
}

/// Enough for x87, SSE, AVX, and AVX-512 (2.7 KiB).
pub const XSAVE_SIZE: usize = 4096;

const FS_BASE: u32 = 0xc000_0100;

impl Default for Cpu {
    /// As after exec: every component in its initial state (the header's
    /// bitmap is zero), and SSE's reset control word.
    fn default() -> Self {
        let mut xsave = [0; XSAVE_SIZE];
        xsave[24..28].copy_from_slice(&0x1f80u32.to_le_bytes()); // MXCSR
        Cpu { xsave, fs_base: 0 }
    }
}

impl Cpu {
    pub fn save(&mut self) {
        let p = self.xsave.as_mut_ptr();
        unsafe { asm!("xsave64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
        self.fs_base = unsafe { rdmsr(FS_BASE) };
    }

    pub fn restore(&self) {
        let p = self.xsave.as_ptr();
        unsafe { asm!("xrstor64 [{}]", in(reg) p, in("eax") -1, in("edx") -1) };
        unsafe { wrmsr(FS_BASE, self.fs_base) };
    }

    pub fn set_tls(&mut self, tls: u64) {
        self.fs_base = tls;
    }
}

#[unsafe(no_mangle)]
extern "C" fn handle_syscall(frame: &mut TrapFrame) {
    crate::syscall(frame);
}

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
}

#[unsafe(no_mangle)]
extern "C" fn handle_exception(frame: &mut ExceptionFrame) {
    let cr2: u64;
    unsafe { asm!("mov {}, cr2", out(reg) cr2) };
    // Bit 1 of a page fault's error code: a write.
    if frame.vector == 14 && crate::mm::page_fault(cr2, frame.error & 2 != 0) {
        return;
    }
    // rdtsc and rdtscp in user mode fault (CR4.TSD); they read virtual
    // time instead. glibc's ld.so uses rdtsc at startup.
    if frame.vector == 13 && frame.cs & 3 == 3 {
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
            let ns = crate::time::uptime_ns();
            (frame.rax, frame.rdx) = (ns & 0xffff_ffff, ns >> 32);
            frame.rip += len;
            return;
        }
    }
    let mode = if frame.cs & 3 == 3 { "user" } else { "kernel" };
    panic!(
        "exception {} in {mode} mode at rip={:#x}, error code {:#x}, cr2={cr2:#x}",
        frame.vector, frame.rip, frame.error
    );
}
