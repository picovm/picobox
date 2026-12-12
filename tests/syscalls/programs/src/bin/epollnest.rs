//! An epoll in an epoll, as Electron watches libuv's (its embed thread's
//! epoll_wait on the loop's backend fd): the inner one is readable while
//! a wait on it would report something, so an idle outer wait stays
//! idle, and a write to a file the inner one watches wakes it. poll sees
//! the same. An epoll can't watch itself (EINVAL). Given an argument,
//! what Linux refuses (ELOOP) and an EPOLLET entry inside: `past`.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

fn epoll() -> u64 {
    syscall3(__NR_epoll_create1, 0, 0, 0) as u64
}

fn ctl(ep: u64, op: u32, fd: u64, events: u32) -> i64 {
    let mut event = [0u8; 12];
    event[..4].copy_from_slice(&events.to_le_bytes());
    event[4..].copy_from_slice(&fd.to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, op as u64, fd, event.as_ptr() as u64)
}

/// A wait of `ms` on `ep`: how many were ready, and the first one's
/// events and data.
fn wait(ep: u64, ms: i64) -> (i64, u32, u64) {
    let mut event = [0u8; 12];
    let n = syscall4(__NR_epoll_wait, ep, event.as_mut_ptr() as u64, 1, ms as u64);
    let events = u32::from_le_bytes(event[..4].try_into().unwrap());
    (n, events, u64::from_le_bytes(event[4..].try_into().unwrap()))
}

/// poll's revents of `fd` for POLLIN | POLLOUT, not waiting.
fn polled(fd: u64) -> i16 {
    let mut pollfd = [0u8; 8];
    pollfd[..4].copy_from_slice(&(fd as i32).to_le_bytes());
    pollfd[4..6].copy_from_slice(&((POLLIN | POLLOUT) as i16).to_le_bytes());
    syscall3(__NR_poll, pollfd.as_mut_ptr() as u64, 1, 0);
    i16::from_le_bytes([pollfd[6], pollfd[7]])
}

fn sleep_ms(ms: u64) {
    let time = [0u64, ms * 1_000_000];
    syscall3(__NR_nanosleep, time.as_ptr() as u64, 0, 0);
}

fn main() -> u64 {
    let (inner, outer) = (epoll(), epoll());
    let (r, w) = guest::pipe(0);
    ctl(inner, EPOLL_CTL_ADD, r, EPOLLIN);
    println!("outer watches inner: {}", ctl(outer, EPOLL_CTL_ADD, inner, EPOLLIN | EPOLLOUT));
    // Nothing to read: the outer wait times out, and poll sees nothing.
    println!("idle: {:?}, poll {}", wait(outer, 20), polled(inner));
    guest::write(w, b"x");
    let (n, events, data) = wait(outer, 0);
    let named = data == inner;
    println!("written: {n}, events {events:#x}, the inner one's {named}, poll {}", polled(inner));
    println!("the inner wait: {:?}", wait(inner, 0).0);
    guest::read(r, &mut [0u8; 1]);
    println!("read: {:?}", wait(outer, 0).0);
    // An outer wait blocked with no timeout, woken by a child's write.
    if guest::fork() == 0 {
        sleep_ms(10);
        guest::write(w, b"y");
        guest::exit(0);
    }
    let (n, _, data) = wait(outer, -1);
    println!("blocked, woken by a write: {n}, the inner one's {}", data == inner);
    guest::wait(-1);
    guest::read(r, &mut [0u8; 1]);
    let itself = ctl(inner, EPOLL_CTL_ADD, inner, EPOLLIN);
    println!("itself EINVAL {}", -itself == EINVAL as i64);
    if guest::args().nth(1).is_some() {
        past(inner, outer);
    }
    0
}

/// Where Linux's epoll_ctl is ELOOP and ours accepts (a known difference from Linux), and an
/// EPOLLET entry inside, against fixed text: a loop polled and waited on
/// is never ready and returns, and a chain from the bottom up is ready
/// through 5 levels, not past.
fn past(inner: u64, outer: u64) {
    let (er, ew) = guest::pipe(0);
    ctl(inner, EPOLL_CTL_ADD, er, EPOLLIN | EPOLLET);
    guest::write(ew, b"z");
    let (in_outer, in_inner) = (wait(outer, 0).0, wait(inner, 0).0);
    println!("edge: outer {in_outer}, inner {in_inner}, then outer {}", wait(outer, 0).0);
    let (a, b) = (epoll(), epoll());
    let loops = [ctl(a, EPOLL_CTL_ADD, b, EPOLLIN), ctl(b, EPOLL_CTL_ADD, a, EPOLLIN)];
    println!("a loop: {loops:?}, poll {}, waits {:?} {:?}", polled(a), wait(a, 0), wait(b, 10));
    let (r, w) = guest::pipe(0);
    guest::write(w, b"x");
    ctl(b, EPOLL_CTL_ADD, r, EPOLLIN);
    println!(
        "a loop, b's pipe written: poll {}, waits {} {}",
        polled(a),
        wait(a, 0).0,
        wait(b, 0).0
    );
    let mut last = epoll();
    ctl(last, EPOLL_CTL_ADD, r, EPOLLIN);
    for level in 1..8 {
        let next = epoll();
        let added = ctl(next, EPOLL_CTL_ADD, last, EPOLLIN);
        println!("{level} above the pipe's: added {added}, ready {}", wait(next, 0).0);
        last = next;
    }
}
