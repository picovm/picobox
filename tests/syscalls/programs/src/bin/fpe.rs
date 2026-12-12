//! Floating-point exceptions unmasked (feenableexcept's way) are SIGFPE:
//! SSE's (#XM) at the faulting instruction, x87's (#MF) at the next one
//! after it. The handler starts with a fresh FPU, every exception masked,
//! as Linux's (the program's state is in the frame), so its own float
//! code can't trap again; it masks the exception in the state sigreturn
//! restores, so the program goes on. Linux's si_code names the flag (3,
//! 7, 4, 3 here); ours is FPE_FLTUNK (14), "unknown": only that it is a
//! float exception's code is compared.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicI64, Ordering::SeqCst};
use guest::linux::*;

guest::entry!(main);

/// The handler's si_code, whether si_addr was the faulting rip, and
/// whether its FPU was fresh.
static CODE: AtomicI64 = AtomicI64::new(0);
static AT_RIP: AtomicI64 = AtomicI64::new(0);
static FRESH: AtomicI64 = AtomicI64::new(0);

/// The ucontext's index of mcontext's rip and fpregs pointer, in u64s.
const RIP: usize = 5 + 16;
const FPREGS: usize = 5 + 23;

extern "C" fn sse(_: i32, info: *const u32, uc: *mut u64) {
    caught(info, uc);
    // MXCSR, at byte 24 of the FXSAVE area: every exception masked again.
    unsafe { *((*uc.add(FPREGS) + 24) as *mut u32) |= 0x3f << 7 };
}

extern "C" fn x87(_: i32, info: *const u32, uc: *mut u64) {
    caught(info, uc);
    // The control word masks every exception; the status word's flags,
    // its summary, and busy bit clear: nothing pending.
    let fpregs = unsafe { *uc.add(FPREGS) } as *mut u16;
    unsafe {
        *fpregs |= 0x3f;
        *fpregs.add(1) &= !0x80ff;
    }
}

fn caught(info: *const u32, uc: *mut u64) {
    let mut mxcsr = 0u32;
    let mut control = 0u16;
    unsafe {
        core::arch::asm!("stmxcsr [{}]", "fnstcw [{}]", in(reg) &mut mxcsr, in(reg) &mut control);
    };
    FRESH.store((mxcsr == 0x1f80 && control == 0x037f) as i64, SeqCst);
    let code = unsafe { info.add(2).read() } as i32;
    let addr = unsafe { (info as *const u64).add(2).read() };
    CODE.store(code as i64, SeqCst);
    AT_RIP.store((addr == unsafe { *uc.add(RIP) }) as i64, SeqCst);
}

fn report(what: &str) {
    let (code, at) = (CODE.swap(0, SeqCst), AT_RIP.swap(0, SeqCst));
    let fresh = FRESH.swap(0, SeqCst) == 1;
    let float = matches!(code as u32, FPE_FLTDIV..=FPE_FLTINV | FPE_FLTUNK);
    guest::println!(
        "{what}: a float code {float}, at the faulting rip {}, fresh FPU {fresh}",
        at == 1
    );
}

fn main() -> u64 {
    guest::sigaction(SIGFPE, sse as *const () as u64, SA_SIGINFO);
    // Unmask one SSE exception, then raise it: 1.0 / 0.0, 0.0 / 0.0, and
    // the largest double squared.
    for (what, bit, a, b) in [
        ("sse divide by zero", 9, 1.0f64, 0.0f64),
        ("sse invalid", 7, 0.0, 0.0),
        ("sse overflow", 10, f64::MAX, 1.0 / f64::MAX),
    ] {
        let mxcsr: u32 = 0x1f80 & !(1 << bit);
        let mut q = a;
        // Built without SSE, as avx.rs: xmm0 is the block's own.
        unsafe {
            core::arch::asm!(
                "ldmxcsr [{m}]",
                "movsd xmm0, [{q}]",
                "divsd xmm0, [{b}]",
                "movsd [{q}], xmm0",
                m = in(reg) &mxcsr,
                q = in(reg) &mut q,
                b = in(reg) &b,
            );
        }
        let reset: u32 = 0x1f80;
        unsafe { core::arch::asm!("ldmxcsr [{}]", in(reg) &reset) };
        report(what);
        guest::println!("  then {}", q.is_finite());
    }
    // x87: the divide's exception is pending until the next x87
    // instruction (fwait), which takes it.
    guest::sigaction(SIGFPE, x87 as *const () as u64, SA_SIGINFO);
    let cw: u16 = 0x037f & !(1 << 2);
    unsafe {
        core::arch::asm!(
            "fninit",
            "fldcw [{cw}]",
            "fld1",
            "fldz",
            "fdivp st(1), st",
            "fwait",
            "fninit",
            cw = in(reg) &cw,
        );
    }
    report("x87 divide by zero");
    0
}
