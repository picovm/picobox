//! `/pbox-init dump [--changed] <path>` writes what is under the path to
//! stdout as the file stream (`picobox_init::Head`); `load` (load.rs) reads
//! one. With `--changed`, only what lacks statx's NODUMP (what the run made
//! or changed), then each changed directory's names on stderr, for the
//! host's deletions and renames (docs/running.md, "Files in and out").
//! /proc, /dev and /sys are skipped, and sockets left out. `cat <path>`
//! writes one file's bytes, read to its end. An error ends the tool, its
//! path and errno on stderr, exit code 1.

use crate::sys::*;
use core::mem::offset_of;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_init::*;

pub const PATH_MAX: usize = 4096;
/// Room for the first names of inodes with more than one, each its inode
/// (8 bytes), its name's length (2) and its name; mapped as it is used.
const LINKS: usize = 64 << 20;
const RECLEN: usize = offset_of!(linux_dirent64, d_reclen);
const D_NAME: usize = offset_of!(linux_dirent64, d_name);

struct Dump {
    /// `--changed`: only the entries without NODUMP.
    only_changed: bool,
    /// The entry's path, NUL-ended.
    path: [u8; PATH_MAX + 1],
    out: Out,
    links: &'static mut [u8],
    linked: usize,
}

/// `args`: init's after its name.
pub fn tool(args: &[*const u8]) -> ! {
    let mut args = args.iter().map(|&arg| cstr(arg));
    match args.next() {
        Some(b"dump") => {}
        Some(b"load") => crate::load::load(args),
        Some(b"cat") => cat(args),
        _ => usage(),
    }
    let mut path = args.next();
    let changed = matches!(path, Some(b"--changed"));
    if changed {
        path = args.next();
    }
    let (Some(path), None) = (path, args.next()) else { usage() };
    let flags = MAP_PRIVATE | MAP_ANONYMOUS;
    let links =
        syscall(__NR_mmap, [0, LINKS, (PROT_READ | PROT_WRITE) as usize, flags as usize, 0, 0]);
    if links < 0 {
        fail(path, -links as u32)
    }
    // SAFETY: a fresh mapping of LINKS bytes, writable, ours alone.
    let links = unsafe { core::slice::from_raw_parts_mut(links as *mut u8, LINKS) };
    let mut dump = Dump {
        only_changed: changed,
        path: [0; PATH_MAX + 1],
        out: Out { bytes: [0; 1 << 16], used: 0 },
        links,
        linked: 0,
    };
    if path.len() > PATH_MAX {
        fail(path, ENAMETOOLONG)
    }
    dump.path[..path.len()].copy_from_slice(path);
    dump.entry(path.len());
    dump.out.put(&[END; ENTRY]);
    dump.out.flush();
    exit(0)
}

pub fn usage() -> ! {
    let _ = write_all(2, b"usage: /pbox-init dump [--changed] <path> | load <dir> | cat <path>\n");
    exit(2)
}

impl Dump {
    /// The entry at `path[..end]`, and what is under it.
    fn entry(&mut self, end: usize) {
        // The kernel's own.
        if matches!(&self.path[..end], b"/proc" | b"/dev" | b"/sys") {
            return;
        }
        let x = self.statx(end);
        let changed = x.stx_attributes & STATX_ATTR_NODUMP as u64 == 0;
        if changed || !self.only_changed {
            self.write(&x, end);
        }
        if x.stx_mode as u32 & S_IFMT == S_IFDIR {
            if changed && self.only_changed {
                self.list(end);
            }
            self.each(end, Dump::entry);
        }
    }

    /// `f` on each entry of the directory at `path[..end]`, the path the
    /// entry's.
    fn each(&mut self, end: usize, f: fn(&mut Dump, usize)) {
        let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
        let fd = self.at(end, __NR_openat, flags as usize, 0) as usize;
        // A name goes after a `/`, but the root's own.
        let at = if self.path[end - 1] == b'/' { end } else { end + 1 };
        let mut records = [0u8; 2048];
        loop {
            let got = syscall(
                __NR_getdents64,
                [fd, records.as_mut_ptr() as usize, records.len(), 0, 0, 0],
            );
            let got = self.check(end, got) as usize;
            if got == 0 {
                break;
            }
            let mut i = 0;
            while i < got {
                let record = &records[i..got];
                i += u16::from_le_bytes([record[RECLEN], record[RECLEN + 1]]) as usize;
                let name = cstr(record[D_NAME..].as_ptr());
                if matches!(name, b"." | b"..") {
                    continue;
                }
                let child = at + name.len();
                if child > PATH_MAX {
                    fail(&self.path[..end], ENAMETOOLONG)
                }
                self.path[end] = b'/';
                self.path[at..child].copy_from_slice(name);
                self.path[child] = 0;
                f(self, child);
            }
        }
        close(fd);
        self.path[end] = 0;
    }

