//! `/pbox-init get <path>` sends a FileHeader and raw file bytes or a
//! directory tar. `put` consumes the same stream. A file-only request
//! rejects directories before walking them. The path itself, if a
//! symlink, is what it leads to (a COPY --from's source, a download's);
//! symlinks under it stay symlinks. A directory is named `.`, what is in
//! it by its names under it, and its entry comes again after them, for
//! the times what went in changed. /proc, /dev and
//! /sys are skipped, and sockets left out. `changes` writes what
//! the run changed instead, from the kernel's /proc/diff, as a layer: a
//! name gone a whiteout (`.wh.<name>`), names from the root (docs/images.md,
//! "Building layers"). An error ends the tool, its path and errno on
//! stderr, exit code 1.

use crate::sys::*;
use crate::tar::{self, *};
use core::cmp::Ordering;
use core::ffi::CStr;
use core::mem::offset_of;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::control::{HEAD, STDERR, STDOUT, head};
use picobox_abi::diff::{ADDED, CHANGED, DELETED};

pub const PATH_MAX: usize = 4096;
/// Room for the names of files with more than one (`Dump::names`), and
/// for as many `Link`s; mapped as it is used.
const LINKS: usize = 64 << 20;
/// Room for /proc/diff' records, and for their offsets, a record at
/// least 3 bytes (its kind, `/` and a NUL); mapped as it is used.
const RECORDS: usize = 256 << 20;
const RECLEN: usize = offset_of!(linux_dirent64, d_reclen);
const D_NAME: usize = offset_of!(linux_dirent64, d_name);
const D_TYPE: usize = offset_of!(linux_dirent64, d_type);

struct Dump {
    /// The end of `get <path>`'s path in `path`, whose statx follows a
    /// symlink; 0 for `changes`.
    top: usize,
    /// Where an entry's name starts in `path`.
    start: usize,
    /// The entry's path, NUL-ended.
    path: [u8; PATH_MAX + 1],
    out: Out,
    /// The names written of each file with more than one, in the order
    /// written, so a later name is a link to its first; the names
    /// themselves in `names`, its first `named` bytes.
    links: &'static mut [Link],
    linked: usize,
    names: &'static mut [u8],
    named: usize,
}

/// A name written of a file with more than one.
struct Link {
    ino: u64,
    /// Its file's count of names.
    names: u32,
    /// The name's place in `Dump::names`.
    at: u32,
    len: u32,
}

/// `args`: init's after its name.
pub fn tool(args: &[*const u8]) -> ! {
    let mut args = args.iter().map(|&arg| cstr(arg));
    let (command, path, option) = (args.next(), args.next(), args.next());
    match (command, path, option, args.next()) {
        (Some(b"write"), Some(path), None, None) => crate::put::write(path),
        (Some(b"put"), Some(dest), name, None) => crate::put::put(dest, name),
        (Some(b"get"), Some(_), None | Some(b"file"), None)
        | (Some(b"changes"), None, None, None) => {}
        _ => {
            say(&[b"usage: /pbox-init get <path> [file] | write <path> | put <dest> [basename] | changes\n"]);
            exit(2)
        }
    }
    dump(path, option.is_some())
}

// Set only in init's forked reader. Errors deep in a directory walk
// must travel on the same private channel as the file data.
static PRIVATE: AtomicBool = AtomicBool::new(false);

pub fn get(path: &[u8], file_only: bool) -> ! {
    PRIVATE.store(true, Relaxed);
    check(b"/", syscall!(__NR_chdir, c"/".as_ptr()));
    dump(Some(path), file_only)
}

fn dump(path: Option<&[u8]>, file_only: bool) -> ! {
    let mut dump = Dump {
        top: 0,
        start: 1,
        path: [0; PATH_MAX + 1],
        out: Out::new(STDOUT),
        links: &mut [],
        linked: 0,
        names: &mut [],
        named: 0,
    };
    if let Some(path) = path {
        let end = dump.set_path(path);
        dump.top = end;
        let x = dump.statx(end);
        let kind = x.stx_mode as u32 & S_IFMT;
        if file_only && kind != S_IFREG {
            report(&[path, b": not a file\n"]);
            exit(1)
        }
        let file = picobox_abi::control::FileHeader {
            size: x.stx_size,
            mode: x.stx_mode.into(),
            uid: x.stx_uid,
            gid: x.stx_gid,
            mtime: x.stx_mtime.tv_sec.max(0) as u64,
        };
        dump.out.put(&file.encode());
        if kind == S_IFREG {
            dump.copy(end, x.stx_size);
            dump.out.flush();
            exit(0)
        }
        dump.start = if kind != S_IFDIR {
            path.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1)
        } else if path.ends_with(b"/") {
            end
        } else {
            end + 1
        };
        dump.entry(end);
    } else {
        dump.changed();
    }
    zeros(2 * BLOCK, &mut |b| dump.out.put(b));
    dump.out.flush();
    exit(0)
}

