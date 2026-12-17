//! `/pbox-init load <dir> [<name>]` reads the file stream on stdin into the
//! directory, made with its parents if missing: files, directories,
//! symlinks and hard links (to an earlier entry's path), each with its
//! entry's mode, owner and mtime. With `<name>`, the stream is one file,
//! written as `<dir>/<name>`, or into it by its own name if that is a
//! directory (docker cp's and COPY's rule). A file replaces what is at its
//! path, but for a symlink, written through to where it leads (made if
//! missing), as COPY writes; a symlink or hard link replaces what is
//! there; a directory already there keeps its contents. Any other kind, a
//! path past 4,096 bytes, a stream cut short, or a failing call ends the
//! load, as in dump.rs.

use crate::dump::{PATH_MAX, check, fail, usage, write_or_fail};
use crate::sys::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::transfer::*;

pub fn load<'a>(mut args: impl Iterator<Item = &'a [u8]>) -> ! {
    let (Some(dir), file_as, None) = (args.next(), args.next(), args.next()) else { usage() };
    make_dirs(dir);
    let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
    let dir_fd = check(dir, syscall!(__NR_open, dir.as_ptr(), flags)) as usize;
    let mut path = [0u8; PATH_MAX + 1];
    let mut data = [0u8; 1 << 16];
    loop {
        let mut head = [0u8; Entry::LEN];
        read_exact(&mut head);
        let head = Entry::of(&head);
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
        let mut at = dir_fd;
        let mut path = path.as_ptr() as usize;
        let mtime = timespec { tv_sec: head.mtime as _, tv_nsec: 0 };
        let times = [mtime, mtime];
        let (uid, gid) = (head.uid as usize, head.gid as usize);
        match head.kind {
            FILE => {
                if let Some(file_as) = file_as {
                    // Its own name inside `<name>` if that is a directory.
                    let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
                    let into = syscall!(__NR_openat, at, file_as.as_ptr(), flags);
                    if into >= 0 {
                        at = into as usize;
                    } else {
                        path = file_as.as_ptr() as usize;
                    }
                }
                // Not a symlink (readlinkat's EINVAL): replaced, not written through.
                if syscall!(__NR_readlinkat, at, path, data.as_mut_ptr(), 1) < 0 {
                    syscall!(__NR_unlinkat, at, path, 0);
                }
                let flags = O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC;
                let fd = check(name, syscall!(__NR_openat, at, path, flags, mode)) as usize;
                // Its owner, then its mode whole (past the umask, and the
                // set-id bits a chown clears).
                check(name, syscall!(__NR_fchown, fd, uid, gid));
                check(name, syscall!(__NR_fchmod, fd, mode));
                let mut left = head.len;
                while left > 0 {
                    let n = left.min(data.len() as u64) as usize;
                    read_exact(&mut data[..n]);
                    write_or_fail(fd, name, &data[..n]);
                    left -= n as u64;
                }
                // Its own times, not a symlink's it was written through.
                check(name, syscall!(__NR_utimensat, fd, 0, times.as_ptr(), 0));
                close(fd);
                continue;
            }
            DIR => {
                let made = syscall!(__NR_mkdirat, at, path, mode);
                if made != -(EEXIST as isize) {
                    check(name, made);
                }
                // A symlink there to a directory is followed, as the
                // kernel follows it for what goes in: owner, mode and times
                // are the directory's.
                check(name, syscall!(__NR_fchownat, at, path, uid, gid, 0));
                check(name, syscall!(__NR_fchmodat, at, path, mode));
            }
            SYMLINK | LINK => {
                if head.len > PATH_MAX as u64 {
                    fail(name, ENAMETOOLONG)
                }
                let n = head.len as usize;
                read_exact(&mut data[..n]);
                data[n] = 0;
                syscall!(__NR_unlinkat, at, path, 0);
                let made = if head.kind == SYMLINK {
                    syscall!(__NR_symlinkat, data.as_ptr(), at, path)
                } else {
                    syscall!(__NR_linkat, at, data.as_ptr(), at, path, 0)
                };
                check(name, made);
                let owned = syscall!(__NR_fchownat, at, path, uid, gid, AT_SYMLINK_NOFOLLOW);
                check(name, owned);
            }
            _ => fail(name, EINVAL),
        }
        let follow = if head.kind == DIR { 0 } else { AT_SYMLINK_NOFOLLOW };
        check(name, syscall!(__NR_utimensat, at, path, times.as_ptr(), follow));
    }
}

/// Stdin's next `buf.len()` bytes: a stream cut short fails.
fn read_exact(buf: &mut [u8]) {
    if let Err(e) = read_stdin(buf) {
        fail(b"stdin", e)
    }
}
