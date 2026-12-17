//! /proc/diff lists what the run changed in the image, a record each:
//! `D` a name gone, `A` a name added (and all under it), `C` an image
//! entry changed in place. Each change below makes the records the test
//! expects, and some make none. Written to stdout a record a line. VM
//! only: a host has no such file.

use guest::linux::*;
use guest::{syscall3, syscall4, syscall6};

fn unlink(path: &core::ffi::CStr, flags: u32) {
    syscall3(__NR_unlinkat, AT_FDCWD as u64, path.as_ptr() as u64, flags as u64);
}

fn rename(from: &core::ffi::CStr, to: &core::ffi::CStr) {
    let (from, to) = (from.as_ptr() as u64, to.as_ptr() as u64);
    syscall4(__NR_renameat, AT_FDCWD as u64, from, AT_FDCWD as u64, to);
}

pub fn run() -> u64 {
    // Written, and chmodded: `C`.
    let fd = guest::open(c"data/sub/inner.txt", O_WRONLY) as u64;
    guest::write(fd, b"changed\n");
    guest::close(fd);
    syscall3(__NR_chmod, c"data/big".as_ptr() as u64, 0o600, 0);
    // Chmodded to the mode it has: no record.
    syscall3(__NR_chmod, c"data/hello.txt".as_ptr() as u64, 0o644, 0);
    // Made, a file and a directory with a file in it: `A` each, and its
    // directory `C`; nothing under the new directory.
    guest::close(guest::open(c"data/new", O_WRONLY | O_CREAT) as u64);
    syscall3(__NR_mkdir, c"data/newdir".as_ptr() as u64, 0o755, 0);
    guest::close(guest::open(c"data/newdir/f", O_WRONLY | O_CREAT) as u64);
    // Removed, one held open: `D` each, and their directory `C`.
    let held = guest::open(c"lower/f", O_RDONLY) as u64;
    unlink(c"lower/f", 0);
    unlink(c"lower/b", 0);
    // A directory removed with what is in it: `D` alone.
    unlink(c"lower/sub/inner", 0);
    unlink(c"lower/sub", AT_REMOVEDIR);
    // An image directory moved: `D` and `A`, its subtree not listed.
    rename(c"moving/dir", c"data/moved");
    // A second name for an image file: `A`, the file's own name no record.
    syscall3(__NR_link, c"data/one".as_ptr() as u64, c"data/three".as_ptr() as u64, 0);
    // An image name removed and made again: `D` and `A`.
    unlink(c"data/two", 0);
    guest::close(guest::open(c"data/two", O_WRONLY | O_CREAT) as u64);
    // Written through a shared mapping, its size and time as they were: `C`.
    let fd = guest::open(c"data/big2", O_RDWR) as u64;
    let (prot, flags) = ((PROT_READ | PROT_WRITE) as u64, MAP_SHARED as u64);
    let map = syscall6(__NR_mmap, 0, 4096, prot, flags, fd, 0) as *mut u8;
    // SAFETY: a page of the file, mapped writable.
    unsafe { map.write(b'y') };
    syscall3(__NR_munmap, map as u64, 4096, 0);
    guest::close(fd);
    // A name in the root removed (this program's): `D`, and the root `C`.
    unlink(c"/diff", 0);
    let mut records = [0u8; 4096];
    let fd = guest::open(c"/proc/diff", O_RDONLY) as u64;
    let len = guest::read_to_end(fd, &mut records);
    for b in &mut records[..len] {
        if *b == 0 {
            *b = b'\n';
        }
    }
    guest::write(1, &records[..len]);
    guest::close(held);
    0
}
