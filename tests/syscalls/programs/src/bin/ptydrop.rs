//! A pseudo-terminal's /dev/pts/N goes with its last end, but only its
//! own: a file a program made at the next number stays when /dev/ptmx's
//! open fails on it (EEXIST); and with /dev replaced by a file, a master's
//! close ends no more than its name's removal, the name left reporting
//! no device (rdev 0). In the VM only: the host's
//! /dev is a mount.

#![no_std]
#![no_main]

use guest::errno::EEXIST;
use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

fn create(path: &core::ffi::CStr) {
    let flags = (O_CREAT | O_WRONLY) as u64;
    let fd = syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags, 0o644);
    guest::close(fd as u64);
}

fn main() -> u64 {
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64; // number 0
    create(c"/dev/pts/1");
    let second = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY);
    println!("/dev/ptmx over a file at its name: EEXIST {}", second == -(EEXIST as i64));
    println!("the file kept: {}", guest::stat(c"/dev/pts/1", 0).is_ok());
    syscall3(__NR_rename, c"/dev".as_ptr() as u64, c"/old".as_ptr() as u64, 0);
    create(c"/dev");
    guest::close(master);
    let kept = guest::stat(c"/old/pts/0", 0);
    let rdev = kept.as_ref().map_or(u64::MAX, |st| st.st_rdev);
    println!("the master closed, /dev a file: /old/pts/0 kept {}, rdev {rdev}", kept.is_ok());
    0
}
