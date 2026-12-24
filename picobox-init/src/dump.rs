//! GET sends records (`Record`) to an END, as `put` takes them: a file
//! alone one, its name empty. The path itself, if a symlink, is what it
//! leads to (a COPY --from's source, a download's); symlinks under it
//! stay symlinks. A directory is named `.`, what is in
//! it by its names under it, and its entry comes again after them, for
//! the times what went in changed. /proc, /dev and
//! /sys are skipped, and sockets left out. A GET with no path writes what
//! the run changed instead, from the kernel's /proc/diff, as a layer: a
//! name gone a REMOVE record, names from the root (docs/images.md,
//! "Building layers"). An error ends the transfer, its errno and path on
//! the private diagnostic stream, exit code 1.

use crate::sys::*;
use core::cmp::Ordering;
use core::ffi::CStr;
use core::mem::offset_of;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::control::{FileHeader, Record, STDERR, STDOUT, record::*};
use picobox_abi::diff::{ADDED, CHANGED, DELETED};

pub const PATH_MAX: usize = 4096;
/// Room for the names of files with more than one (`Dump::names`), and
/// for as many `Link`s.
const LINKS: usize = 64 << 20;
/// Room for /proc/diff' records, and for their offsets, a record at
/// least 3 bytes (its kind, `/` and a NUL).
const RECORDS: usize = 256 << 20;
const RECLEN: usize = offset_of!(linux_dirent64, d_reclen);
const D_NAME: usize = offset_of!(linux_dirent64, d_name);
const D_TYPE: usize = offset_of!(linux_dirent64, d_type);

/// GET's tables, in init's .bss, backed as they are used; what a GET
/// touched dropped after it (whole pages: madvise's).
#[repr(align(4096))]
pub struct Tables {
    records: [u8; RECORDS],
    starts: [u32; RECORDS / 3],
    links: [Link; LINKS],
    names: [u8; LINKS],
}

struct Dump<'a> {
    /// The end of `get <path>`'s path in `path`, whose statx follows a
    /// symlink; 0 for a layer.
    top: usize,
    /// Where an entry's name starts in `path`.
    start: usize,
    /// The entry's path, NUL-ended.
    path: [u8; PATH_MAX + 1],
    out: Out<'a>,
    /// The names written of each file with more than one, in the order
    /// written, so a later name is a link to its first; the names
    /// themselves in `names`, its first `named` bytes.
    links: &'a mut [Link],
    linked: usize,
    names: &'a mut [u8],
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

/// GET's records sent, `reply` the buffer of each write to CONTROL; on
/// an error its diagnostic sent, and the errno.
pub fn get(source: Option<&[u8]>, reply: &mut [u8], tables: &mut Tables) -> Result<(), u32> {
    let mut dump = Dump {
        top: 0,
        start: 1,
        path: [0; PATH_MAX + 1],
        out: Out::new(STDOUT, reply),
        links: &mut tables.links,
        linked: 0,
        names: &mut tables.names,
        named: 0,
    };
    let done = match source {
        Some(path) => dump.top(path),
        None => dump.changed(&mut tables.records, &mut tables.starts),
    };
    if done.is_ok() {
        dump.out.put(&Record::default().encode());
        dump.out.flush();
    }
    // Zeros again on their next touch.
    let touched = size_of_val(tables);
    syscall!(__NR_madvise, &raw mut *tables, touched, MADV_DONTNEED);
    done
}

