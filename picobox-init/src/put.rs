//! PUT receives one file's or directory's records on stdin.
//! Only Dockerfile COPY supplies a basename for a directory destination.
//! Directory copies merge contents and keep the destination's metadata.
//! File ownership, mode and mtime apply equally to single files and directory entries.

use crate::dump::{PATH_MAX, check, fail};
use crate::sys::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::control::{MOST_STDIN, Record, record::*};

// Read an entire host reply so a transfer ending early leaves no
// prefetched bytes in CONTROL for init's next command.
pub struct Input<'a> {
    buf: &'a mut [u8; MOST_STDIN],
    pending: core::ops::Range<usize>,
}

impl<'a> Input<'a> {
    pub fn new(buf: &'a mut [u8; MOST_STDIN]) -> Self {
        Self { buf, pending: 0..0 }
    }

    fn take(&mut self, most: usize) -> Result<&[u8], u32> {
        if self.pending.is_empty() {
            match read_control(self.buf) {
                Ok(got) => self.pending = 0..got,
                Err(e) => return fail(b"stdin", e),
            }
        }
        let start = self.pending.start;
        self.pending.start += most.min(self.pending.len());
        Ok(&self.buf[start..self.pending.start])
    }

    fn read_exact(&mut self, mut out: &mut [u8]) -> Result<(), u32> {
        while !out.is_empty() {
            let data = self.take(out.len())?;
            out[..data.len()].copy_from_slice(data);
            out = &mut out[data.len()..];
        }
        Ok(())
    }

    fn copy(&mut self, fd: usize, name: &[u8], len: u64) -> Result<(), u32> {
        let mut left = len;
        while left > 0 {
            let data = self.take(left as usize)?;
            if let Err(e) = write_all(fd, data) {
                return fail(name, e);
            }
            left -= data.len() as u64;
        }
        Ok(())
    }

    /// PUT's records written under `dest`; on an error its diagnostic
    /// sent, and the errno.
    pub fn put(&mut self, dest: &[u8], basename: Option<&[u8]>) -> Result<(), u32> {
        let mut next = Some(self.record()?);
        // A file alone (its record the first) goes to `dest` itself.
        let single = next.is_some_and(|record| record.kind == FILE);
        let (at, file_as) = open_dest(dest, single, basename)?;
        let mut names = [0u8; PATH_MAX + 1];
        let mut link = [0u8; PATH_MAX + 1];
        loop {
            let record = match next.take() {
                Some(record) => record,
                None => self.record()?,
            };
            let (kind, head) = (record.kind, record.file);
            if kind == END {
                return Ok(());
            }
            let path = self.path(&mut names, record.path_len)?;
            let is_device = matches!(kind, CHAR | BLOCK_DEVICE | FIFO);
            if is_device || (kind == DIR && path == b".") {
                continue;
            }
            let name = file_as.unwrap_or(path);
            let mode = (head.mode & 0o7777) as usize;
            let path = name.as_ptr() as usize;
            // A file alone named in errors by its destination.
            let name = if single { dest } else { name };
            let mtime = timespec { tv_sec: head.mtime as _, tv_nsec: 0 };
            let times = [mtime, mtime];
            let (uid, gid) = (head.uid as usize, head.gid as usize);
            match kind {
                FILE => {
                    // Not a symlink (readlinkat's EINVAL): replaced, not written through.
                    if syscall!(__NR_readlinkat, at, path, link.as_mut_ptr(), 1) < 0 {
                        syscall!(__NR_unlinkat, at, path, 0);
                    }
                    let flags = O_WRONLY | O_NONBLOCK | O_CREAT | O_TRUNC | O_CLOEXEC;
                    let fd = check(name, syscall!(__NR_openat, at, path, flags, mode))?;
                    // Its owner, then its mode whole (past the umask, and the
                    // set-id bits a chown clears).
                    check(name, syscall!(__NR_fchown, fd, uid, gid))?;
                    check(name, syscall!(__NR_fchmod, fd, mode))?;
                    self.copy(fd, name, head.size)?;
                    close(fd);
                }
                DIR => {
                    let made = syscall!(__NR_mkdirat, at, path, mode);
                    if made != -(EEXIST as isize) {
                        check(name, made)?;
                    }
                    // A symlink there to a directory is followed, as the
                    // kernel follows it for what goes in: owner, mode and times
                    // are the directory's.
                    check(name, syscall!(__NR_fchownat, at, path, uid, gid, 0))?;
                    check(name, syscall!(__NR_fchmodat, at, path, mode))?;
                }
                SYMLINK | LINK => {
                    let link = self.path(&mut link, head.size as usize)?;
                    syscall!(__NR_unlinkat, at, path, 0);
                    let made = if kind == SYMLINK {
                        syscall!(__NR_symlinkat, link.as_ptr(), at, path)
                    } else {
                        syscall!(__NR_linkat, at, link.as_ptr(), at, path, 0)
                    };
                    check(name, made)?;
                    let owned = syscall!(__NR_fchownat, at, path, uid, gid, AT_SYMLINK_NOFOLLOW);
                    check(name, owned)?;
                }
                _ => return fail(name, EINVAL),
            }
            // A file's or directory's times through a symlink it went through.
            let follow = if matches!(kind, DIR | FILE) { 0 } else { AT_SYMLINK_NOFOLLOW };
            check(name, syscall!(__NR_utimensat, at, path, times.as_ptr(), follow))?;
        }
    }

    fn record(&mut self) -> Result<Record, u32> {
        let mut bytes = [0; Record::LEN];
        self.read_exact(&mut bytes)?;
        Ok(Record::decode(bytes))
    }

    fn path<'b>(&mut self, buf: &'b mut [u8], len: usize) -> Result<&'b [u8], u32> {
        if len >= buf.len() {
            return fail(b"stdin", ENAMETOOLONG);
        }
        self.read_exact(&mut buf[..len])?;
        buf[len] = 0;
        Ok(&buf[..len])
    }
}

/// A directory to write into and an optional replacement basename.
/// Resolve it once before reading the contents.
fn open_dest<'a>(
    dest: &'a [u8],
    single: bool,
    basename: Option<&'a [u8]>,
) -> Result<(usize, Option<&'a [u8]>), u32> {
    let (dir, file_as) = match (single, dest.iter().rposition(|&c| c == b'/')) {
        (false, _) => (dest, None),
        (true, Some(cut)) => (&dest[..cut.max(1)], Some(&dest[cut + 1..])),
        (true, None) => (&b"/"[..], Some(dest)),
    };
    if dir.len() > PATH_MAX {
        return fail(dir, ENAMETOOLONG);
    }
    let mut path = [0u8; PATH_MAX + 1]; // NUL-ended
    path[..dir.len()].copy_from_slice(dir);
    let dir = &path[..dir.len()];
    make_dirs(dir);
    let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
    let fd = check(dir, syscall!(__NR_open, dir.as_ptr(), flags))?;
    if let (Some(name), Some(base)) = (file_as, basename) {
        if name.is_empty() {
            return Ok((fd, Some(base)));
        }
        let into = syscall!(__NR_openat, fd, name.as_ptr(), flags);
        if into >= 0 {
            return Ok((into as usize, Some(base)));
        }
    }
    // A file alone to `dir/`.
    if file_as == Some(b"") {
        return fail(dest, EISDIR);
    }
    Ok((fd, file_as))
}
