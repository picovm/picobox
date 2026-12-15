//! `/pbox-init load <dir>` reads the file stream on stdin into the
//! directory, made with its parents if missing: files, directories and
//! symlinks, each with its entry's mode and mtime, owned by the exec's user
//! (root, as docker cp makes them). A file or symlink replaces what is at
//! its path; a directory already there keeps its contents. Any other kind,
//! a path past 4,096 bytes, a stream cut short, or a failing call ends the
//! load, as in dump.rs.

use crate::dump::{PATH_MAX, check, fail, usage, write_or_fail};
use crate::sys::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::init::*;

pub fn load<'a>(mut args: impl Iterator<Item = &'a [u8]>) -> ! {
    let (Some(dir), None) = (args.next(), args.next()) else { usage() };
    make_dirs(dir);
    let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
    let at = check(dir, syscall!(__NR_open, dir.as_ptr(), flags)) as usize;
    let mut path = [0u8; PATH_MAX + 1];
    let mut data = [0u8; 1 << 16];
    loop {
        let mut head = [0u8; ENTRY];
        read_exact(&mut head);
        let head = Head::of(&head);
        if head.kind == END {
            exit(0)
        }
        let len = head.path_len as usize;
        if len > PATH_MAX {
            fail(b"stdin", ENAMETOOLONG)
        }
        read_exact(&mut path[..len]);
        path[len] = 0;
        let name = &path[..len];
        let mode = head.mode as usize;
        let path = path.as_ptr() as usize;
        match head.kind {
            FILE => {
                syscall!(__NR_unlinkat, at, path);
                let flags = O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC;
                let fd = check(name, syscall!(__NR_openat, at, path, flags, mode)) as usize;
                // Its mode whole, past the umask.
                check(name, syscall!(__NR_fchmod, fd, mode));
                let mut left = head.len;
                while left > 0 {
                    let n = left.min(data.len() as u64) as usize;
                    read_exact(&mut data[..n]);
                    write_or_fail(fd, name, &data[..n]);
                    left -= n as u64;
                }
                close(fd);
            }
            DIR => {
                let made = syscall!(__NR_mkdirat, at, path, mode);
                if made != -(EEXIST as isize) {
                    check(name, made);
                }
                check(name, syscall!(__NR_fchmodat, at, path, mode));
            }
            SYMLINK => {
                if head.len > PATH_MAX as u64 {
                    fail(name, ENAMETOOLONG)
                }
                let n = head.len as usize;
                read_exact(&mut data[..n]);
                data[n] = 0;
                syscall!(__NR_unlinkat, at, path);
                let made = syscall!(__NR_symlinkat, data.as_ptr(), at, path);
                check(name, made);
            }
            _ => fail(name, EINVAL),
        }
        let mtime = timespec { tv_sec: head.mtime as _, tv_nsec: 0 };
        let times = [mtime, mtime];
        let set = syscall!(__NR_utimensat, at, path, times.as_ptr(), AT_SYMLINK_NOFOLLOW);
        check(name, set);
    }
}

/// Stdin's next `buf.len()` bytes: a stream cut short fails.
fn read_exact(buf: &mut [u8]) {
    if let Err(e) = read_stdin(buf) {
        fail(b"stdin", e)
    }
}