impl Dump<'_> {
    /// `get <path>`: the entry at `path`, and what is under it.
    fn top(&mut self, path: &[u8]) -> Result<(), u32> {
        let end = self.set_path(path)?;
        self.top = end;
        let kind = self.statx(end)?.stx_mode as u32 & S_IFMT;
        // A file alone is named by nothing; anything else not a directory,
        // by its own name.
        self.start = if kind == S_IFREG {
            end
        } else if kind != S_IFDIR {
            path.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1)
        } else if path.ends_with(b"/") {
            end
        } else {
            end + 1
        };
        self.entry(end)
    }

    /// What the run changed: /proc/diff' records in order of path, a
    /// directory just before what is under it, each a name gone (a `DELETED`
    /// entry), changed in place (its entry), or added (its entry and all
    /// under it, `entry`; what the list has under it is then passed over,
    /// written already). Then the other names of files written that have
    /// more (`other_names`).
    fn changed(&mut self, records: &mut [u8], starts: &mut [u32]) -> Result<(), u32> {
        const PATH: &CStr = c"/proc/diff";
        const CHANGES: &[u8] = PATH.to_bytes();
        let fd = check(CHANGES, syscall!(__NR_open, PATH.as_ptr(), O_RDONLY | O_CLOEXEC))?;
        let mut len = 0;
        loop {
            let room = &mut records[len..];
            if room.is_empty() {
                return fail(CHANGES, ENOMEM);
            }
            match check(CHANGES, syscall!(__NR_read, fd, room.as_mut_ptr(), room.len()))? {
                0 => break,
                got => len += got,
            }
        }
        close(fd);
        let records = &records[..len];
        let mut count = 0;
        let mut at = 0;
        while at < len {
            starts[count] = at as u32;
            count += 1;
            at += cstr(records[at..].as_ptr()).len() + 1;
        }
        let starts = &mut starts[..count];
        starts.sort_unstable_by(|&a, &b| order(&records[a as usize..], &records[b as usize..]));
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
            let end = self.set_path(path)?;
            match record[0] {
                DELETED => self.out.record(REMOVE, &self.path[1..end], FileHeader::default()),
                ADDED => {
                    added = Some(path);
                    self.entry(end)?;
                }
                _ => {
                    self.write(end)?;
                }
            }
        }
        self.other_names()
    }

    /// The entry at `path[..end]`, and what is under it, then the entry
    /// again for a directory (`put` sets its times after what is in it).
    fn entry(&mut self, end: usize) -> Result<(), u32> {
        // The kernel's own.
        if matches!(&self.path[..end], b"/proc" | b"/dev" | b"/sys") {
            return Ok(());
        }
        let x = self.write(end)?;
        if x.stx_mode as u32 & S_IFMT == S_IFDIR {
            self.each(end, |dump, child, _, _| dump.entry(child))?;
            self.write(end)?;
        }
        Ok(())
    }

    /// `path` as the entry's path, NUL-ended: its end.
    fn set_path(&mut self, path: &[u8]) -> Result<usize, u32> {
        if path.len() > PATH_MAX {
            return fail(path, ENAMETOOLONG);
        }
        self.path[..path.len()].copy_from_slice(path);
        self.path[path.len()] = 0;
        Ok(path.len())
    }

    /// `f` on each entry of the directory at `path[..end]`: the path the
    /// entry's, then its inode and type (getdents64's).
    fn each(
        &mut self,
        end: usize,
        f: fn(&mut Self, usize, u64, u8) -> Result<(), u32>,
    ) -> Result<(), u32> {
        let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;
        let fd = self.at(end, __NR_openat, flags as usize, 0)?;
        // A name goes after a `/`, but the root's own.
        let at = if self.path[end - 1] == b'/' { end } else { end + 1 };
        let mut records = [0u8; 2048];
        loop {
            let got = syscall!(__NR_getdents64, fd, records.as_mut_ptr(), records.len());
            let got = self.check(end, got)?;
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
                    return fail(&self.path[..end], ENAMETOOLONG);
                }
                self.path[end] = b'/';
                self.path[at..child].copy_from_slice(name);
                self.path[child] = 0;
                let ino = u64::from_le_bytes(record[..8].try_into().unwrap());
                f(self, child, ino, record[D_TYPE])?;
            }
        }
        close(fd);
        self.path[end] = 0;
        Ok(())
    }

    /// The names not yet written of the files written with more than one
    /// (`links`): a file the image names elsewhere too, written in place or
    /// given a new name. One walk of the tree finds them, if a file has any.
    fn other_names(&mut self) -> Result<(), u32> {
        let links = &self.links[..self.linked];
        if !links.iter().any(|l| self.names_of(l.ino).count() < l.names as usize) {
            return Ok(());
        }
        let end = self.set_path(b"/")?;
        self.each(end, Self::other_name)
    }

    /// The name at `path[..end]`, of inode `ino` and type `ty`: written if
    /// it is a name not yet written of a file `links` has; a directory's
    /// names looked at in turn.
    fn other_name(&mut self, end: usize, ino: u64, ty: u8) -> Result<(), u32> {
        if is_kernels(&self.path[..end]) {
            return Ok(());
        }
        if ty == DT_DIR as u8 {
            return self.each(end, Self::other_name);
        }
        if ty != DT_REG as u8 {
            return Ok(());
        }
        let name = &self.path[1..end];
        let is_linked = self.names_of(ino).next().is_some();
        if is_linked && !self.names_of(ino).any(|n| self.names[n] == *name) {
            self.write(end)?;
        }
        Ok(())
    }

    /// The entry of the file at `path[..end]`: its header, path and data. Returns its statx.
    // Not inlined: its buffers stay off the walk's stack, a frame each level.
    #[inline(never)]
    fn write(&mut self, end: usize) -> Result<statx, u32> {
        let x = self.statx(end)?;
        let kind = x.stx_mode as u32 & S_IFMT;
        let start = self.start;
        let first = if kind == S_IFREG && x.stx_nlink > 1 {
            self.first_name(&x, start..end)?
        } else {
            None
        };
        let name: &[u8] =
            if end == self.top && kind == S_IFDIR { b"." } else { &self.path[start..end] };
        let mut target = [0u8; PATH_MAX];
        let (kind, link): (u8, &[u8]) = match (kind, first) {
            (_, Some(first)) => (LINK, &self.names[first]),
            (S_IFREG, _) => (FILE, &[]),
            (S_IFLNK, _) => {
                let len = self.at(end, __NR_readlinkat, target.as_mut_ptr() as usize, PATH_MAX)?;
                (SYMLINK, &target[..len])
            }
            (S_IFDIR, _) => (DIR, &[]),
            (S_IFCHR, _) => (CHAR, &[]),
            (S_IFBLK, _) => (BLOCK_DEVICE, &[]),
            (S_IFIFO, _) => (FIFO, &[]),
            _ => return Ok(x), // a socket
        };
        let mut file = metadata(&x);
        if kind != FILE {
            file.size = link.len() as u64;
        }
        self.out.record(kind, name, file);
        if kind == FILE {
            self.copy(end, x.stx_size)?;
        } else {
            self.out.put(link);
        }
        Ok(x)
    }

    /// Where the names written of inode `ino` are in `names`.
    fn names_of(&self, ino: u64) -> impl Iterator<Item = Range<usize>> + '_ {
        let of = self.links[..self.linked].iter().filter(move |l| l.ino == ino);
        of.map(|l| l.at as usize..(l.at + l.len) as usize)
    }

    /// The first name written of `x`'s file, if `path[name]` is a later
    /// one; `path[name]` kept in `links` either way.
    fn first_name(&mut self, x: &statx, name: Range<usize>) -> Result<Option<Range<usize>>, u32> {
        let first = self.names_of(x.stx_ino).next();
        let (at, len) = (self.named, name.len());
        if at + len > LINKS {
            return fail(&self.path[name], ENOMEM);
        }
        self.names[at..at + len].copy_from_slice(&self.path[name]);
        self.named = at + len;
        let link = Link { ino: x.stx_ino, names: x.stx_nlink, at: at as u32, len: len as u32 };
        self.links[self.linked] = link;
        self.linked += 1;
        Ok(first)
    }

    /// A file's `size` bytes (zeros for any it lost since its statx).
    fn copy(&mut self, end: usize, size: u64) -> Result<(), u32> {
        // Not blocking: a fifo put in the file's place meanwhile reads as zeros.
        let flags = O_RDONLY | O_NONBLOCK | O_CLOEXEC;
        let fd = self.at(end, __NR_openat, flags as usize, 0)?;
        let mut left = size;
        while left > 0 {
            let out = &mut self.out;
            if out.used == out.bytes.len() {
                out.flush();
            }
            let room = left.min((out.bytes.len() - out.used) as u64) as usize;
            let at = out.used;
            let into = out.bytes[at..].as_mut_ptr() as usize;
            let got = match self.check(end, syscall!(__NR_read, fd, into, room))? {
                0 => {
                    self.out.bytes[at..at + room].fill(0);
                    room
                }
                got => got,
            };
            self.out.used += got;
            left -= got as u64;
        }
        close(fd);
        Ok(())
    }

    fn statx(&self, end: usize) -> Result<statx, u32> {
        // SAFETY: a C struct of integers: all zeros is a value.
        let mut x: statx = unsafe { core::mem::zeroed() };
        let path = self.path.as_ptr();
        let flags = if end == self.top { 0 } else { AT_SYMLINK_NOFOLLOW };
        let got = syscall!(__NR_statx, AT_FDCWD, path, flags, STATX_BASIC_STATS, &raw mut x);
        self.check(end, got)?;
        Ok(x)
    }

    /// A syscall `nr` on `path[..end]` from the working directory (openat's
    /// or readlinkat's), its two arguments after the path.
    fn at(&self, end: usize, nr: u32, a: usize, b: usize) -> Result<usize, u32> {
        let path = self.path.as_ptr() as usize;
        self.check(end, syscall!(nr, AT_FDCWD, path, a, b))
    }

    fn check(&self, end: usize, got: isize) -> Result<usize, u32> {
        check(&self.path[..end], got)
    }
}