/// A fresh mapping of `count` `T`s, zeros, backed as it is used; `name`
/// the error's if there is no room.
fn mapped<T>(count: usize, name: &[u8]) -> &'static mut [T] {
    let flags = MAP_PRIVATE | MAP_ANONYMOUS;
    let bytes = count * size_of::<T>();
    let at = check(name, syscall!(__NR_mmap, 0, bytes, PROT_READ | PROT_WRITE, flags));
    // SAFETY: a fresh mapping, writable, ours alone; the integers this
    // takes are values as zeros.
    unsafe { core::slice::from_raw_parts_mut(at as *mut T, count) }
}

impl Dump {
    /// What the run changed: /proc/diff' records in order of path, a
    /// directory just before what is under it, each a name gone (a `DELETED`
    /// entry), changed in place (its entry), or added (its entry and all
    /// under it, `entry`; what the list has under it is then passed over,
    /// written already). Then the other names of files written that have
    /// more (`other_names`).
    fn changed(&mut self) {
        const PATH: &CStr = c"/proc/diff";
        const CHANGES: &[u8] = PATH.to_bytes();
        let records: &mut [u8] = mapped(RECORDS, CHANGES);
        let fd = check(CHANGES, syscall!(__NR_open, PATH.as_ptr(), O_RDONLY | O_CLOEXEC));
        let mut len = 0;
        loop {
            let room = &mut records[len..];
            if room.is_empty() {
                fail(CHANGES, ENOMEM)
            }
            match check(CHANGES, syscall!(__NR_read, fd, room.as_mut_ptr(), room.len())) {
                0 => break,
                got => len += got as usize,
            }
        }
        close(fd as usize);
        let records = &records[..len];
        let starts: &mut [u32] = mapped(RECORDS / 3, CHANGES);
        let mut count = 0;
        let mut at = 0;
        while at < len {
            starts[count] = at as u32;
            count += 1;
            at += cstr(records[at..].as_ptr()).len() + 1;
        }
        let starts = &mut starts[..count];
        sort(starts, |a, b| order(&records[a as usize..], &records[b as usize..]).is_lt());
        // The last name added, whose entry had all under it.
        let mut added: Option<&[u8]> = None;
        for &at in starts.iter() {
            let record = &records[at as usize..];
            let path = cstr(record[1..].as_ptr());
            let is_written = added.is_some_and(|dir| is_under(path, dir));
            // The root has no entry in a layer.
            if path == b"/" || is_kernels(path) || is_written {
                continue;
            }
            let end = self.set_path(path);
            match record[0] {
                DELETED => self.gone(end),
                ADDED => {
                    added = Some(path);
                    self.entry(end);
                }
                _ => {
                    self.write(end);
                }
            }
        }
        self.other_names();
    }

    /// The entry at `path[..end]`, and what is under it, then the entry
    /// again for a directory (`put` sets its times after what is in it).
    fn entry(&mut self, end: usize) {
        // The kernel's own.
        if matches!(&self.path[..end], b"/proc" | b"/dev" | b"/sys") {
            return;
        }
        let x = self.write(end);
        if x.stx_mode as u32 & S_IFMT == S_IFDIR {
            self.each(end, |dump, child, _, _| dump.entry(child));
            self.write(end);
        }
    }

    /// `path` as the entry's path, NUL-ended: its end.
    fn set_path(&mut self, path: &[u8]) -> usize {
        if path.len() > PATH_MAX {
            fail(path, ENAMETOOLONG)
        }
        self.path[..path.len()].copy_from_slice(path);
        self.path[path.len()] = 0;
        path.len()
    }

