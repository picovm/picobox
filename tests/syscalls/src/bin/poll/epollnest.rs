//! An epoll in an epoll, as Electron watches libuv's: the inner one is
//! readable while a wait on it would report something. Given an argument,
//! what Linux refuses (ELOOP): `past`.

use guest::errno::*;
use guest::linux::*;
use guest::{epoll_add, println, syscall3, syscall4, sleep_ms};

fn epoll() -> u64 {
    syscall3(__NR_epoll_create1, 0, 0, 0) as u64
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

pub fn run() -> u64 {
    let (inner, outer) = (epoll(), epoll());
    let (r, w) = guest::pipe(0);
    epoll_add(inner, r, EPOLLIN, r);
    println!("outer watches inner: {}", epoll_add(outer, inner, EPOLLIN | EPOLLOUT, inner));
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
    let itself = epoll_add(inner, inner, EPOLLIN, inner);
    println!("itself EINVAL {}", -itself == EINVAL as i64);
    if guest::args().nth(1).is_some() {
        past(inner, outer);
    }
    0
}

/// Where Linux's epoll_ctl is ELOOP and ours accepts: a loop is never
/// ready, and a chain is ready through 5 levels, not past.
fn past(inner: u64, outer: u64) {
    let (er, ew) = guest::pipe(0);
    epoll_add(inner, er, EPOLLIN | EPOLLET, er);
    guest::write(ew, b"z");
    let (in_outer, in_inner) = (wait(outer, 0).0, wait(inner, 0).0);
    println!("edge: outer {in_outer}, inner {in_inner}, then outer {}", wait(outer, 0).0);
    let (a, b) = (epoll(), epoll());
    let loops = [epoll_add(a, b, EPOLLIN, b), epoll_add(b, a, EPOLLIN, a)];
    println!("a loop: {loops:?}, poll {}, waits {:?} {:?}", polled(a), wait(a, 0), wait(b, 10));
    let (r, w) = guest::pipe(0);
    guest::write(w, b"x");
    epoll_add(b, r, EPOLLIN, r);
    println!(
        "a loop, b's pipe written: poll {}, waits {} {}",
        polled(a),
        wait(a, 0).0,
        wait(b, 0).0
    );
    let mut last = epoll();
    epoll_add(last, r, EPOLLIN, r);
    for level in 1..8 {
        let next = epoll();
        let added = epoll_add(next, last, EPOLLIN, last);
        println!("{level} above the pipe's: added {added}, ready {}", wait(next, 0).0);
        last = next;
    }
}
