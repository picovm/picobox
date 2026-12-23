//! PUT receives one file or directory tar on stdin.
//! Only Dockerfile COPY supplies a basename for a directory destination.
//! Directory copies merge contents and keep the destination's metadata.
//! File ownership, mode and mtime apply equally to raw and tar entries.

use crate::dump::{PATH_MAX, check, fail};
use crate::sys::*;
use crate::tar::{self, *};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::control::{FileHeader, MOST_STDIN};

// Read an entire host reply so a child exiting early cannot leave
// prefetched bytes in CONTROL for init's next command.
pub struct Input<'a> {
    buf: &'a mut [u8; MOST_STDIN],
    pending: core::ops::Range<usize>,
}

impl<'a> Input<'a> {
    pub fn new(buf: &'a mut [u8; MOST_STDIN]) -> Self {
        Self { buf, pending: 0..0 }
    }

    fn take(&mut self, most: usize) -> &[u8] {
        if self.pending.is_empty() {
            self.pending = 0..read_control(self.buf).unwrap_or_else(|e| fail(b"stdin", e));
        }
        let start = self.pending.start;
        self.pending.start += most.min(self.pending.len());
        &self.buf[start..self.pending.start]
    }

    fn read_exact(&mut self, mut out: &mut [u8]) {
        while !out.is_empty() {
            let data = self.take(out.len());
            out[..data.len()].copy_from_slice(data);
            out = &mut out[data.len()..];
        }
    }

    /// Like shell redirection. The length catches a stream cut short.
    pub fn write(&mut self, path: &[u8]) -> ! {
        let mut size = [0; 8];
        self.read_exact(&mut size);
        let flags = O_WRONLY | O_NONBLOCK | O_CREAT | O_TRUNC;
        let fd = check(path, syscall!(__NR_open, path.as_ptr(), flags, 0o666)) as usize;
        self.copy(fd, path, u64::from_le_bytes(size));
        exit(0)
    }

    fn copy(&mut self, fd: usize, name: &[u8], len: u64) {
        let mut left = len;
        while left > 0 {
            let data = self.take(left as usize);
            if let Err(e) = write_all(fd, data) {
                fail(name, e)
            }
            left -= data.len() as u64;
        }
    }

    pub fn put(&mut self, dest: &[u8], basename: Option<&[u8]>) -> ! {
        let mut bytes = [0; FileHeader::LEN];
        self.read_exact(&mut bytes);
        let file = FileHeader::decode(bytes);
        let single = file.mode & S_IFMT == S_IFREG;
        if !single && file.mode & S_IFMT != S_IFDIR {
            exit(0)
        }
        let (at, file_as) = open_dest(dest, single, basename);
        let mut name = [0u8; PATH_MAX + 1];
        let mut link = [0u8; PATH_MAX + 1];
        let mut block = [0u8; BLOCK];
        loop {
            let head = if single {
                Head {
                    kind: FILE,
                    mode: file.mode,
                    size: file.size,
                    mtime: file.mtime,
                    uid: file.uid,
                    gid: file.gid,
                }
            } else {
                self.next_entry(&mut name, &mut link, &mut block)
            };
            let name = file_as.unwrap_or_else(|| cstr(name.as_ptr()));
            if !single && (name == b"." || matches!(head.kind, CHAR | BLOCK_DEVICE | FIFO)) {
                continue;
            }
            let mode = (head.mode & 0o7777) as usize;
            let path = name.as_ptr() as usize;
            let mtime = timespec { tv_sec: head.mtime as _, tv_nsec: 0 };
            let times = [mtime, mtime];
            let (uid, gid) = (head.uid as usize, head.gid as usize);
            match head.kind {
                FILE => {
                    // Not a symlink (readlinkat's EINVAL): replaced, not written through.
                    if syscall!(__NR_readlinkat, at, path, block.as_mut_ptr(), 1) < 0 {
                        syscall!(__NR_unlinkat, at, path, 0);
                    }
                    let flags = O_WRONLY | O_NONBLOCK | O_CREAT | O_TRUNC | O_CLOEXEC;
                    let fd = check(name, syscall!(__NR_openat, at, path, flags, mode)) as usize;
                    // Its owner, then its mode whole (past the umask, and the
                    // set-id bits a chown clears).
                    check(name, syscall!(__NR_fchown, fd, uid, gid));
                    check(name, syscall!(__NR_fchmod, fd, mode));
                    self.copy(fd, name, head.size);
                    if !single {
                        self.read_exact(&mut block[..padding(head.size)]);
                    }
                    close(fd);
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
            // A file's or directory's times through a symlink it went through.
            let follow = if matches!(head.kind, DIR | FILE) { 0 } else { AT_SYMLINK_NOFOLLOW };
            check(name, syscall!(__NR_utimensat, at, path, times.as_ptr(), follow));
            if single {
                exit(0);
            }
        }
    }

    fn next_entry(&mut self, name: &mut [u8], link: &mut [u8], block: &mut [u8; BLOCK]) -> Head {
        let (mut name_len, mut link_len) = (None, None);
        loop {
            self.read_exact(block);
            if block.iter().all(|&c| c == 0) {
                exit(0) // the tar's end
            }
            let head = Head::of(block);
            let long = match head.kind {
                LONG_NAME => Some((&mut *name, &mut name_len)),
                LONG_LINK => Some((&mut *link, &mut link_len)),
                _ => None,
            };
            if let Some((long, len)) = long {
                // Room for its NUL, which it may lack.
                if head.size >= long.len() as u64 {
                    fail(b"stdin", ENAMETOOLONG)
                }
                let size = head.size as usize;
                self.read_exact(&mut long[..size]);
                self.read_exact(&mut block[..padding(head.size)]);
                *len = Some(until_nul(&long[..size]).len());
                continue;
            }
            // The name and link, from their entries or the header's fields.
            let fields = [
                (tar::name(block), &mut *name, &mut name_len),
                (tar::link(block), &mut *link, &mut link_len),
            ];
            for (field, buf, len) in fields {
                let n = len.take().unwrap_or_else(|| {
                    buf[..field.len()].copy_from_slice(field);
                    field.len()
                });
                buf[n] = 0;
            }
            return head;
        }
    }
}
/// A directory to write into and an optional replacement basename.
/// Resolve it once before reading the contents.
fn open_dest<'a>(
    dest: &'a [u8],
    single: bool,
    basename: Option<&'a [u8]>,
) -> (usize, Option<&'a [u8]>) {
    let (dir, file_as) = match (single, dest.iter().rposition(|&c| c == b'/')) {
        (false, _) => (dest, None),
        (true, Some(cut)) => (&dest[..cut.max(1)], Some(&dest[cut + 1..])),
        (true, None) => (&b"/"[..], Some(dest)),
    };
    if dir.len() > PATH_MAX {
        fail(dir, ENAMETOOLONG)
    }
    let mut path = [0u8; PATH_MAX + 1]; // NUL-ended
    path[..dir.len()].copy_from_slice(dir);
    let dir = &path[..dir.len()];
    make_dirs(dir);
    let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
    let fd = check(dir, syscall!(__NR_open, dir.as_ptr(), flags)) as usize;
    if let (Some(name), Some(base)) = (file_as, basename) {
        if name.is_empty() {
            return (fd, Some(base));
        }
        let into = syscall!(__NR_openat, fd, name.as_ptr(), flags);
        if into >= 0 {
            return (into as usize, Some(base));
        }
    }
    (fd, file_as)
}
