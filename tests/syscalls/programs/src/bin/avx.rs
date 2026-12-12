//! AVX, as on Linux: xgetbv reads which register sets the kernel enabled
//! (numpy's start-up does), and the upper halves of ymm registers survive a
//! syscall and another process using them (fork; the child overwrites ymm0
//! and exits, while the parent waits). A signal handler finds them in its
//! frame (uc_mcontext.fpregs, in xsave's layout with Linux's magic
//! numbers), and what it writes there is in them after it returns; with
//! none (fpregs null) they are in their initial state; one xrstor would
//! fault on (a reserved bit of MXCSR or of XSTATE_BV, a compacted
//! header) ends the process, SIGSEGV, but a misaligned one is taken.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::syscall6;

guest::entry!(main);

/// What `changer` saw: xmm0 and ymm0's upper half, as words; and whether
/// the area was 64-byte aligned with both magic numbers.
static mut SEEN: [u64; 4] = [0; 4];
static mut FORMAT: bool = false;

/// The xsave area's offsets: MXCSR and xmm0 in the legacy area, the software bytes
/// (Linux's _fpx_sw_bytes: magic1, extended_size, xfeatures,
/// xstate_size), the header's xstate_bv, and ymm0's upper half.
/// uc_mcontext.fpregs, in the ucontext's words.
const UC_FPREGS: usize = 5 + 23;
const MXCSR: usize = 24;
const XMM0: usize = 160;
const SW_BYTES: usize = 464;
const XSTATE_BV: usize = 512;
const XCOMP_BV: usize = 520;
const YMM0_HI: usize = 576;
const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;

extern "C" fn changer(_: i32, _: *const u64, uc: *mut u64) {
    unsafe {
        let fp = *uc.add(UC_FPREGS) as *mut u8;
        let word = |at: usize| (fp.add(at) as *const u64).read_unaligned();
        let half = |at: usize| (fp.add(at) as *const u32).read_unaligned();
        let size = half(SW_BYTES + 16) as usize;
        FORMAT = (fp as usize).is_multiple_of(64)
            && half(SW_BYTES) == FP_XSTATE_MAGIC1
            && half(size) == FP_XSTATE_MAGIC2;
        SEEN = [word(XMM0), word(XMM0 + 8), word(YMM0_HI), word(YMM0_HI + 8)];
        let put = |at: usize, v: u64| (fp.add(at) as *mut u64).write_unaligned(v);
        put(XMM0, 5);
        put(XMM0 + 8, 6);
        put(YMM0_HI, 7);
        put(YMM0_HI + 8, 8);
        put(XSTATE_BV, word(XSTATE_BV) | 1 << 2); // AVX's state is in the area
    }
}

/// Which of the frame's FPU state `spoiler` spoils (`SPOILS`' index).
static mut SPOIL: usize = 0;
const SPOILS: [&str; 4] =
    ["MXCSR's bit 31", "XSTATE_BV's bit 63", "XCOMP_BV", "fpregs's alignment"];

extern "C" fn spoiler(_: i32, _: *const u64, uc: *mut u64) {
    unsafe {
        let fp = *uc.add(UC_FPREGS) as *mut u8;
        match SPOIL {
            0 => *fp.add(MXCSR + 3) |= 0x80,
            1 => *fp.add(XSTATE_BV + 7) |= 0x80,
            2 => *fp.add(XCOMP_BV) = 1,
            _ => *uc.add(UC_FPREGS) += 16,
        }
    }
}

/// Drops the frame's FPU state: fpregs null.
extern "C" fn dropper(_: i32, _: *const u64, uc: *mut u64) {
    unsafe { *uc.add(UC_FPREGS) = 0 };
}

// Where the handler returns: rt_sigreturn.
core::arch::global_asm!(".global restorer", "restorer:", "mov eax, 15", "syscall");
unsafe extern "C" {
    fn restorer();
}

