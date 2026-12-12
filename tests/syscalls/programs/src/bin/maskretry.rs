//! A wait with a mask (epoll_pwait, blocking SIGUSR1) woken by another
//! thread's epoll_ctl, which then closes the epoll: however the wait ends
//! (Linux's: the file added, ready; ours: its retry finds the fd closed,
//! EBADF), the thread's own mask is back after it, not the wait's.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut EPOLL: u64 = 0;
static mut READY: u64 = 0;

/// After 1 ms (the main thread has blocked), add a readable pipe to the
/// epoll, then close it.
extern "C" fn other() {
    let one_ms = [0u64, 1_000_000];
    syscall3(__NR_nanosleep, one_ms.as_ptr() as u64, 0, 0);
    let mut event = [0u8; 12];
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    let (ep, fd) = unsafe { (EPOLL, READY) };
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, fd, event.as_ptr() as u64);
    guest::close(ep);
}

fn main() -> u64 {
    let (r, w) = guest::pipe(0);
    guest::write(w, b"x");
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    unsafe { (EPOLL, READY) = (ep, r) };
    guest::thread(&raw mut STACK, other);
    let usr1 = 1u64 << (SIGUSR1 - 1);
    let mut event = [0u8; 12];
    let events = event.as_mut_ptr() as u64;
    syscall6(__NR_epoll_pwait, ep, events, 1, u64::MAX, &raw const usr1 as u64, 8);
    let mut mask = u64::MAX;
    syscall4(__NR_rt_sigprocmask, SIG_BLOCK as u64, 0, &raw mut mask as u64, 8);
    println!("the mask after the wait: {mask:#x}");
    0
}
