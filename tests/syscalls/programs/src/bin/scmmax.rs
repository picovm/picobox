//! A send passes at most 253 files (Linux's SCM_MAX_FD), counted over
//! all its SCM_RIGHTS messages: one more is EINVAL, before any fd is
//! looked up (a bad one among them is EINVAL too, not EBADF).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::net::{AF_UNIX, SCM_RIGHTS, SOCK_STREAM, SOL_SOCKET};
use guest::{println, syscall6};

guest::entry!(main);

/// A cmsghdr's length, level and type, in ints, before its fds.
const HEAD: usize = 4;

/// sendmsg of a byte on `fd`, passing `file` `first` times in one
/// SCM_RIGHTS message and `second` times in another, whose first fd is
/// `second_first`.
fn pass(fd: u64, file: u32, first: usize, second: usize, second_first: u32) -> i64 {
    let mut control = [0u32; 2 * HEAD + 256];
    let mut at = 0;
    for count in [first, second] {
        control[at] = 16 + 4 * count as u32; // cmsg_len's low half
        control[at + 2] = SOL_SOCKET;
        control[at + 3] = SCM_RIGHTS;
        control[at + HEAD..at + HEAD + count].fill(file);
        // Each message's length rounded to 8 bytes.
        at += (HEAD + count).next_multiple_of(2);
    }
    control[first.next_multiple_of(2) + 2 * HEAD] = second_first;
    let byte = [0u8];
    let iov = [byte.as_ptr() as u64, 1];
    let msg = [0, 0, iov.as_ptr() as u64, 1, control.as_ptr() as u64, at as u64 * 4, 0];
    syscall6(__NR_sendmsg, fd, msg.as_ptr() as u64, 0, 0, 0, 0)
}

fn main() -> u64 {
    let mut fds = [0u32; 2];
    syscall6(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, fds.as_mut_ptr() as u64, 0, 0);
    let (fd, file) = (fds[0] as u64, fds[1]);
    println!("253 files: {}", pass(fd, file, 253, 0, file));
    println!("254 files: {}", pass(fd, file, 254, 0, file));
    println!("253 files over two messages: {}", pass(fd, file, 200, 53, file));
    println!("254 files over two messages: {}", pass(fd, file, 200, 54, file));
    println!("254, a bad one in the second: {}", pass(fd, file, 200, 54, 1000));
    println!("253, a bad one in the second: {}", pass(fd, file, 200, 53, 1000));
    0
}
