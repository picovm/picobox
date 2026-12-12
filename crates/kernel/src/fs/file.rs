//! Open files and their syscalls: opening, reading and writing, seeking,
//! a directory's entries. Syscalls on a file itself, its names and
//! metadata, are in node.rs; the fd table is in fd.rs.
//!
//! An open file's operations (`OpenFile`'s read_at, write, ready, waiting,
//! room) each match once on its node's `Kind`, and what each kind does is
//! with its type: a regular file's `Data` and a device's `Dev` in fs.rs, a
//! pipe's `Stream` in pipe.rs, a socket's in net.rs, an eventfd's in
//! poll.rs.

use crate::fd::{self, files, install};
use crate::fs::proc::{self, SelfFile};
use crate::fs::{self, Data, Dev, Kind, NodeRef, lookup, start};
use crate::{Result, net, user, would_block};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::mem::offset_of;
use core::ops::Bound::{Excluded, Included, Unbounded};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub struct OpenFile {
    pub node: NodeRef,
    pos: u64,
    pub flags: u32,
    cursor: Option<DirCursor>,
}

impl OpenFile {
    pub fn readable(&self) -> bool {
        self.flags & O_ACCMODE != O_WRONLY
    }

    pub fn writable(&self) -> bool {
        self.flags & O_ACCMODE != O_RDONLY
    }

    pub fn nonblock(&self) -> bool {
        self.flags & O_NONBLOCK != 0
    }

    /// Read into `out`, a regular file from `off` (other kinds have no
    /// position): the bytes read.
    fn read_at(&self, out: &mut [u8], off: u64) -> Result<u64> {
        if !self.readable() {
            return Err(EBADF);
        }
        let nonblock = self.nonblock();
        let n = match &mut self.node.borrow_mut().kind {
            Kind::File(data) => data.read(off, out),
            Kind::Dev(dev) => dev.read(out),
            Kind::Pipe(stream) => stream.recv(out, nonblock)?.0,
            Kind::Socket(socket) => net::recv(socket, out, nonblock, false)?.len as usize,
            Kind::EventFd(eventfd) => eventfd.read(out, nonblock)?,
            Kind::Dir { .. } => return Err(EISDIR),
            _ => 0,
        };
        Ok(n as u64)
    }

    /// Write `bytes` at the position (a regular file's, which moves past
    /// them, or its end with O_APPEND): the bytes taken.
    fn write(&mut self, bytes: &[u8]) -> Result<u64> {
        if !self.writable() {
            return Err(EBADF);
        }
        let nonblock = self.nonblock();
        let mut node = self.node.borrow_mut();
        let n = match &mut node.kind {
            Kind::File(data) => {
                let pos = if self.flags & O_APPEND != 0 { data.len() } else { self.pos };
                let n = data.write(pos, bytes)? as u64;
                node.mtime = crate::time::realtime_ns();
                self.pos = pos + n;
                n
            }
            Kind::Dev(dev) => dev.write(bytes) as u64,
            Kind::Pipe(stream) => stream.write(bytes, nonblock)?,
            Kind::Socket(socket) => net::send_to(socket, nonblock, bytes, &[], Vec::new(), 0)?,
            Kind::EventFd(eventfd) => eventfd.write(bytes)? as u64,
            _ => bytes.len() as u64,
        };
        Ok(n)
    }

    /// pwrite's: a write at `pos`, the position unchanged.
    fn write_at(&mut self, bytes: &[u8], pos: u64) -> Result<u64> {
        let old = core::mem::replace(&mut self.pos, pos);
        let n = self.write(bytes);
        self.pos = old;
        n
    }

    /// What the file is ready for, as POLL* bits (the same values as
    /// EPOLL*); anything but a pipe, a socket, or an eventfd is always
    /// ready.
    pub fn ready(&self) -> u32 {
        let ((read, write), broken) = match &self.node.borrow().kind {
            Kind::Pipe(stream) => (stream.ready(), stream.broken()),
            Kind::Socket(socket) => (net::ready(socket), false),
            Kind::EventFd(eventfd) => (eventfd.ready(), false),
            _ => ((true, true), false),
        };
        let readable = if read && self.readable() { POLLIN } else { 0 };
        let writable = if write && self.writable() { POLLOUT } else { 0 };
        let error = if broken && self.writable() { POLLERR } else { 0 };
        readable | writable | error
    }

