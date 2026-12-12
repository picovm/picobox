//! A terminal's last end closed by close_range, by dup2 over its fd, or
//! at exec (close-on-exec), with /dev/pts a link to /proc/self/fd: its
//! /dev/pts/N's removal walks to the fd being closed, which reads as
//! closed (no second close of the file). In the VM only: the host's
//! /dev/pts is a mount.

#![no_std]
#![no_main]

use guest::ioctl::TIOCGPTN;
use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

/// A new terminal's master, at the fd of its number (/dev/pts/N's N).
fn master_at_its_number() -> u64 {
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let mut n = 0u32;
    syscall3(__NR_ioctl, master, TIOCGPTN as u64, &raw mut n as u64);
    syscall3(__NR_dup2, master, n as u64, 0);
    guest::close(master);
    n as u64
}

/// /dev/pts a link to /proc/self/fd (`on`), or itself again.
fn pts_through_fds(on: bool) {
    if on {
        syscall3(__NR_rename, c"/dev/pts".as_ptr() as u64, c"/dev/pts.0".as_ptr() as u64, 0);
        syscall3(__NR_symlink, c"/proc/self/fd".as_ptr() as u64, c"/dev/pts".as_ptr() as u64, 0);
    } else {
        syscall3(__NR_unlink, c"/dev/pts".as_ptr() as u64, 0, 0);
        syscall3(__NR_rename, c"/dev/pts.0".as_ptr() as u64, c"/dev/pts".as_ptr() as u64, 0);
    }
}

fn main() -> u64 {
    if guest::args().nth(1).is_some() {
        pts_through_fds(false);
        println!("closed at exec");
        return 0;
    }
    // Terminals numbered past the fds in use, so that each case's fd can
    // take its master's number.
    for _ in 0..20 {
        guest::close(guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64);
    }
    let fd = master_at_its_number();
    pts_through_fds(true);
    println!("close_range: {}", syscall3(__NR_close_range, fd, fd, 0));
    pts_through_fds(false);
    let fd = master_at_its_number();
    let null = guest::open(c"/dev/null", O_RDONLY) as u64;
    pts_through_fds(true);
    println!("dup2 over it: {}", syscall3(__NR_dup2, null, fd, 0) == fd as i64);
    pts_through_fds(false);
    let fd = master_at_its_number();
    syscall3(__NR_fcntl, fd, F_SETFD as u64, FD_CLOEXEC as u64);
    pts_through_fds(true);
    let argv = [c"/prog".as_ptr() as u64, c"after".as_ptr() as u64, 0];
    syscall4(__NR_execve, argv[0], argv.as_ptr() as u64, [0u64].as_ptr() as u64, 0);
    1
}
