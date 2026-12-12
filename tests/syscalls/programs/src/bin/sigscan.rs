//! An ignored signal pending beside one with a handler: both sent while
//! blocked (an ignored one blocked is kept, its handler may change), then
//! unblocked, the handler runs before the unblocking call returns, as
//! Linux's, which drops the ignored one and goes on to the next; and so in
//! an rt_sigsuspend, its handler running in the wait's mask.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering};
use guest::linux::*;
use guest::{println, sigaction, syscall3, syscall4};

guest::entry!(main);

static CAUGHT: AtomicU32 = AtomicU32::new(0);

extern "C" fn caught(_sig: i32) {
    CAUGHT.fetch_add(1, Ordering::Relaxed);
}

const SIG_IGN: u64 = 1;

fn mask(how: u32, set: u64) {
    syscall4(__NR_rt_sigprocmask, how as u64, (&raw const set) as u64, 0, 8);
}

/// SIGUSR1, ignored, and SIGUSR2, handled, sent to itself while blocked.
fn both_pending() -> u64 {
    let both = (1u64 << (SIGUSR1 - 1)) | (1 << (SIGUSR2 - 1));
    mask(SIG_BLOCK, both);
    let pid = syscall3(__NR_getpid, 0, 0, 0) as u64;
    syscall3(__NR_kill, pid, SIGUSR1 as u64, 0);
    syscall3(__NR_kill, pid, SIGUSR2 as u64, 0);
    both
}

fn main() -> u64 {
    sigaction(SIGUSR1, SIG_IGN, 0);
    sigaction(SIGUSR2, caught as *const () as u64, 0);
    let both = both_pending();
    mask(SIG_UNBLOCK, both);
    // No syscall between: a handler run at a later return isn't counted.
    let unblocked = CAUGHT.load(Ordering::Relaxed);
    println!("handled as the mask let it in: {unblocked}");
    both_pending();
    let before = CAUGHT.load(Ordering::Relaxed);
    let none = 0u64;
    let got = syscall4(__NR_rt_sigsuspend, (&raw const none) as u64, 8, 0, 0);
    let suspended = CAUGHT.load(Ordering::Relaxed) - before;
    println!("rt_sigsuspend: {got}, handled in it: {suspended}");
    0
}
