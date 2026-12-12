//! A chain of socketpairs, stream and seqpacket by turns, each passed
//! (SCM_RIGHTS) inside the next and then closed, 20,000 deep: closing
//! the last drops them all, each pair's pipes holding the one before. In
//! the VM only (Linux refuses passing so deep, ETOOMANYREFS).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::net::{AF_UNIX, SCM_RIGHTS, SOCK_SEQPACKET, SOCK_STREAM, SOL_SOCKET};
use guest::{println, syscall6};

guest::entry!(main);

const DEPTH: usize = 20_000;

fn pair(ty: u32) -> (u64, u64) {
    let mut fds = [0u32; 2];
    syscall6(__NR_socketpair, AF_UNIX as u64, ty as u64, 0, fds.as_mut_ptr() as u64, 0, 0);
    (fds[0] as u64, fds[1] as u64)
}

/// sendmsg of a byte on `fd`, passing `a` and `b`.
fn pass(fd: u64, a: u64, b: u64) -> i64 {
    let byte = [0u8];
    let iov = [byte.as_ptr() as u64, 1];
    // A cmsghdr of two fds: its length (16 + 8), level, type, the fds.
    let control = [24, SOL_SOCKET as u64 | (SCM_RIGHTS as u64) << 32, a | b << 32];
    let msg = [0, 0, iov.as_ptr() as u64, 1, control.as_ptr() as u64, 24, 0];
    syscall6(__NR_sendmsg, fd, msg.as_ptr() as u64, 0, 0, 0, 0)
}

fn main() -> u64 {
    let (mut a, mut b) = pair(SOCK_STREAM);
    let mut passed = 0;
    for i in 0..DEPTH {
        let (c, d) = pair(if i % 2 == 0 { SOCK_SEQPACKET } else { SOCK_STREAM });
        passed += (pass(c, a, b) == 1) as usize;
        guest::close(a);
        guest::close(b);
        (a, b) = (c, d);
    }
    guest::close(a);
    guest::close(b);
    println!("passed {passed} of {DEPTH}, all closed");
    0
}
