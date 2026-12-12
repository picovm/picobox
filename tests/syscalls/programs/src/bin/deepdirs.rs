//! 20,000 nested directories, removed from the bottom while the deepest
//! is the cwd, then the cwd let go: each removed directory was held only
//! by its child's, and letting go of the chain overflowed the kernel's
//! stack, one drop inside another (the review of 2026-11-14).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

const DEPTH: u32 = 20_000;

fn main() -> u64 {
    let d = c"d".as_ptr() as u64;
    for _ in 0..DEPTH {
        assert_eq!(syscall3(__NR_mkdir, d, 0o755, 0), 0);
        assert_eq!(syscall3(__NR_chdir, d, 0, 0), 0);
    }
    // Each level's parent opened through the one below, then its "d"
    // (the one below) removed.
    let up = c"..".as_ptr() as u64;
    let mut dir = AT_FDCWD as i64 as u64;
    for _ in 0..DEPTH {
        let parent = syscall4(__NR_openat, dir, up, (O_RDONLY | O_DIRECTORY) as u64, 0);
        assert!(parent >= 0);
        if dir != AT_FDCWD as i64 as u64 {
            guest::close(dir);
        }
        dir = parent as u64;
        assert_eq!(syscall3(__NR_unlinkat, dir, d, AT_REMOVEDIR as u64), 0);
    }
    // The chain's last hold.
    assert_eq!(syscall3(__NR_fchdir, dir, 0, 0), 0);
    println!("{DEPTH} levels removed, the cwd let go");
    0
}
