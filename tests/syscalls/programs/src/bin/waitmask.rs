//! A wait with a mask (ppoll, pselect6, epoll_pwait) that blocks SIGALRM,
//! the thread's own mask not blocking it: an alarm during the wait doesn't
//! end it, the wait times out, and the handler runs once the wait is over
//! and the thread's mask is back.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall4, syscall6};

guest::entry!(main);

static mut ALARMS: u32 = 0;

extern "C" fn alarm(_: i32) {
    unsafe { ALARMS += 1 };
}

/// An alarm in 10 ms; the wait `f` makes, with SIGALRM in its mask, then
/// (the wait's result, alarms handled since it began).
fn during(f: impl FnOnce(u64) -> i64) -> (i64, u32) {
    let before = unsafe { ALARMS };
    let in_10ms = [0u64, 0, 0, 10_000];
    syscall6(__NR_setitimer, ITIMER_REAL as u64, in_10ms.as_ptr() as u64, 0, 0, 0, 0);
    let mask = 1u64 << (SIGALRM - 1);
    let r = f(&raw const mask as u64);
    (r, unsafe { ALARMS } - before)
}

fn main() -> u64 {
    guest::sigaction(SIGALRM, alarm as *const () as u64, 0);
    let (r, _w) = guest::pipe(0);
    // 50 ms, one each: Linux writes what is left back.
    let mut ms50 = [[0u64, 50_000_000]; 2];
    let [t0, t1] = ms50.each_mut().map(|t| t.as_mut_ptr() as u64);

    let pollfd = [r | (POLLIN as u64) << 32];
    let ppoll = during(|mask| syscall6(__NR_ppoll, pollfd.as_ptr() as u64, 1, t0, mask, 8, 0));
    let mut read = [1u64 << r; 16];
    let pselect6 = during(|mask| {
        let sigset = [mask, 8];
        let (rp, sp) = (read.as_mut_ptr() as u64, sigset.as_ptr() as u64);
        syscall6(__NR_pselect6, r + 1, rp, 0, 0, t1, sp)
    });
    let ep = syscall4(__NR_epoll_create1, 0, 0, 0, 0) as u64;
    let mut event = [0u8; 12]; // a packed struct epoll_event
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, r, event.as_ptr() as u64);
    let epoll_pwait =
        during(|mask| syscall6(__NR_epoll_pwait, ep, event.as_mut_ptr() as u64, 1, 50, mask, 8));
    println!("(result, alarms after): ppoll {ppoll:?}, pselect6 {pselect6:?}");
    println!("epoll_pwait {epoll_pwait:?}");
    0
}
