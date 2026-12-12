//! /dev/ptmx opened with /dev/pts a link to /dev/ptmx: the new
//! terminal's /dev/pts/N can't be made under a file (ENOTDIR). In the VM
//! only: the host's /dev/pts is a mount.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

fn main() -> u64 {
    syscall3(__NR_rename, c"/dev/pts".as_ptr() as u64, c"/dev/pts.0".as_ptr() as u64, 0);
    syscall3(__NR_symlink, c"ptmx".as_ptr() as u64, c"/dev/pts".as_ptr() as u64, 0);
    println!("/dev/ptmx, /dev/pts a link to it: {}", guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY));
    0
}
