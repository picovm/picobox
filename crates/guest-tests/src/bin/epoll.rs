//! Event loops: a non-blocking pipe, epoll (level- and edge-triggered),
//! an eventfd, and a socketpair.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::net::{AF_UNIX, SOCK_STREAM};
use guest::{println, syscall3};

guest::entry!(main);

fn sys(nr: u32, a: u64, b: u64, c: u64, d: u64) -> i64 {
    unsafe { guest::syscall6(nr, a, b, c, d, 0, 0) }
}

/// epoll_wait with a zero timeout: how many events, and the first one's data.
fn poll(ep: u64) -> (i64, u64) {
    let mut events = [0u8; 24]; // two packed struct epoll_event
    let n = sys(__NR_epoll_pwait, ep, events.as_mut_ptr() as u64, 2, 0);
    (n, u64::from_le_bytes(events[4..12].try_into().unwrap()))
}

fn add(ep: u64, fd: u64, events: u32, data: u64) -> i64 {
    let mut event = [0u8; 12];
    event[..4].copy_from_slice(&events.to_le_bytes());
    event[4..].copy_from_slice(&data.to_le_bytes());
    sys(
        __NR_epoll_ctl,
        ep,
        EPOLL_CTL_ADD as u64,
        fd,
        event.as_ptr() as u64,
    )
}

fn main() -> u64 {
    let mut fds = [0u32; 2];
    syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, O_NONBLOCK as u64, 0);
    let (r, w) = (fds[0] as u64, fds[1] as u64);
    let mut buf = [0u8; 8];
    println!("empty read: {}", -guest::read(r, &mut buf) == EAGAIN as i64);

    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    println!("add: {}", add(ep, r, EPOLLIN, 7));
    println!("before a write: {:?}", poll(ep));
    guest::write(w, b"x");
    println!("after a write: {:?}", poll(ep));
    println!("still readable: {:?}", poll(ep)); // level-triggered

    let ep2 = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    add(ep2, r, EPOLLIN | EPOLLET, 9);
    println!("edge, once: {:?}", poll(ep2));
    println!("edge, not again: {:?}", poll(ep2));

    let efd = syscall3(__NR_eventfd2, 0, EFD_NONBLOCK as u64, 0) as u64;
    println!(
        "eventfd empty: {}",
        -guest::read(efd, &mut buf) == EAGAIN as i64
    );
    guest::write(efd, &3u64.to_le_bytes());
    guest::write(efd, &4u64.to_le_bytes());
    guest::read(efd, &mut buf);
    println!("eventfd sum: {}", u64::from_le_bytes(buf));

    // Each end of a socketpair reads what the other writes.
    let ty = (SOCK_STREAM | O_NONBLOCK) as u64;
    let pair = sys(
        __NR_socketpair,
        AF_UNIX as u64,
        ty,
        0,
        fds.as_mut_ptr() as u64,
    );
    let (a, b) = (fds[0] as u64, fds[1] as u64);
    guest::write(a, b"ab");
    guest::write(b, b"ba");
    let n = guest::read(b, &mut buf);
    println!(
        "socketpair {pair}: b got {:?}",
        core::str::from_utf8(&buf[..n as usize])
    );
    let n = guest::read(a, &mut buf);
    println!("a got {:?}", core::str::from_utf8(&buf[..n as usize]));
    println!("a empty: {}", -guest::read(a, &mut buf) == EAGAIN as i64);
    guest::close(b);
    println!("a after b closed: {}", guest::read(a, &mut buf));
    0
}
