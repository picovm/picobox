//! Signals: a SIGCHLD handler runs when a child exits, with the signal and
//! the child's pid and status in its siginfo; rt_sigsuspend waits for it,
//! and after the handler the program's mask is back. Asked for, the
//! handler runs on the alternate signal stack (Go's do).

#![no_std]
#![no_main]

use guest::errno::EINTR;
use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

static mut GOT: [i64; 4] = [0; 4];
static mut ALT: [u8; 16384] = [0; 16384];

extern "C" fn handler(sig: i32, info: *const i32, _uc: *const u8) {
    let here = &raw const sig as usize;
    let alt = &raw const ALT as usize;
    let on_alt = (alt..alt + 16384).contains(&here) as i64;
    // siginfo: si_signo at 0, si_pid at 16, si_status at 24 (bytes).
    unsafe { GOT = [sig as i64, *info.add(4) as i64, *info.add(6) as i64, on_alt] };
}

// Where the handler returns: rt_sigreturn.
core::arch::global_asm!(".global restorer", "restorer:", "mov eax, 15", "syscall");
unsafe extern "C" {
    fn restorer();
}

fn mask(how: u32, set: u64) -> u64 {
    let mut old = 0u64;
    let set_ptr = if how == u32::MAX {
        0
    } else {
        &raw const set as u64
    };
    let how = if how == u32::MAX { SIG_BLOCK } else { how };
    syscall6(
        __NR_rt_sigprocmask,
        how as u64,
        set_ptr,
        &raw mut old as u64,
        8,
        0,
        0,
    );
    old
}

fn main() -> u64 {
    let (handler, restorer) = (handler as *const () as u64, restorer as *const () as u64);
    let act = [
        handler,
        (SA_SIGINFO | SA_ONSTACK | SA_RESTORER) as u64,
        restorer,
        0,
    ];
    let stack = [&raw const ALT as u64, 0, 16384]; // stack_t: sp, flags, size
    syscall6(__NR_sigaltstack, stack.as_ptr() as u64, 0, 0, 0, 0, 0);
    syscall6(
        __NR_rt_sigaction,
        SIGCHLD as u64,
        act.as_ptr() as u64,
        0,
        8,
        0,
        0,
    );
    // Blocked until we wait for it, so it can't come too early.
    let chld = 1u64 << (SIGCHLD - 1);
    mask(SIG_BLOCK, chld);
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        guest::exit(7);
    }
    let none = 0u64;
    let r = syscall6(__NR_rt_sigsuspend, &raw const none as u64, 8, 0, 0, 0, 0);
    println!("sigsuspend: {}", -r == EINTR as i64);
    let [sig, from, status, on_alt] = unsafe { GOT };
    println!(
        "handler: signal {sig}, from the child: {}, status {status}",
        from == pid
    );
    println!("mask back: {}", mask(u32::MAX, 0) == chld);
    println!("on the alternate stack: {}", on_alt == 1);
    0
}
