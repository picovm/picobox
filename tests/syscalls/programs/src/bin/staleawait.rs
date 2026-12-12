//! What a try of a syscall found not ready is forgotten once it is over,
//! whether the syscall runs again or ends. Between two markers
//! (getppid), a thread's three waits:
//! - an epoll_wait on pipes A and C, blocked on before the first marker;
//!   A is taken out of the set (EPOLL_CTL_DEL) and written, which in the
//!   VM wakes the wait (its try found A not ready), so it runs again and
//!   blocks on C; A written again must not wake it; C's write ends it;
//! - a poll of E (empty) and C (which has a byte): it returns at once;
//! - a poll of F: it blocks; E's write must not wake it; F's ends it.
//!
//! The test counts the waits in the trace: a wait on A or E still
//! counted would add one.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut FDS: [u64; 4] = [0; 4]; // the epoll, C, E, F
static mut READY: [bool; 3] = [false; 3];
static mut DONE: bool = false;

/// poll(2) of `fds` for reading, no timeout: whether any was ready.
fn poll(fds: &[u64]) -> bool {
    // struct pollfd: fd, events, revents (32, 16, 16 bits)
    let mut pollfds = [0u64; 2];
    for (p, fd) in pollfds.iter_mut().zip(fds) {
        *p = fd | (POLLIN as u64) << 32;
    }
    syscall3(__NR_poll, pollfds.as_mut_ptr() as u64, fds.len() as u64, u64::MAX) > 0
}

/// epoll_ctl(2) `op` of `fd`, for reading.
fn ctl(ep: u64, op: u32, fd: u64) {
    let mut event = [0u8; 12]; // a packed struct epoll_event
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, op as u64, fd, event.as_ptr() as u64);
}

extern "C" fn waiter() {
    let [ep, c, e, f] = unsafe { FDS };
    let mut events = [0u8; 12];
    let waited = syscall4(__NR_epoll_wait, ep, events.as_mut_ptr() as u64, 1, u64::MAX);
    let ready = [waited > 0, poll(&[e, c]), poll(&[f])];
    unsafe { READY = ready };
    unsafe { (&raw mut DONE).write_volatile(true) };
    let never = 0u32;
    guest::futex(&never, FUTEX_WAIT, 0, 0); // an exit would wake it
}

fn main() -> u64 {
    let yield_ = || syscall3(__NR_sched_yield, 0, 0, 0);
    let [(a, a_tx), (c, c_tx), (e, e_tx), (f, f_tx)] = [(); 4].map(|_| guest::pipe(0));
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    ctl(ep, EPOLL_CTL_ADD, a);
    ctl(ep, EPOLL_CTL_ADD, c);
    unsafe { FDS = [ep, c, e, f] };
    guest::thread(&raw mut STACK, waiter);
    yield_(); // it blocks on A and C
    syscall3(__NR_getppid, 0, 0, 0);
    ctl(ep, EPOLL_CTL_DEL, a);
    guest::write(a_tx, b"x");
    yield_(); // it waits again, on C
    guest::write(a_tx, b"x");
    yield_();
    guest::write(c_tx, b"x");
    yield_(); // the wait returns, the first poll too; the second blocks
    guest::write(e_tx, b"x");
    yield_();
    guest::write(f_tx, b"x");
    while !unsafe { (&raw const DONE).read_volatile() } {
        yield_();
    }
    syscall3(__NR_getppid, 0, 0, 0);
    println!("each wait found one ready: {:?}", unsafe { READY });
    guest::syscall3(__NR_exit_group, 0, 0, 0); // the thread still waits
    0
}