    /// What a read would get now (FIONREAD): from a pipe, or a socket
    /// connected in the guest; ENOTTY from anything else (glibc's resolver
    /// asks a UDP socket, and copes).
    pub fn waiting(&self) -> Result<usize> {
        match &self.node.borrow().kind {
            Kind::Pipe(stream) => Ok(stream.waiting()),
            Kind::Socket(socket) => net::waiting(socket).ok_or(ENOTTY),
            _ => Err(ENOTTY),
        }
    }

    /// How much a write may put in now: a pipe's or a socket's room, and
    /// no limit for anything else.
    fn room(&self) -> usize {
        match &self.node.borrow().kind {
            Kind::Pipe(stream) => stream.room(),
            Kind::Socket(socket) => net::room(socket),
            _ => usize::MAX,
        }
    }

    /// Whether the file is a stream, with no position: a pipe or a socket.
    fn is_stream(&self) -> bool {
        matches!(self.node.borrow().kind, Kind::Pipe(_) | Kind::Socket(_))
    }
}

/// Where getdents64 left off in a directory: it resumes after the last
/// entry it returned, so entries removed meanwhile don't make it skip
/// others.
struct DirCursor {
    pos: u64,
    last: Vec<u8>,
}

pub type FileRef = Rc<RefCell<OpenFile>>;

pub fn open_file(node: NodeRef, flags: u32) -> FileRef {
    Rc::new(RefCell::new(OpenFile { node, pos: 0, flags, cursor: None }))
}

/// open: the file at `path`, made if missing with O_CREAT, as `flags` ask.
pub fn openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> Result<u64> {
    let flags = flags as u32;
    let node = find_or_create(dirfd, user::path(path)?, flags, mode as u32)?;
    // Some files open as another: /proc/self/maps as a file of the address
    // space now, a named pipe as an end of its pipe.
    let node = match &mut node.borrow_mut().kind {
        Kind::Proc(SelfFile::Maps) => proc::open_maps()?,
        Kind::Fifo(pipe) => {
            fs::new_node(S_IFIFO | 0o600, fs::pipe::open_fifo(pipe, flags & O_ACCMODE))
        }
        _ => node.clone(),
    };
    let writable = flags & O_ACCMODE != O_RDONLY;
    let dir = fs::is_dir(&node);
    let mut n = node.borrow_mut();
    match &mut n.kind {
        // Found itself only with O_NOFOLLOW.
        Kind::Symlink(_) | Kind::Proc(SelfFile::Exe) => return Err(ELOOP),
        Kind::Dir { .. } if writable => return Err(EISDIR),
        _ if flags & O_DIRECTORY != 0 && !dir => return Err(ENOTDIR),
        Kind::File(d) if writable && flags & O_TRUNC != 0 => {
            d.truncate(0);
            n.mtime = crate::time::realtime_ns();
        }
        _ => {}
    }
    drop(n);
    install(open_file(node, flags), 0, flags & O_CLOEXEC != 0)
}

/// The file at `path`, or with O_CREAT, if missing, a new empty one
/// (EEXIST if it was there with O_EXCL).
fn find_or_create(dirfd: u64, path: &[u8], flags: u32, mode: u32) -> Result<NodeRef> {
    let create = flags & O_CREAT != 0;
    match lookup(dirfd, path, flags & O_NOFOLLOW == 0) {
        Ok(_) if create && flags & O_EXCL != 0 => Err(EEXIST),
        Err(ENOENT) if create => {
            let (dir, name) = fs::resolve_parent(&start(dirfd)?, path)?;
            let mode = S_IFREG | mode & 0o7777 & !files().umask;
            fs::insert(&dir, name, mode, Kind::File(Data::default()))
        }
        found => found,
    }
}

pub fn read(fd: u64, buf: u64, len: u64) -> Result<u64> {
    let f = fd::get(fd)?;
    let mut f = f.borrow_mut();
    let n = f.read_at(user::bytes_mut(buf, len as usize)?, f.pos)?;
    f.pos += n;
    Ok(n)
}

