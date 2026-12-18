//! A directory of 1,024 names that differ only in their last digits, made
//! out of order, looked up, renamed, and removed: each name finds its own
//! file throughout, and a listing gives exactly the names there.

use guest::linux::*;
use guest::{Path, at, path, println, syscall3, syscall4, two};

const FILES: usize = 1024;
/// Half of the names never have a file but by a rename.
const NAMES: usize = 2 * FILES;

fn name(i: usize) -> Path {
    path!("same/artifact_{i:04}.json")
}

/// The file each name should have: file `i` is `i` bytes long.
type Files = [Option<usize>; NAMES];

/// How many names a stat finds otherwise than `files` says, and how many a
/// listing does.
fn wrong(files: &Files) -> (usize, usize) {
    let found = |i: usize| guest::stat(name(i).cstr(), 0).ok().map(|st| st.st_size as usize);
    let by_stat = (0..NAMES).filter(|&i| found(i) != files[i]).count();

    let mut listed = [0; NAMES];
    let fd = guest::open(c"same", O_RDONLY | O_DIRECTORY) as u64;
    let mut dents = [0u8; 4096];
    loop {
        let n = syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, dents.len() as u64);
        if n <= 0 {
            break;
        }
        let mut off = 0;
        while off < n as usize {
            let reclen = u16::from_le_bytes([dents[off + 16], dents[off + 17]]) as usize;
            let record = &dents[off + 19..off + reclen];
            off += reclen;
            let Some(digits) = record.strip_prefix(b"artifact_") else { continue };
            let i: usize = core::str::from_utf8(&digits[..4]).unwrap().parse().unwrap();
            listed[i] += 1;
        }
    }
    guest::close(fd);
    let by_listing = (0..NAMES).filter(|&i| listed[i] != files[i].is_some() as usize).count();
    (by_stat, by_listing)
}

pub fn run() -> u64 {
    let mut files: Files = [None; NAMES];
    at(__NR_mkdirat, c"same", 0o755);
    // An odd step through a power of two visits each once, out of order.
    let scattered = || (0..FILES).map(|i| i * 389 % FILES);

    for i in scattered() {
        let flags = (O_CREAT | O_EXCL | O_WRONLY) as u64;
        let path = name(i);
        let fd = syscall4(__NR_openat, AT_FDCWD as u64, path.cstr().as_ptr() as u64, flags, 0o644);
        assert!(fd >= 0);
        assert_eq!(syscall3(__NR_ftruncate, fd as u64, i as u64, 0), 0);
        guest::close(fd as u64);
        files[i] = Some(i);
    }
    println!("made: wrong {:?}", wrong(&files));

    // Of each four: one removed, one renamed to a new name, one renamed
    // over the next, which is the fourth.
    for i in scattered() {
        let to = match i % 4 {
            0 => {
                assert_eq!(at(__NR_unlinkat, name(i).cstr(), 0), 0);
                files[i] = None;
                continue;
            }
            1 => i + FILES,
            2 => i + 1,
            _ => continue,
        };
        assert_eq!(two(__NR_renameat, name(i).cstr(), name(to).cstr()), 0);
        files[to] = files[i].take();
    }
    println!("removed and renamed: wrong {:?}", wrong(&files));

    for (i, file) in files.iter_mut().enumerate() {
        let removed = at(__NR_unlinkat, name(i).cstr(), 0) == 0;
        assert_eq!(removed, file.take().is_some());
    }
    println!("all removed: wrong {:?}", wrong(&files));
    println!("rmdir {}", at(__NR_unlinkat, c"same", AT_REMOVEDIR as u64));
    0
}
