//! A walk through /proc/self/fd/N to a file a call is using is ELOOP:
//! a Unix socket's connect, bind or datagram send to its own fd's path;
//! and, with /dev/pts a link to /proc/self/fd, a terminal master's last
//! close (which removes its /dev/pts/N) inside a call on fd N: a read
//! that drops the master passed with the bytes, and a shutdown that
//! frees the pipe holding it. In the VM only: Linux's errors are
//! ECONNREFUSED and ENOTDIR, and its /dev/pts is a mount.

#![no_std]
#![no_main]

use core::ffi::CStr;
use guest::ioctl::TIOCGPTN;
use guest::linux::*;
use guest::net::{AF_UNIX, SCM_RIGHTS, SHUT_RD, SHUT_WR, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET};
use guest::{path, println, syscall3, syscall6};

guest::entry!(main);

/// A struct sockaddr_un of `path`, and its length.
fn sockaddr(path: &CStr) -> ([u8; 110], u64) {
    let path = path.to_bytes_with_nul();
    let mut addr = [0u8; 110];
    addr[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    addr[2..2 + path.len()].copy_from_slice(path);
    (addr, 2 + path.len() as u64)
}

fn socket(ty: u32) -> u64 {
    syscall3(__NR_socket, AF_UNIX as u64, ty as u64, 0) as u64
}

fn pair() -> (u64, u64) {
    let mut fds = [0u32; 2];
    syscall6(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, fds.as_mut_ptr() as u64, 0, 0);
    (fds[0] as u64, fds[1] as u64)
}

/// `call` (connect or bind) of `fd` to `path`.
fn at(call: u32, fd: u64, path: &CStr) -> i64 {
    let (addr, len) = sockaddr(path);
    syscall3(call, fd, addr.as_ptr() as u64, len)
}

/// sendmsg of a byte on `fd`, passing `file`.
fn pass(fd: u64, file: u64) -> i64 {
    let byte = [0u8];
    let iov = [byte.as_ptr() as u64, 1];
    let control = [20, SOL_SOCKET as u64 | (SCM_RIGHTS as u64) << 32, file];
    let msg = [0, 0, iov.as_ptr() as u64, 1, control.as_ptr() as u64, 24, 0];
    syscall6(__NR_sendmsg, fd, msg.as_ptr() as u64, 0, 0, 0, 0)
}

fn path_call(nr: u32, from: &CStr, to: &CStr) {
    syscall3(nr, from.as_ptr() as u64, to.as_ptr() as u64, 0);
}

/// A new terminal's master passed over `to`, and closed here: the
/// message holds its last reference. Its number, /dev/pts/N's N.
fn master_passed(to: u64) -> u64 {
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let mut n = 0u32;
    syscall3(__NR_ioctl, master, TIOCGPTN as u64, &raw mut n as u64);
    pass(to, master);
    guest::close(master);
    n as u64
}

/// `fd` moved to `n`; /dev/pts made a link to /proc/self/fd.
fn at_number(fd: u64, n: u64) -> u64 {
    if fd != n {
        syscall3(__NR_dup2, fd, n, 0);
        guest::close(fd);
    }
    path_call(__NR_rename, c"/dev/pts", c"/dev/pts.0");
    path_call(__NR_symlink, c"/proc/self/fd", c"/dev/pts");
    n
}

fn pts_back() {
    syscall3(__NR_unlink, c"/dev/pts".as_ptr() as u64, 0, 0);
    path_call(__NR_rename, c"/dev/pts.0", c"/dev/pts");
}

fn main() -> u64 {
    // Terminals numbered past the fds in use, so that each case's fd can
    // take its master's number.
    for _ in 0..20 {
        guest::close(guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64);
    }
    let stream = socket(SOCK_STREAM);
    let own = path!("/proc/self/fd/{stream}");
    println!("connect to itself: {}", at(__NR_connect, stream, own.cstr()));
    let under = path!("/proc/self/fd/{stream}/x");
    println!("bind under itself: {}", at(__NR_bind, stream, under.cstr()));
    guest::close(stream);

    // A datagram socket connected to a path, then the path a link to its fd.
    let (peer, dgram) = (socket(SOCK_DGRAM), socket(SOCK_DGRAM));
    at(__NR_bind, peer, c"data/dgram");
    at(__NR_connect, dgram, c"data/dgram");
    syscall3(__NR_unlink, c"data/dgram".as_ptr() as u64, 0, 0);
    path_call(__NR_symlink, path!("/proc/self/fd/{dgram}").cstr(), c"data/dgram");
    println!("datagram write to itself: {}", guest::write(dgram, b"x"));
    let (addr, len) = sockaddr(c"data/dgram");
    let x = b"x".as_ptr() as u64;
    let sent = syscall6(__NR_sendto, dgram, x, 1, 0, addr.as_ptr() as u64, len);
    println!("datagram sendto itself: {sent}");

    // A read dropping the master it received, not asking for files.
    let (a, b) = pair();
    let n = master_passed(b);
    let a = at_number(a, n);
    println!("read dropping a master: {}", guest::read(a, &mut [0; 4]));
    pts_back();

    // Both directions shut, the second freeing the pipe holding the master.
    let (a, b) = pair();
    let n = master_passed(b);
    let a = at_number(a, n);
    syscall3(__NR_shutdown, b, SHUT_WR as u64, 0);
    println!("shutdown freeing a master: {}", syscall3(__NR_shutdown, a, SHUT_RD as u64, 0));
    pts_back();
    0
}
