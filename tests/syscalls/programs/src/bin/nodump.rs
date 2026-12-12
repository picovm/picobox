//! statx's NODUMP, which marks what is the image's unchanged (an earlier change's
//! mark for `pbox image`; a known difference from Linux): an image file, directory, and
//! symlink have it, also one held open (not one removed while held); a
//! file written, chmodded, or made in the run lacks it, as does a
//! directory whose names changed. VM only: a host's files lack it.

#![no_std]
#![no_main]

use core::ffi::CStr;
use guest::linux::*;
use guest::{println, syscall3, syscall6};

guest::entry!(main);

/// `path`'s statx attributes, from `dirfd` (AT_FDCWD for a path), as
/// "nodump" or "-", or the error; "?" if the mask leaves NODUMP out.
fn nodump(dirfd: i32, path: &CStr, flags: u32) -> &'static str {
    let mut x: statx = unsafe { core::mem::zeroed() };
    let (fd, p, mask) = (dirfd as u64, path.as_ptr() as u64, STATX_BASIC_STATS as u64);
    if syscall6(__NR_statx, fd, p, flags as u64, mask, &raw mut x as u64, 0) < 0 {
        return "error";
    }
    let bit = STATX_ATTR_NODUMP as u64;
    if x.stx_attributes_mask & bit == 0 {
        return "?";
    }
    if x.stx_attributes & bit != 0 { "nodump" } else { "-" }
}

fn main() -> u64 {
    // An image file and directory held open, not changed, their inodes made
    // for the fds.
    let held = guest::open(c"data/one", O_RDONLY) as i32;
    let held_dir = guest::open(c"moving/dir", O_RDONLY | O_DIRECTORY) as i32;
    // One removed while held: no name left, so not the image's.
    let removed = guest::open(c"lower/f", O_RDONLY) as i32;
    syscall3(__NR_unlink, c"lower/f".as_ptr() as u64, 0, 0);
    let fd = guest::open(c"data/sub/inner.txt", O_WRONLY) as u64;
    guest::write(fd, b"changed\n");
    syscall3(__NR_chmod, c"data/big".as_ptr() as u64, 0o600, 0);
    let made = guest::open(c"data/new", O_WRONLY | O_CREAT) as u64;
    guest::close(made);
    syscall3(__NR_unlink, c"lower/b".as_ptr() as u64, 0, 0);
    let cases: [(&str, i32, &CStr, u32); 12] = [
        ("an image file", AT_FDCWD, c"data/hello.txt", 0),
        ("one held open", held, c"", AT_EMPTY_PATH),
        ("removed while held", removed, c"", AT_EMPTY_PATH),
        ("written", AT_FDCWD, c"data/sub/inner.txt", 0),
        ("chmodded", AT_FDCWD, c"data/big", 0),
        ("made", AT_FDCWD, c"data/new", 0),
        ("an image directory", AT_FDCWD, c"lower/sub", 0),
        ("an image directory held open", held_dir, c"", AT_EMPTY_PATH),
        ("a directory with a file made in it", AT_FDCWD, c"data", 0),
        ("a directory with a file removed", AT_FDCWD, c"lower", 0),
        ("an image symlink", AT_FDCWD, c"data/link", AT_SYMLINK_NOFOLLOW),
        ("its target", AT_FDCWD, c"data/link", 0),
    ];
    for (what, dirfd, path, flags) in cases {
        println!("{what}: {}", nodump(dirfd, path, flags));
    }
    0
}