    /// `f` on each entry of the directory at `path[..end]`: the path the
    /// entry's, then its inode and type (getdents64's).
    fn each(&mut self, end: usize, f: fn(&mut Dump, usize, u64, u8)) {
        let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
        let fd = self.at(end, __NR_openat, flags as usize, 0) as usize;
        // A name goes after a `/`, but the root's own.
        let at = if self.path[end - 1] == b'/' { end } else { end + 1 };
        let mut records = [0u8; 2048];
        loop {
            let got = syscall!(__NR_getdents64, fd, records.as_mut_ptr(), records.len());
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
                let ino = u64::from_le_bytes(record[..8].try_into().unwrap());
                f(self, child, ino, record[D_TYPE]);
            }
        }
        close(fd);
        self.path[end] = 0;
    }

    /// A whiteout: `path[..end]` is gone from the image.
    fn gone(&mut self, end: usize) {
        if end + 4 > PATH_MAX {
            fail(&self.path[..end], ENAMETOOLONG)
        }
        // `.wh.` before its last name, in place: the next record sets the
        // path anew.
        let cut = self.path[..end].iter().rposition(|&c| c == b'/').unwrap() + 1;
        self.path.copy_within(cut..end, cut + 4);
        self.path[cut..cut + 4].copy_from_slice(b".wh.");
        let head = Head { kind: FILE, ..Head::default() };
        tar::put(&head, &self.path[1..end + 4], b"", &mut |b| self.out.put(b));
    }

    /// The names not yet written of the files written with more than one
    /// (`links`): a file the image names elsewhere too, written in place or
    /// given a new name. One walk of the tree finds them, if a file has any.
    fn other_names(&mut self) {
        let links = &self.links[..self.linked];
        if !links.iter().any(|l| self.names_of(l.ino).count() < l.names as usize) {
            return;
        }
        let end = self.set_path(b"/");
        self.each(end, Dump::other_name);
    }

    /// The name at `path[..end]`, of inode `ino` and type `ty`: written if
    /// it is a name not yet written of a file `links` has; a directory's
    /// names looked at in turn.
    fn other_name(&mut self, end: usize, ino: u64, ty: u8) {
        if is_kernels(&self.path[..end]) {
            return;
        }
        if ty == DT_DIR as u8 {
            return self.each(end, Dump::other_name);
        }
        if ty != DT_REG as u8 {
            return;
        }
        let name = &self.path[1..end];
        let is_linked = self.names_of(ino).next().is_some();
        if is_linked && !self.names_of(ino).any(|n| self.names[n] == *name) {
            self.write(end);
        }
    }

    /// The entry of the file at `path[..end]`: its header (and its name's
    /// and link's entries, if long), its data; its statx.
    // Not inlined: its buffers stay off the walk's stack, a frame each level.
    #[inline(never)]
    #[optimize(size)]
    fn write(&mut self, end: usize) -> statx {
        let x = self.statx(end);
        let kind = x.stx_mode as u32 & S_IFMT;
        let start = self.start;
        let first =
            if kind == S_IFREG && x.stx_nlink > 1 { self.first_name(&x, start..end) } else { None };
        let name: &[u8] =
            if end == self.top && kind == S_IFDIR { b"." } else { &self.path[start..end] };
        let mut target = [0u8; PATH_MAX];
        let (kind, link): (u8, &[u8]) = match (kind, first) {
            (_, Some(first)) => (LINK, &self.names[first]),
            (S_IFREG, _) => (FILE, &[]),
            (S_IFLNK, _) => {
                let len = self.at(end, __NR_readlinkat, target.as_mut_ptr() as usize, PATH_MAX);
                (SYMLINK, &target[..len as usize])
            }
            (S_IFDIR, _) => (DIR, &[]),
            (S_IFCHR, _) => (CHAR, &[]),
            (S_IFBLK, _) => (BLOCK_DEVICE, &[]),
            (S_IFIFO, _) => (FIFO, &[]),
            _ => return x, // a socket
        };
        let head = Head {
            kind,
            mode: x.stx_mode as u32 & 0o7777,
            uid: x.stx_uid,
            gid: x.stx_gid,
            mtime: x.stx_mtime.tv_sec.max(0) as u64,
            size: if kind == FILE { x.stx_size } else { 0 },
        };
        tar::put(&head, name, link, &mut |b| self.out.put(b));
        if kind == FILE {
            self.copy(end, head.size);
            zeros(padding(head.size), &mut |b| self.out.put(b));
        }
        x
    }

    /// Where the names written of inode `ino` are in `names`.
    fn names_of(&self, ino: u64) -> impl Iterator<Item = Range<usize>> + '_ {
        let of = self.links[..self.linked].iter().filter(move |l| l.ino == ino);
        of.map(|l| l.at as usize..(l.at + l.len) as usize)
    }

    /// The first name written of `x`'s file, if `path[name]` is a later
    /// one; `path[name]` kept in `links` either way.
    fn first_name(&mut self, x: &statx, name: Range<usize>) -> Option<Range<usize>> {
        if self.links.is_empty() {
            self.links = mapped(LINKS, &self.path[name.clone()]);
            self.names = mapped(LINKS, &self.path[name.clone()]);
        }
        let first = self.names_of(x.stx_ino).next();
        let (at, len) = (self.named, name.len());
        if at + len > LINKS {
            fail(&self.path[name], ENOMEM)
        }
        self.names[at..at + len].copy_from_slice(&self.path[name]);
        self.named = at + len;
        let link = Link { ino: x.stx_ino, names: x.stx_nlink, at: at as u32, len: len as u32 };
        self.links[self.linked] = link;
        self.linked += 1;
        first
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
            let got = match self.check(end, syscall!(__NR_read, fd, into, room)) {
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
        let path = self.path.as_ptr();
        let flags = if end == self.top { 0 } else { AT_SYMLINK_NOFOLLOW };
        let got = syscall!(__NR_statx, AT_FDCWD, path, flags, STATX_BASIC_STATS, &raw mut x);
        self.check(end, got);
        x
    }

    /// A syscall `nr` on `path[..end]` from the working directory (openat's
    /// or readlinkat's), its two arguments after the path.
    fn at(&self, end: usize, nr: u32, a: usize, b: usize) -> isize {
        let path = self.path.as_ptr() as usize;
        self.check(end, syscall!(nr, AT_FDCWD, path, a, b))
    }

    fn check(&self, end: usize, got: isize) -> isize {
        check(&self.path[..end], got)
    }
}