pub fn pread64(fd: u64, buf: u64, len: u64, off: u64) -> Result<u64> {
    let out = user::bytes_mut(buf, len as usize)?;
    fd::get(fd)?.borrow().read_at(out, off)
}

pub fn write(fd: u64, buf: u64, len: u64) -> Result<u64> {
    fd::get(fd)?.borrow_mut().write(user::bytes(buf, len as usize)?)
}

pub fn pwrite64(fd: u64, buf: u64, len: u64, off: u64) -> Result<u64> {
    fd::get(fd)?.borrow_mut().write_at(user::bytes(buf, len as usize)?, off)
}

pub fn lseek(fd: u64, off: u64, whence: u64) -> Result<u64> {
    let f = fd::get(fd)?;
    let mut f = f.borrow_mut();
    let size = match &f.node.borrow().kind {
        Kind::File(d) => d.len() as i64,
        Kind::Dir { .. } => 0,
        // As Linux's: at 0, whatever was asked (Python checks that it can).
        Kind::Dev(Dev::Null | Dev::Zero | Dev::Random) => return Ok(0),
        _ => return Err(ESPIPE),
    };
    let base = match whence as u32 {
        SEEK_SET => 0,
        SEEK_CUR => f.pos as i64,
        SEEK_END => size,
        _ => return Err(EINVAL),
    };
    let pos = base.checked_add(off as i64).filter(|&p| p >= 0).ok_or(EINVAL)?;
    f.pos = pos as u64;
    Ok(pos as u64)
}

pub fn ftruncate(fd: u64, len: u64) -> Result<u64> {
    let f = fd::get(fd)?;
    let f = f.borrow();
    let mut node = f.node.borrow_mut();
    match &mut node.kind {
        Kind::File(d) if f.writable() => d.truncate(len),
        _ => return Err(EINVAL),
    }
    node.mtime = crate::time::realtime_ns();
    Ok(0)
}

/// Positions 0 and 1 are "." and "..", then the entries in name order.
const DOTS: u64 = 2;
/// Where a getdents64 record's name starts, after its fixed fields.
const NAME: usize = offset_of!(linux_dirent64, d_name);

pub fn getdents64(fd: u64, buf: u64, len: u64) -> Result<u64> {
    let file = fd::get(fd)?;
    let dir = file.borrow().node.clone();
    // Not 0 for ".": glibc's readdir skips those, as deleted. Read before
    // `entries` borrows the directory (the root is its own parent).
    let (dir_ino, parent_ino) = (dir.borrow().ino, fs::parent(&dir).borrow().ino);
    // /proc/self/fd's: the fds open as it is read, as Linux lists them
    // (this one among them, so before it is borrowed for writing).
    let links;
    let dir_entries;
    let entries = if matches!(dir.borrow().kind, Kind::Proc(SelfFile::Fd)) {
        links = proc::fd_entries();
        &links
    } else {
        dir_entries = fs::entries(&dir)?;
        &*dir_entries
    };
    let mut f = file.borrow_mut();
    let from = match &f.cursor {
        Some(cursor) if cursor.pos == f.pos => Some(Excluded(cursor.last.clone())),
        _ => {
            let index = f.pos.saturating_sub(DOTS) as usize;
            entries.keys().nth(index).map(|n| Included(n.clone()))
        }
    };
    // No `from` (past the end): no entries.
    let mut rest = from.into_iter().flat_map(|from| entries.range((from, Unbounded)));
    let out = user::bytes_mut(buf, len as usize)?;
    let mut used = 0;
    loop {
        let (ino, mode, name): (u64, u32, &[u8]) = match f.pos {
            0 => (dir_ino, S_IFDIR, b"."),
            1 => (parent_ino, S_IFDIR, b".."),
            _ => match rest.next() {
                Some((name, node)) => (node.borrow().ino, node.borrow().mode, name),
                None => break,
            },
        };
        // The name ends in a NUL, and records are padded to 8 bytes.
        let reclen = (NAME + name.len() + 1).next_multiple_of(8);
        if used + reclen > out.len() {
            return if used == 0 { Err(EINVAL) } else { Ok(used as u64) };
        }
        dirent(&mut out[used..used + reclen], ino, f.pos + 1, mode, name);
        used += reclen;
        f.pos += 1;
        if f.pos > DOTS {
            f.cursor = Some(DirCursor { pos: f.pos, last: name.to_vec() });
        }
    }
    Ok(used as u64)
}