    /// A changed directory's names on stderr: its path, then a record an
    /// entry (its inode in decimal, `d` if it has NODUMP or else `-`, and
    /// its name, apart by spaces); each record NUL-ended.
    fn list(&mut self, end: usize) {
        write_or_fail(2, b"stderr", &self.path[..=end]);
        self.each(end, Dump::name);
    }

    fn name(&mut self, end: usize) {
        let x = self.statx(end);
        let mut digits = [0; 20];
        let nodump = x.stx_attributes & STATX_ATTR_NODUMP as u64 != 0;
        let flag = if nodump { b" d " } else { b" - " };
        let at = self.path[..end].iter().rposition(|&c| c == b'/').unwrap() + 1;
        for part in [decimal(x.stx_ino, &mut digits), flag, &self.path[at..=end]] {
            write_or_fail(2, b"stderr", part);
        }
    }

    /// The entry of the file at `path[..end]`: its head, its path, its data.
    // Not inlined: its buffer stays off the walk's stack, a frame each level.
    #[inline(never)]
    fn write(&mut self, x: &statx, end: usize) {
        let kind = x.stx_mode as u32 & S_IFMT;
        let start = self.path[..end].iter().take_while(|&&c| c == b'/').count();
        if start == end {
            return; // the root: no entry
        }
        let first = if kind == S_IFREG && x.stx_nlink > 1 {
            self.first_name(x.stx_ino, start..end)
        } else {
            None
        };
        let mut target = [0u8; PATH_MAX];
        let (kind, data): (u8, &[u8]) = match (kind, first) {
            (_, Some(first)) => (LINK, &self.links[first]),
            (S_IFREG, _) => (FILE, &[]),
            (S_IFLNK, _) => {
                let len = self.at(end, __NR_readlinkat, target.as_mut_ptr() as usize, PATH_MAX);
                (SYMLINK, &target[..len as usize])
            }
            (S_IFDIR, _) => (DIR, &[]),
            (S_IFCHR | S_IFBLK | S_IFIFO, _) => (OTHER, &[]),
            _ => return, // a socket
        };
        let len = if kind == FILE { x.stx_size } else { data.len() as u64 };
        let head = Head {
            kind,
            mode: x.stx_mode as u32 & 0o7777,
            uid: x.stx_uid,
            gid: x.stx_gid,
            mtime: x.stx_mtime.tv_sec.max(0) as u64,
            path_len: (end - start) as u32,
            len,
        };
        self.out.put(&head.bytes());
        self.out.put(&self.path[start..end]);
        self.out.put(data);
        if kind == FILE {
            self.copy(end, len);
        }
    }

    /// An inode's first name, if `path[name]` is a later one; else `None`,
    /// the name now its first.
    fn first_name(&mut self, ino: u64, name: Range<usize>) -> Option<Range<usize>> {
        let mut i = 0;
        while i < self.linked {
            let len = u16::from_le_bytes([self.links[i + 8], self.links[i + 9]]) as usize;
            let at = i + 10;
            if u64::from_le_bytes(self.links[i..i + 8].try_into().unwrap()) == ino {
                return Some(at..at + len);
            }
            i = at + len;
        }
        let len = name.len();
        if i + 10 + len > LINKS {
            fail(&self.path[name], ENOMEM)
        }
        self.links[i..i + 8].copy_from_slice(&ino.to_le_bytes());
        self.links[i + 8..i + 10].copy_from_slice(&(len as u16).to_le_bytes());
        self.links[i + 10..i + 10 + len].copy_from_slice(&self.path[name]);
        self.linked = i + 10 + len;
        None
    }

