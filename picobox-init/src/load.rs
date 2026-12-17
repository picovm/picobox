//! `/pbox-init load <dest>` reads a tar on stdin (`picobox_abi::tar`), as `dump`
//! writes one: files, directories, symlinks and hard links (to an earlier
//! entry's name), each with its entry's mode, owner and mtime; devices and
//! fifos left out. A tar of a directory (`.`, then the names under it)
//! goes into the directory `<dest>`, made with its parents if missing, `.`
//! itself not written; one of a file goes to `<dest>`, or into it by its own name
//! if that is a directory or ends in `/` (docker cp's and COPY's rule). A
//! file replaces what is at its path, but for a symlink, written through
//! to where it leads (made if missing), as COPY writes; a symlink or hard
//! link replaces what is there; a directory already there keeps its
//! contents. Any other kind, a name past 4,096 bytes, a tar cut short, or
//! a failing call ends the load, as in dump.rs.

use crate::dump::{PATH_MAX, check, fail, usage, write_or_fail};
use crate::sys::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::tar::{self, *};

#[optimize(size)]
pub fn load<'a>(mut args: impl Iterator<Item = &'a [u8]>) -> ! {
    let (Some(dest), None) = (args.next(), args.next()) else { usage() };
    // Where entries go: a directory's fd, and the name a file's tar
    // writes there, if not its own; set by the first entry.
    let mut into: Option<(usize, Option<&[u8]>)> = None;
    let mut name = [0u8; PATH_MAX + 1];
    let mut link = [0u8; PATH_MAX + 1];
    let mut data = [0u8; 1 << 16];
    let (mut name_len, mut link_len) = (None, None);
    loop {
        let mut block = [0u8; BLOCK];
        read_exact(&mut block);
        if block.iter().all(|&c| c == 0) {
            exit(0) // the tar's end
        }
        let head = Head::of(&block);
        let long = match head.kind {
            LONG_NAME => Some((&mut name, &mut name_len)),
            LONG_LINK => Some((&mut link, &mut link_len)),
            _ => None,
        };
        if let Some((long, len)) = long {
            // Room for its NUL, which it may lack.
            if head.size >= long.len() as u64 {
                fail(b"stdin", ENAMETOOLONG)
            }
            let size = head.size as usize;
            read_exact(&mut long[..size]);
            read_exact(&mut data[..padding(head.size)]);
            *len = Some(until_nul(&long[..size]).len());
            continue;
        }
        // The name and link, from their entries or the header's fields.
        let fields = [
            (tar::name(&block), &mut name, &mut name_len),
            (tar::link(&block), &mut link, &mut link_len),
        ];
        for (field, buf, len) in fields {
            let n = len.take().unwrap_or_else(|| {
                buf[..field.len()].copy_from_slice(field);
                field.len()
            });
            buf[n] = 0;
        }
        let path = name.as_ptr() as usize;
        let name = cstr(name.as_ptr());
        let is_top = name == b".";
        let (dir_fd, file_as) = *into.get_or_insert_with(|| open_dest(dest, is_top));
        if is_top || matches!(head.kind, CHAR | BLOCK_DEVICE | FIFO) {
            continue;
        }
        let mode = (head.mode & 0o7777) as usize;
        let (mut at, mut path) = (dir_fd, path);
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
                let mut left = head.size;
                while left > 0 {
                    let n = left.min(data.len() as u64) as usize;
                    read_exact(&mut data[..n]);
                    write_or_fail(fd, name, &data[..n]);
                    left -= n as u64;
                }
                read_exact(&mut data[..padding(head.size)]);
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
                syscall!(__NR_unlinkat, at, path, 0);
                let made = if head.kind == SYMLINK {
                    syscall!(__NR_symlinkat, link.as_ptr(), at, path)
                } else {
                    syscall!(__NR_linkat, at, link.as_ptr(), at, path, 0)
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

/// Where a tar goes at `dest`: for a directory's, the directory `dest`,
/// made with its parents if missing; for a file's, `dest`'s directory and
/// its last name (none if `dest` ends in `/`). A directory's fd, and that
/// name.
fn open_dest(dest: &[u8], is_dir: bool) -> (usize, Option<&[u8]>) {
    let (dir, file_as) = match (is_dir, dest.iter().rposition(|&c| c == b'/')) {
        (true, _) => (dest, None),
        (false, Some(cut)) => (&dest[..cut.max(1)], Some(&dest[cut + 1..])), // the root's `/`
        (false, None) => (&b"/"[..], Some(dest)),
    };
    let file_as = file_as.filter(|name| !name.is_empty());
    if dir.len() > PATH_MAX {
        fail(dir, ENAMETOOLONG)
    }
    let mut path = [0u8; PATH_MAX + 1]; // NUL-ended
    path[..dir.len()].copy_from_slice(dir);
    let dir = &path[..dir.len()];
    make_dirs(dir);
    let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
    (check(dir, syscall!(__NR_open, dir.as_ptr(), flags)) as usize, file_as)
}

/// Stdin's next `buf.len()` bytes: a stream cut short fails.
fn read_exact(buf: &mut [u8]) {
    if let Err(e) = read_stdin(buf) {
        fail(b"stdin", e)
    }
}