/// One getdents64 record (struct linux_dirent64) filling `rec`: `next` is
/// the position after it.
fn dirent(rec: &mut [u8], ino: u64, next: u64, mode: u32, name: &[u8]) {
    let reclen = rec.len() as u16;
    rec.fill(0);
    rec[offset_of!(linux_dirent64, d_ino)..][..8].copy_from_slice(&ino.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_off)..][..8].copy_from_slice(&next.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_reclen)..][..2].copy_from_slice(&reclen.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_type)] = (mode >> 12) as u8; // DT_* is the S_IF* type, shifted
    rec[NAME..][..name.len()].copy_from_slice(name);
}

/// Copy between fds, as read + write, with no pipe needed at either end,
/// unlike Linux (GNU grep splices into /dev/null). An offset, if not NULL,
/// stands for that file's position and moves on. A file's position moves
/// by what was written; a pipe's bytes are gone even if the write fails.
pub fn splice(input: u64, in_off: u64, out: u64, out_off: u64, count: u64) -> Result<u64> {
    let (out, input) = (fd::get(out)?, fd::get(input)?);
    if in_off != 0 && input.borrow().is_stream() || out_off != 0 && out.borrow().is_stream() {
        return Err(ESPIPE);
    }
    if !out.borrow().writable() {
        return Err(EBADF);
    }
    if count == 0 {
        return Ok(0);
    }
    let at = |off: u64| (off != 0).then(|| user::read_struct::<u64>(off)).transpose();
    // No more than a pipe out has room for: what was read would be lost.
    let room = out.borrow().room();
    if room == 0 {
        return Err(would_block(out.borrow().nonblock()));
    }
    let mut buf = [0u8; 4096];
    let len = (count as usize).min(buf.len()).min(room);
    let pos = at(in_off)?.unwrap_or(input.borrow().pos);
    let n = input.borrow().read_at(&mut buf[..len], pos)?;
    let bytes = &buf[..n as usize];
    let written = match at(out_off)? {
        None => out.borrow_mut().write(bytes)?,
        Some(to) => {
            let w = out.borrow_mut().write_at(bytes, to)?;
            user::write_u64s(out_off, &[to + w])?;
            w
        }
    };
    match in_off {
        0 => input.borrow_mut().pos = pos + written,
        _ => user::write_u64s(in_off, &[pos + written])?,
    }
    Ok(written)
}

/// The file behind `fd`, for mmap.
pub fn mappable(fd: u64) -> Result<NodeRef> {
    let f = fd::get(fd)?;
    let f = f.borrow();
    match (&f.node.borrow().kind, f.flags & O_ACCMODE) {
        (Kind::File(_), O_RDONLY | O_RDWR) => Ok(f.node.clone()),
        (Kind::File(_), _) => Err(EACCES),
        _ => Err(ENODEV),
    }
}

/// Reads into each buffer in turn, as far as the data goes; once some is
/// read, a read that would block ends it (musl's stdio reads so).
pub fn readv(fd: u64, iov: u64, count: u64) -> Result<u64> {
    vectored(iov, count, |base, len| read(fd, base, len))
}

pub fn writev(fd: u64, iov: u64, count: u64) -> Result<u64> {
    vectored(iov, count, |base, len| write(fd, base, len))
}

/// Each buffer in turn, as Linux does: a short transfer ends the call (a
/// socket takes what it can), and an error once some bytes moved is the
/// next call's (they must not move twice when a blocked call restarts).
fn vectored(iov: u64, count: u64, mut io: impl FnMut(u64, u64) -> Result<u64>) -> Result<u64> {
    let mut total = 0;
    for v in user::iovecs(iov, count as usize)? {
        let n = match io(v.iov_base as u64, v.iov_len) {
            Err(_) if total > 0 => break,
            r => r?,
        };
        total += n;
        if n < v.iov_len {
            break;
        }
    }
    Ok(total)
}