    /// A file's `size` bytes (zeros for any it lost since its statx).
    fn copy(&mut self, end: usize, size: u64) {
        // Not blocking: a fifo put in the file's place meanwhile reads as zeros.
        let flags = O_RDONLY | O_NONBLOCK | O_CLOEXEC;
        let fd = self.at(end, __NR_openat, flags as usize, 0) as usize;
        let mut left = size;
        while left > 0 {
            let out = &mut self.out;
            if out.used == out.bytes.len() {
                out.flush();
            }
            let room = left.min((out.bytes.len() - out.used) as u64) as usize;
            let at = out.used;
            let into = out.bytes[at..].as_mut_ptr() as usize;
            let got = match self.check(end, syscall(__NR_read, [fd, into, room, 0, 0, 0])) {
                0 => {
                    self.out.bytes[at..at + room].fill(0);
                    room
                }
                got => got as usize,
            };
            self.out.used += got;
            left -= got as u64;
        }
        close(fd);
    }

    fn statx(&self, end: usize) -> statx {
        // SAFETY: a C struct of integers: all zeros is a value.
        let mut x: statx = unsafe { core::mem::zeroed() };
        let path = self.path.as_ptr() as usize;
        let flags = AT_SYMLINK_NOFOLLOW as usize;
        let mask = STATX_BASIC_STATS as usize;
        let got =
            syscall(__NR_statx, [AT_FDCWD as usize, path, flags, mask, &raw mut x as usize, 0]);
        self.check(end, got);
        x
    }

    /// A syscall `nr` on `path[..end]` from the working directory (openat's
    /// or readlinkat's), its two arguments after the path.
    fn at(&self, end: usize, nr: u32, a: usize, b: usize) -> isize {
        let path = self.path.as_ptr() as usize;
        self.check(end, syscall(nr, [AT_FDCWD as usize, path, a, b, 0, 0]))
    }

    fn check(&self, end: usize, got: isize) -> isize {
        check(&self.path[..end], got)
    }
}

/// Stdout's bytes not yet written.
struct Out {
    bytes: [u8; 1 << 16],
    used: usize,
}

impl Out {
    fn put(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.used == self.bytes.len() {
                self.flush();
            }
            let n = bytes.len().min(self.bytes.len() - self.used);
            self.bytes[self.used..][..n].copy_from_slice(&bytes[..n]);
            self.used += n;
            bytes = &bytes[n..];
        }
    }

    fn flush(&mut self) {
        write_or_fail(1, b"stdout", &self.bytes[..self.used]);
        self.used = 0;
    }
}

/// `cat <path>`: the file's bytes to stdout, read to its end (a /proc
/// file's too, whose size says 0), a symlink followed as open follows it.
fn cat<'a>(mut args: impl Iterator<Item = &'a [u8]>) -> ! {
    let (Some(path), None) = (args.next(), args.next()) else { usage() };
    let flags = (O_RDONLY | O_CLOEXEC) as usize;
    let fd = check(path, syscall(__NR_open, [path.as_ptr() as usize, flags, 0, 0, 0, 0]));
    let mut data = [0u8; 1 << 16];
    loop {
        let read = [fd as usize, data.as_mut_ptr() as usize, data.len(), 0, 0, 0];
        let got = check(path, syscall(__NR_read, read)) as usize;
        if got == 0 {
            exit(0)
        }
        write_or_fail(1, b"stdout", &data[..got]);
    }
}

/// `bytes` to `fd` (`name`): a write that fails ends the tool, so no
/// stream or listing is cut short unsaid.
pub fn write_or_fail(fd: usize, name: &[u8], bytes: &[u8]) {
    if let Err(e) = write_all(fd, bytes) {
        fail(name, e)
    }
}

/// "/pbox-init: <path>: errno <e>" on stderr, and the end.
pub fn fail(path: &[u8], e: u32) -> ! {
    let mut digits = [0; 20];
    for part in [&b"/pbox-init: "[..], path, b": errno ", decimal(e as u64, &mut digits), b"\n"] {
        let _ = write_all(2, part);
    }
    exit(1)
}

/// `got`, unless an error, which ends the tool, `name` its path.
pub fn check(name: &[u8], got: isize) -> isize {
    if got < 0 {
        fail(name, -got as u32)
    }
    got
}