fn metadata(x: &statx) -> FileHeader {
    FileHeader {
        size: x.stx_size,
        mode: x.stx_mode.into(),
        uid: x.stx_uid,
        gid: x.stx_gid,
        mtime: x.stx_mtime.tv_sec.max(0) as u64,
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

// One write, at most the reply buffer (init's stdin chunk), must fit one
// SEND, which supplies the reply length.
const _: () = assert!(picobox_abi::control::MOST_STDIN <= picobox_abi::MAX_SEND);

struct Out<'a> {
    bytes: &'a mut [u8],
    used: usize,
}

impl<'a> Out<'a> {
    fn new(kind: u8, bytes: &'a mut [u8]) -> Self {
        bytes[0] = kind;
        Self { bytes, used: 1 }
    }

    fn record(&mut self, kind: u8, name: &[u8], file: FileHeader) {
        let record = Record { kind, path_len: name.len(), file };
        self.put(&record.encode());
        self.put(name);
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

    /// Sent; a failed write is the host gone, which init sees next as
    /// CONTROL's end.
    fn flush(&mut self) {
        let _ = write_all(CONTROL, &self.bytes[..self.used]);
        self.used = 1;
    }
}

/// Errno `e` and `path` sent as the transfer's diagnostic; `e`.
pub fn fail<T>(path: &[u8], e: u32) -> Result<T, u32> {
    let mut buf = [0; 1 + size_of::<u32>() + PATH_MAX];
    let mut err = Out::new(STDERR, &mut buf);
    err.put(&e.to_le_bytes());
    err.put(path);
    err.flush();
    Err(e)
}

/// `got`, unless an error, which `fail`s with `name` its path.
pub fn check(name: &[u8], got: isize) -> Result<usize, u32> {
    if got < 0 {
        return fail(name, -got as u32);
    }
    Ok(got as usize)
}