/// Whether absolute `path` is /proc, /dev or /sys, or under one: the
/// kernel's own.
fn is_kernels(path: &[u8]) -> bool {
    let top = path[1..].split(|&c| c == b'/').next();
    matches!(top, Some(b"proc" | b"dev" | b"sys"))
}

/// Whether `path` is `dir` or under it.
fn is_under(path: &[u8], dir: &[u8]) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| matches!(rest.first(), None | Some(b'/')))
}

/// Two of /proc/diff' records (each from its kind byte to the end of
/// the records) in the order `changed` writes them: by path, a `/` before
/// any other byte, so what is under a directory comes just after it; at
/// one path, `DELETED` (an image name's whiteout), then `ADDED` (what replaced
/// it), then `CHANGED`.
fn order(a: &[u8], b: &[u8]) -> Ordering {
    let byte = |c: u8| if c == b'/' { 0 } else { c as u16 + 1 };
    let path = |r: &[u8]| cstr(r[1..].as_ptr()).iter().map(|&c| byte(c));
    let kind = |r: &[u8]| [DELETED, ADDED, CHANGED].iter().position(|&k| k == r[0]);
    path(a).cmp(path(b)).then(kind(a).cmp(&kind(b)))
}

/// `items` in order by `less`: a heapsort, as core's sort takes init past
/// its room (picobox-oci's `INIT_ROOM`).
fn sort(items: &mut [u32], less: impl Fn(u32, u32) -> bool) {
    let sift = |items: &mut [u32], mut root: usize, end: usize| {
        loop {
            let mut child = 2 * root + 1;
            if child >= end {
                return;
            }
            if child + 1 < end && less(items[child], items[child + 1]) {
                child += 1;
            }
            if !less(items[root], items[child]) {
                return;
            }
            items.swap(root, child);
            root = child;
        }
    };
    let n = items.len();
    for root in (0..n / 2).rev() {
        sift(items, root, n);
    }
    for end in (1..n).rev() {
        items.swap(0, end);
        sift(items, 0, end);
    }
}

/// A single CONTROL frame, or plain bytes when invoked as a command.
struct Out {
    kind: u8,
    bytes: [u8; 1 << 16],
    used: usize,
}

impl Out {
    fn new(kind: u8) -> Self {
        Self { kind, bytes: [0; 1 << 16], used: HEAD }
    }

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
        if PRIVATE.load(Relaxed) {
            self.bytes[..HEAD].copy_from_slice(&head(self.kind, self.used - HEAD));
            if write_all(CONTROL, &self.bytes[..self.used]).is_err() {
                exit(1)
            }
        } else {
            write_or_fail(1, b"stdout", &self.bytes[HEAD..self.used]);
        }
        self.used = HEAD;
    }
}

/// `bytes` to `fd` (`name`): a write that fails ends the tool, so no
/// stream is cut short unsaid.
pub fn write_or_fail(fd: usize, name: &[u8], bytes: &[u8]) {
    if let Err(e) = write_all(fd, bytes) {
        fail(name, e)
    }
}

fn report(parts: &[&[u8]]) {
    if !PRIVATE.load(Relaxed) {
        return say(parts);
    }
    let mut err = Out::new(STDERR);
    for part in parts {
        err.put(part);
    }
    err.flush();
}

pub fn fail(path: &[u8], e: u32) -> ! {
    let mut digits = [0; 20];
    report(&[b"/pbox-init: ", path, b": errno ", decimal(e as u64, &mut digits), b"\n"]);
    exit(1)
}

/// `got`, unless an error, which ends the tool, `name` its path.
pub fn check(name: &[u8], got: isize) -> isize {
    if got < 0 {
        fail(name, -got as u32)
    }
    got
}
