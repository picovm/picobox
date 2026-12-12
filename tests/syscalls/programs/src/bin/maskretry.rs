//! A wait with a mask (blocking SIGUSR1) that fails when run again: the
//! thread's own mask is back after it, not the wait's. An epoll_pwait
//! woken by another thread's epoll_ctl, which then closes the epoll
//! (Linux's: the file added, ready; ours: its retry finds the fd closed,
//! EBADF); a ppoll and a pselect6 whose timeout another thread unmaps,
//! then makes their pipe ready (Linux's: ready, the timeout read once;
//! ours: the retry's read of it, EFAULT).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

static mut STACKS: [[u64; 2048]; 3] = [[0; 2048]; 3];
static mut EPOLL: u64 = 0;
static mut READY: u64 = 0;
static mut TIMEOUT: u64 = 0;
static mut WRITE: u64 = 0;

fn sleep_1ms() {
    let one_ms = [0u64, 1_000_000];
    syscall3(__NR_nanosleep, one_ms.as_ptr() as u64, 0, 0);
}

/// After 1 ms (the main thread has blocked), add a readable pipe to the
/// epoll, then close it.
extern "C" fn close_epoll() {
    sleep_1ms();
    let mut event = [0u8; 12];
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    let (ep, fd) = unsafe { (EPOLL, READY) };
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, fd, event.as_ptr() as u64);
    guest::close(ep);
}

/// After 1 ms, unmap the page of the main thread's timeout, then write to
/// its pipe.
extern "C" fn unmap_timeout() {
    sleep_1ms();
    let (page, w) = unsafe { (TIMEOUT, WRITE) };
    syscall3(__NR_munmap, page, 4096, 0);
    guest::write(w, b"x");
}

/// The wait `f` makes on a pipe's read end, given it and a page holding a
/// 1 s timeout, which a thread on `stack` unmaps.
fn unmapped(stack: usize, f: impl FnOnce(u64, u64)) {
    let (r, w) = guest::pipe(0);
    let (prot, flags) = ((PROT_READ | PROT_WRITE) as u64, (MAP_PRIVATE | MAP_ANONYMOUS) as u64);
    let page = syscall6(__NR_mmap, 0, 4096, prot, flags, u64::MAX, 0) as u64;
    unsafe { *(page as *mut [u64; 2]) = [1, 0] };
    unsafe { (TIMEOUT, WRITE) = (page, w) };
    guest::thread(unsafe { &raw mut STACKS[stack] }, unmap_timeout);
    f(r, page);
}

fn mask_after(wait: &str) {
    let mut mask = u64::MAX;
    syscall4(__NR_rt_sigprocmask, SIG_BLOCK as u64, 0, &raw mut mask as u64, 8);
    println!("the mask after {wait}: {mask:#x}");
}

fn main() -> u64 {
    let (r, w) = guest::pipe(0);
    guest::write(w, b"x");
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    unsafe { (EPOLL, READY) = (ep, r) };
    guest::thread(unsafe { &raw mut STACKS[0] }, close_epoll);
    let usr1 = 1u64 << (SIGUSR1 - 1);
    let mut event = [0u8; 12];
    let events = event.as_mut_ptr() as u64;
    syscall6(__NR_epoll_pwait, ep, events, 1, u64::MAX, &raw const usr1 as u64, 8);
    mask_after("epoll_pwait");

    let mask = &raw const usr1 as u64;
    unmapped(1, |r, timeout| {
        let pollfd = [r | ((POLLIN as u64) << 32)];
        syscall6(__NR_ppoll, pollfd.as_ptr() as u64, 1, timeout, mask, 8, 0);
    });
    mask_after("ppoll");
    unmapped(2, |r, timeout| {
        let mut read = [0u64; 16];
        read[0] = 1 << r;
        let sigset = [mask, 8];
        let (rp, sp) = (read.as_mut_ptr() as u64, sigset.as_ptr() as u64);
        syscall6(__NR_pselect6, r + 1, rp, 0, 0, timeout, sp);
    });
    mask_after("pselect6");
    0
}