fn main() -> u64 {
    let xcr0: u64;
    unsafe {
        core::arch::asm!("xgetbv", in("ecx") 0, out("eax") xcr0, out("edx") _);
    }
    guest::println!("xcr0 has SSE and AVX: {}", xcr0 & 0b110 == 0b110);

    let ours = [0x1111_1111_1111_1111u64, 2, 3, 0x4444_4444_4444_4444];
    let theirs = [9u64; 4];
    let mut after = [0u64; 4];
    unsafe {
        core::arch::asm!(
            "vmovdqu ymm0, [{ours}]",
            "mov eax, 39", // getpid
            "syscall",
            "mov eax, 57", // fork
            "syscall",
            "test eax, eax",
            "jnz 2f",
            "vmovdqu ymm0, [{theirs}]", // the child
            "mov eax, 60", // exit
            "xor edi, edi",
            "syscall",
            "2:",
            "mov edi, eax", // wait4(child, 0, 0, 0)
            "xor esi, esi",
            "xor edx, edx",
            "xor r10d, r10d",
            "mov eax, 61",
            "syscall",
            "vmovdqu [{after}], ymm0",
            "vzeroupper",
            ours = in(reg) ours.as_ptr(),
            theirs = in(reg) theirs.as_ptr(),
            after = in(reg) after.as_mut_ptr(),
            out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("rdi") _,
            out("r10") _, out("r11") _, out("xmm0") _,
        );
    }
    guest::println!("ymm0 survives a syscall and a fork: {}", after == ours);
    let act = [
        changer as *const () as u64,
        (SA_SIGINFO | SA_RESTORER) as u64,
        restorer as *const () as u64,
        0,
    ];
    syscall6(__NR_rt_sigaction, SIGUSR1 as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    unsafe {
        core::arch::asm!(
            "vmovdqu ymm0, [{ours}]",
            "mov eax, 39", // getpid
            "syscall",
            "mov edi, eax", // kill(getpid(), SIGUSR1)
            "mov esi, 10",
            "mov eax, 62",
            "syscall",
            "vmovdqu [{after}], ymm0",
            "vzeroupper",
            ours = in(reg) ours.as_ptr(),
            after = in(reg) after.as_mut_ptr(),
            out("rax") _, out("rcx") _, out("rsi") _, out("rdi") _, out("r11") _, out("xmm0") _,
        );
    }
    guest::println!("the frame's FPU state is xsave's, as Linux's: {}", unsafe { FORMAT });
    guest::println!("the handler saw ymm0: {}", unsafe { SEEN } == ours);
    guest::println!("its change is in ymm0 after: {}", after == [5u64, 6, 7, 8]);

    // fpregs null: the registers' initial state (ymm0 zero, MXCSR's reset
    // value).
    let act = [
        dropper as *const () as u64,
        (SA_SIGINFO | SA_RESTORER) as u64,
        restorer as *const () as u64,
        0,
    ];
    syscall6(__NR_rt_sigaction, SIGUSR1 as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    let mut mxcsr = 0u32;
    let daz = 0x1fc0u32; // MXCSR's reset value and denormals-are-zero
    unsafe {
        core::arch::asm!(
            "vmovdqu ymm0, [{ours}]",
            "ldmxcsr [{daz}]",
            "mov eax, 39", // getpid
            "syscall",
            "mov edi, eax", // kill(getpid(), SIGUSR1)
            "mov esi, 10",
            "mov eax, 62",
            "syscall",
            "vmovdqu [{after}], ymm0",
            "stmxcsr [{mxcsr}]",
            "vzeroupper",
            ours = in(reg) ours.as_ptr(),
            daz = in(reg) &raw const daz,
            after = in(reg) after.as_mut_ptr(),
            mxcsr = in(reg) &raw mut mxcsr,
            out("rax") _, out("rcx") _, out("rsi") _, out("rdi") _, out("r11") _, out("xmm0") _,
        );
    }
    guest::println!("no fpregs: ymm0 {after:?}, MXCSR {mxcsr:#x}");

    for (i, spoil) in SPOILS.iter().enumerate() {
        unsafe { SPOIL = i };
        let pid = guest::fork();
        if pid == 0 {
            let act = [
                spoiler as *const () as u64,
                (SA_SIGINFO | SA_RESTORER) as u64,
                restorer as *const () as u64,
                0,
            ];
            syscall6(__NR_rt_sigaction, SIGUSR2 as u64, act.as_ptr() as u64, 0, 8, 0, 0);
            let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64;
            syscall6(__NR_kill, me, SIGUSR2 as u64, 0, 0, 0, 0);
            guest::exit(1);
        }
        // Linux's 0x80 says a core was dumped.
        let status = guest::wait(pid) & !0x80;
        guest::println!("{spoil} spoiled: wait status {status:#x}");
    }
    0
}
