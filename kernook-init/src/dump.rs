//! Init's tool mode: `/kernook-init dump [--changed] <path>`, run
//! as a command, writes a POSIX tar of what is under the path to stdout:
//! everything, or with `--changed` only what lacks statx's NODUMP (what
//! the run made or changed), and then each changed directory's names on
//! stderr, for the host's deletions and renames (docs/running.md, "An
//! image of an environment").
//! Entries are named by their paths without the leading `/` (a
//! directory's with a trailing one; the root none); /proc, /dev and /sys
//! are skipped. Each is a ustar header, after a pax header when
//! a name, a link, or a number doesn't fit in it: files, directories,
//! symlinks, devices, fifos, and an inode's later names as hard links;
//! sockets are left out. An error ends the dump, its path and errno on
//! stderr, exit code 1.

use crate::sys::*;
use core::mem::offset_of;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

const BLOCK: usize = 512;
const PATH_MAX: usize = 4096;
/// Room for a header's pax records: a path and a link, and numbers.
const PAX: usize = 2 * PATH_MAX + 256;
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
    /// Stdout's bytes not yet written.
    out: [u8; 1 << 16],
    used: usize,
    links: &'static mut [u8],
    linked: usize,
}

/// `args`: init's after its name.
pub fn tool(args: &[*const u8]) -> ! {
    let mut args = args.iter().map(|&arg| cstr(arg));
    if !matches!(args.next(), Some(b"dump")) {
        usage()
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
        out: [0; 1 << 16],
        used: 0,
        links,
        linked: 0,
    };
    if path.len() > PATH_MAX {
        fail(path, ENAMETOOLONG)
    }
    dump.path[..path.len()].copy_from_slice(path);
    dump.entry(path.len());
    // The archive's end: two blocks of zeros.
    dump.put(&[0; 2 * BLOCK]);
    dump.flush();
    exit(0)
}

