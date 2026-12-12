//! At most 40 symlinks in a path: 40 open, 41 are ELOOP. In the VM only:
//! Linux's 40 are now and then ELOOP on a busy host.

#![no_std]
#![no_main]

use guest::errno::ELOOP;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

fn main() -> u64 {
    let (target, link) = (c".", c"data/s");
    syscall3(__NR_symlinkat, target.as_ptr() as u64, AT_FDCWD as u64, link.as_ptr() as u64);
    let mut path = [0u8; 128];
    for n in [40, 41] {
        let at = b"data/".len();
        path[..at].copy_from_slice(b"data/");
        (0..n).for_each(|i| path[at + 2 * i..][..2].copy_from_slice(b"s/"));
        path[at + 2 * n..][..10].copy_from_slice(b"hello.txt\0");
        let path = core::ffi::CStr::from_bytes_until_nul(&path).unwrap();
        let fd = guest::open(path, O_RDONLY);
        let got = if fd >= 0 {
            "opens"
        } else if -fd == ELOOP as i64 {
            "ELOOP"
        } else {
            "?"
        };
        guest::close(fd as u64);
        println!("{n} symlinks: {got}");
    }
    syscall3(__NR_unlinkat, AT_FDCWD as u64, link.as_ptr() as u64, 0);
    0
}
