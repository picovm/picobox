//! Counts and values past Linux's limits, each refused (or cut) before
//! the call touches the memory they would name: more iovecs than
//! UIO_MAXIOV for readv, writev, sendmsg, and recvmsg (2^40 of them once
//! ran the kernel out of memory), and a sendmmsg of more messages than
//! that sends that many; epoll_wait's maxevents outside 1 to
//! INT_MAX / 12 (glibc widens -1 with its sign, which once overflowed);
//! poll's nfds past RLIMIT_NOFILE; TIOCSPGRP's negative group (whose ^C
//! once signalled pid 1); and an eventfd write of 2^64 - 1.

#![no_std]
#![no_main]

use guest::errno::{EINVAL, EMSGSIZE};
use guest::ioctl::TIOCSPGRP;
use guest::linux::*;
use guest::net::{AF_UNIX, MSG_DONTWAIT, SOCK_STREAM};
use guest::{println, syscall3, syscall6};

guest::entry!(main);

/// Zero-length iovecs, one more than UIO_MAXIOV: none is ever read.
static IOVECS: [[u64; 2]; UIO_MAXIOV as usize + 1] = [[0; 2]; UIO_MAXIOV as usize + 1];

/// Empty messages (struct mmsghdr: a msghdr and the length sent), one
/// more than UIO_MAXIOV.
static mut MESSAGES: [[u64; 8]; UIO_MAXIOV as usize + 1] = [[0; 8]; UIO_MAXIOV as usize + 1];

/// The errno of a failed call, or what it returned.
fn errno(ret: i64) -> &'static str {
    match -ret as u32 {
        EINVAL => "EINVAL",
        EMSGSIZE => "EMSGSIZE",
        _ if ret >= 0 => "ok",
        _ => "another error",
    }
}

fn main() -> u64 {
    let mut fds = [0u32; 2];
    let pair = fds.as_mut_ptr() as u64;
    syscall6(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, pair, 0, 0);
    let (a, b) = (fds[0] as u64, fds[1] as u64);
    let iov = IOVECS.as_ptr() as u64;
    let over = UIO_MAXIOV as u64 + 1;
    let (r, _w) = guest::pipe(0);
    println!("readv of {over}: {}", errno(syscall3(__NR_readv, r, iov, over)));
    println!("writev of {over}: {}", errno(syscall3(__NR_writev, 1, iov, over)));
    for count in [over, 1 << 40] {
        // struct msghdr: name and its length, iovecs and their count,
        // control and its length, flags.
        let msg = [0, 0, iov, count, 0, 0, 0];
        let msg = msg.as_ptr() as u64;
        let sent = syscall6(__NR_sendmsg, a, msg, 0, 0, 0, 0);
        let received = syscall6(__NR_recvmsg, b, msg, MSG_DONTWAIT as u64, 0, 0, 0);
        println!("sendmsg, recvmsg of {count}: {} {}", errno(sent), errno(received));
    }
    let messages = &raw mut MESSAGES as u64;
    let sent = syscall6(__NR_sendmmsg, a, messages, over, MSG_DONTWAIT as u64, 0, 0);
    println!("sendmmsg of {over}: {sent}");

    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let events = [0u64; 2];
    let events = events.as_ptr() as u64;
    // 0, -1 widened with its sign and not, and one past EP_MAX_EVENTS.
    for max in [0, u64::MAX, u32::MAX as u64, i32::MAX as u64 / 12 + 1] {
        let ret = syscall6(__NR_epoll_wait, ep, events, max, 0, 0, 0);
        println!("epoll_wait of {max:#x}: {}", errno(ret));
    }

    // Natively, a limit lowered to ours (fd::MAX_FDS); in the VM, where
    // limits are fixed, it is so already.
    let limit = [1024u64; 2];
    syscall6(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, limit.as_ptr() as u64, 0, 0, 0);
    // Zeroed pollfds, writable, each fd 0 asking for nothing.
    let ret = syscall3(__NR_poll, messages, 1025, 0);
    println!("poll of 1025: {}", errno(ret));

    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let group = -1i32;
    let ret = syscall3(__NR_ioctl, master, TIOCSPGRP as u64, &raw const group as u64);
    println!("TIOCSPGRP of -1: {}", errno(ret));

    let efd = syscall3(__NR_eventfd2, 0, EFD_NONBLOCK as u64, 0) as u64;
    guest::write(efd, &1u64.to_le_bytes());
    let ret = guest::write(efd, &u64::MAX.to_le_bytes());
    let mut count = [0u8; 8];
    guest::read(efd, &mut count);
    println!(
        "eventfd write of {:#x}: {}, then {}",
        u64::MAX,
        errno(ret),
        u64::from_le_bytes(count)
    );
    0
}