fn usage() -> ! {
    write_all(2, b"usage: /kernook-init dump [--changed] <path>\n");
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
    /// its name, apart by spaces); each record NUL-ended (the dump's "The
    /// dump's format").
    fn list(&mut self, end: usize) {
        write_or_fail(2, &self.path[..=end]);
        self.each(end, Dump::name);
    }

    fn name(&mut self, end: usize) {
        let x = self.statx(end);
        let mut digits = [0; 20];
        let nodump = x.stx_attributes & STATX_ATTR_NODUMP as u64 != 0;
        let flag = if nodump { b" d " } else { b" - " };
        let at = self.path[..end].iter().rposition(|&c| c == b'/').unwrap() + 1;
        for part in [decimal(x.stx_ino, &mut digits), flag, &self.path[at..=end]] {
            write_or_fail(2, part);
        }
    }

    /// The tar entry of the file at `path[..end]`, its header and content.
    // Not inlined: its buffers stay off the walk's stack, a frame each level.
    #[inline(never)]
    fn write(&mut self, x: &statx, end: usize) {
        let kind = x.stx_mode as u32 & S_IFMT;
        let start = self.path[..end].iter().take_while(|&&c| c == b'/').count();
        if start == end {
            return; // the root: no entry
        }
        let mut h = Header { block: [0; BLOCK], pax: [0; PAX], len: 0 };
        // A directory's name ends in a `/`, put for now where the path's NUL is.
        let slash = kind == S_IFDIR && self.path[end - 1] != b'/';
        let name_end = if slash { end + 1 } else { end };
        self.path[end] = b'/';
        h.text(0, 100, b"path", &self.path[start..name_end]);
        self.path[end] = 0;
        octal(&mut h.block, 100, 8, (x.stx_mode & 0o7777) as u64);
        h.number(108, 8, b"uid", x.stx_uid as u64);
        h.number(116, 8, b"gid", x.stx_gid as u64);
        h.number(136, 12, b"mtime", x.stx_mtime.tv_sec.max(0) as u64); // before 1970: 1970
        octal(&mut h.block, 329, 8, x.stx_rdev_major as u64);
        octal(&mut h.block, 337, 8, x.stx_rdev_minor as u64);
        let first = if kind == S_IFREG && x.stx_nlink > 1 {
            self.first_name(x.stx_ino, start..end)
        } else {
            None
        };
        let mut target = [0u8; PATH_MAX];
        let (flag, size) = match (kind, first) {
            (_, Some(first)) => {
                h.text(157, 100, b"linkpath", &self.links[first]);
                (b'1', 0)
            }
            (S_IFREG, _) => (b'0', x.stx_size),
            (S_IFLNK, _) => {
                let len = self.at(end, __NR_readlinkat, target.as_mut_ptr() as usize, PATH_MAX);
                h.text(157, 100, b"linkpath", &target[..len as usize]);
                (b'2', 0)
            }
            (S_IFCHR, _) => (b'3', 0),
            (S_IFBLK, _) => (b'4', 0),
            (S_IFDIR, _) => (b'5', 0),
            (S_IFIFO, _) => (b'6', 0),
            _ => return, // a socket
        };
        h.number(124, 12, b"size", size);
        h.block[156] = flag;
        if h.len > 0 {
            let mut pax = [0; BLOCK];
            pax[..14].copy_from_slice(b"././@PaxHeader");
            octal(&mut pax, 100, 8, 0o644);
            octal(&mut pax, 124, 12, h.len as u64);
            pax[156] = b'x';
            self.put(seal(&mut pax));
            self.put(&h.pax[..h.len]);
            self.pad(h.len as u64);
        }
        self.put(seal(&mut h.block));
        if flag == b'0' {
            self.copy(end, size);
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

    /// A file's `size` bytes (zeros for any it lost since its statx),
    /// padded to a block.
    fn copy(&mut self, end: usize, size: u64) {
        // Not blocking: a fifo put in the file's place meanwhile reads as zeros.
        let flags = O_RDONLY | O_NONBLOCK | O_CLOEXEC;
        let fd = self.at(end, __NR_openat, flags as usize, 0) as usize;
        let mut left = size;
        while left > 0 {
            if self.used == self.out.len() {
                self.flush();
            }
            let room = left.min((self.out.len() - self.used) as u64) as usize;
            let at = self.used;
            let got = syscall(__NR_read, [fd, self.out[at..].as_mut_ptr() as usize, room, 0, 0, 0]);
            let got = match self.check(end, got) {
                0 => {
                    self.out[at..at + room].fill(0);
                    room
                }
                got => got as usize,
            };
            self.used += got;
            left -= got as u64;
        }
        close(fd);
        self.pad(size);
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

    /// `got`, unless an error, which ends the dump.
    fn check(&self, end: usize, got: isize) -> isize {
        if got < 0 {
            fail(&self.path[..end], -got as u32)
        }
        got
    }

    fn put(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.used == self.out.len() {
                self.flush();
            }
            let n = bytes.len().min(self.out.len() - self.used);
            self.out[self.used..][..n].copy_from_slice(&bytes[..n]);
            self.used += n;
            bytes = &bytes[n..];
        }
    }

    /// Zeros from `len` bytes to the next block.
    fn pad(&mut self, len: u64) {
        let rest = (BLOCK - (len % BLOCK as u64) as usize) % BLOCK;
        self.put(&[0; BLOCK][..rest]);
    }

    /// The bytes kept, to stdout.
    fn flush(&mut self) {
        write_or_fail(1, &self.out[..self.used]);
        self.used = 0;
    }
}

/// `bytes` to stdout or stderr: a write that fails ends the dump, so no
/// tar or listing is cut short unsaid.
fn write_or_fail(fd: usize, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let n = syscall(__NR_write, [fd, bytes.as_ptr() as usize, bytes.len(), 0, 0, 0]);
        if n <= 0 {
            let name: &[u8] = if fd == 1 { b"stdout" } else { b"stderr" };
            fail(name, n.unsigned_abs() as u32)
        }
        bytes = &bytes[n as usize..];
    }
}

/// An entry's ustar header block, and the pax records for what doesn't
/// fit in it.
struct Header {
    block: [u8; BLOCK],
    pax: [u8; PAX],
    len: usize,
}

impl Header {
    /// `value` in the field at `at` of `width` bytes, cut there, and whole
    /// in a pax record `key` if it was.
    fn text(&mut self, at: usize, width: usize, key: &[u8], value: &[u8]) {
        let n = value.len().min(width);
        self.block[at..at + n].copy_from_slice(&value[..n]);
        if value.len() > width {
            self.record(key, value);
        }
    }

    /// `v` in octal in the field at `at`, or 0 there and `v` in a pax
    /// record `key` if it doesn't fit.
    fn number(&mut self, at: usize, width: usize, key: &[u8], v: u64) {
        if !octal(&mut self.block, at, width, v) {
            octal(&mut self.block, at, width, 0);
            let mut digits = [0; 20];
            self.record(key, decimal(v, &mut digits));
        }
    }

    /// A pax record, "<length> <key>=<value>\n", the length counting its
    /// own digits.
    fn record(&mut self, key: &[u8], value: &[u8]) {
        let base = key.len() + value.len() + 3;
        let mut len = base + digits(base);
        len += digits(len) - digits(base); // the length's digits carried one more
        let mut d = [0; 20];
        for part in [decimal(len as u64, &mut d), b" ", key, b"=", value, b"\n"] {
            self.pax[self.len..][..part.len()].copy_from_slice(part);
            self.len += part.len();
        }
    }
}

/// `v` in octal in the field at `at` of a header block, `width` bytes
/// with its NUL: false, and nothing written, if it doesn't fit.
fn octal(block: &mut [u8; BLOCK], at: usize, width: usize, mut v: u64) -> bool {
    let digits = width - 1;
    if v >> (3 * digits) != 0 {
        return false;
    }
    for c in block[at..at + digits].iter_mut().rev() {
        *c = b'0' + (v & 7) as u8;
        v >>= 3;
    }
    block[at + digits] = 0;
    true
}

/// A header block, with ustar's magic and its checksum: the sum of its
/// bytes, the checksum's own counted as spaces.
fn seal(block: &mut [u8; BLOCK]) -> &[u8] {
    block[257..265].copy_from_slice(b"ustar\x0000");
    block[148..156].fill(b' ');
    let sum = block.iter().map(|&b| b as u64).sum();
    octal(block, 148, 7, sum); // six digits and a NUL, then the space
    block
}

fn digits(n: usize) -> usize {
    n.checked_ilog10().unwrap_or(0) as usize + 1
}

fn decimal(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            return &buf[i..];
        }
    }
}

/// "dump: <path>: errno <e>" on stderr, and the end.
fn fail(path: &[u8], e: u32) -> ! {
    let mut digits = [0; 20];
    for part in [&b"dump: "[..], path, b": errno ", decimal(e as u64, &mut digits), b"\n"] {
        write_all(2, part);
    }
    exit(1)
}
