//! Files' syscalls. Open files: opening, reading and writing, seeking,
//! a directory's entries. Then a file itself, by path or fd: its names
//! (mkdir, mknod, symlink, link, unlink, rename, readlink), its metadata
//! (stat, access, chmod, chown, utimensat), and statfs. The fd table is in
//! fd.rs.
//!
//! An open file's operations (`OpenFile`'s read_at, write, ready, waiting,
//! room) each match once on its node's `Kind`, and what each kind does is
//! with its type: a regular file's `Data` and a device's `Dev` in fs.rs, a
//! pipe's `Stream` in pipe.rs, a socket's in net.rs, an eventfd's in
//! poll.rs.

use crate::fd::{self, files, install};
use crate::fs::{self, Data, Dev, Kind, NodeRef, ProcFile, is_dir, layers, lookup, start};
use crate::time::SEC;
use crate::{Result, net, user, would_block};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::mem::offset_of;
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
            Kind::Pipe(stream) => stream.recv(out, nonblock, false)?.0,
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

/// A listing of a directory by getdents64: its names as the listing
/// started (at `pos` 0, or a position sought to), sorted, and the next
/// one at `pos`, so entries removed meanwhile don't make it skip others.
struct DirCursor {
    pos: u64,
    names: Vec<Rc<[u8]>>,
    next: usize,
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
        Kind::Proc(ProcFile::Maps) => fs::proc_maps()?,
        Kind::Fifo(pipe) => {
            fs::new_node(S_IFIFO | 0o600, crate::pipe::open_fifo(pipe, flags & O_ACCMODE))
        }
        _ => node.clone(),
    };
    let writable = flags & O_ACCMODE != O_RDONLY;
    let dir = fs::is_dir(&node);
    let mut n = node.borrow_mut();
    match &mut n.kind {
        // Found itself only with O_NOFOLLOW.
        Kind::Symlink(_) | Kind::Proc(ProcFile::Exe) => return Err(ELOOP),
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
        _ => {
            crate::vmm::missing(format_args!("lseek's whence {whence}"));
            return Err(EINVAL);
        }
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
    let mut sorted = Vec::new();
    let entries = if matches!(dir.borrow().kind, Kind::Proc(ProcFile::Fd)) {
        links = fs::proc_fd_entries();
        &links
    } else {
        dir_entries = fs::listing(&dir, &mut sorted)?;
        &*dir_entries
    };
    let f = &mut *file.borrow_mut();
    if !f.cursor.as_ref().is_some_and(|c| c.pos == f.pos) {
        // Merged just now, the directory gave every name, in order.
        if sorted.len() != entries.len() {
            sorted = entries.keys().cloned().collect();
            sorted.sort_unstable();
        }
        let next = f.pos.saturating_sub(DOTS) as usize;
        f.cursor = Some(DirCursor { pos: f.pos, names: sorted, next });
    }
    let cursor = f.cursor.as_mut().unwrap();
    let out = user::bytes_mut(buf, len as usize)?;
    let mut used = 0;
    loop {
        let (ino, mode, name, next): (u64, u32, &[u8], usize) = match f.pos {
            0 => (dir_ino, S_IFDIR, b".", cursor.next),
            1 => (parent_ino, S_IFDIR, b"..", cursor.next),
            _ => {
                let mut rest = cursor.names.iter().enumerate().skip(cursor.next);
                // Names removed since the listing started are skipped.
                match rest.find_map(|(i, name)| entries.get(name).map(|node| (i, name, node))) {
                    Some((i, name, node)) => {
                        (node.borrow().ino, node.borrow().mode, &name[..], i + 1)
                    }
                    None => break,
                }
            }
        };
        // The name ends in a NUL, and records are padded to 8 bytes.
        let reclen = (NAME + name.len() + 1).next_multiple_of(8);
        if used + reclen > out.len() {
            return if used == 0 { Err(EINVAL) } else { Ok(used as u64) };
        }
        dirent(&mut out[used..used + reclen], ino, f.pos + 1, mode, name);
        used += reclen;
        f.pos += 1;
        cursor.pos = f.pos;
        cursor.next = next;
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
            user::write_struct(out_off, &(to + w))?;
            w
        }
    };
    match in_off {
        0 => input.borrow_mut().pos = pos + written,
        _ => user::write_struct(in_off, &(pos + written))?,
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

fn parent_of(dirfd: u64, path: u64) -> Result<(NodeRef, &'static [u8])> {
    fs::resolve_parent(&start(dirfd)?, user::path(path)?)
}

/// What stat and statx describe: the file at `path` from `dirfd`, or
/// `dirfd`'s with AT_EMPTY_PATH and no path.
fn stat_node(dirfd: u64, path: u64, flags: u64) -> Result<NodeRef> {
    let flags = flags as u32;
    let path = user::path(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        Ok(fd::get(dirfd)?.borrow().node.clone())
    } else {
        lookup(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)
    }
}

/// Counted from the layers while the directory is unread, so that stat
/// doesn't create nodes for its entries.
fn subdirs(dir: &NodeRef) -> usize {
    match &dir.borrow().kind {
        Kind::Dir { unread, .. } if !unread.is_empty() => kernook_image::subdirs(layers(), unread),
        Kind::Dir { entries, .. } => entries.values().filter(|c| is_dir(c)).count(),
        _ => 0,
    }
}

/// What stat says of `node`.
fn stat(node: &NodeRef) -> stat {
    let mut st: stat = unsafe { core::mem::zeroed() };
    let n = node.borrow();
    st.st_dev = 1;
    st.st_ino = n.ino;
    st.st_nlink = n.nlink as _;
    st.st_mode = n.mode as _;
    st.st_uid = n.uid as _;
    st.st_gid = n.gid as _;
    st.st_blksize = 4096;
    let secs = n.mtime.div_euclid(SEC as i64);
    let nsec = n.mtime.rem_euclid(SEC as i64);
    (st.st_atime, st.st_mtime, st.st_ctime) = (secs as _, secs as _, secs as _);
    (st.st_atime_nsec, st.st_mtime_nsec, st.st_ctime_nsec) = (nsec as _, nsec as _, nsec as _);
    match &n.kind {
        Kind::File(d) => st.st_size = d.len() as _,
        Kind::Symlink(t) => st.st_size = t.len() as _,
        Kind::Dir { .. } => {
            st.st_size = 4096;
            // Not `n.nlink`: its name, its ".", and each subdirectory's "..".
            st.st_nlink = 2 + subdirs(node) as u64;
        }
        // 2 and one per thread, as Linux's.
        Kind::Proc(ProcFile::Task) => st.st_nlink = 2 + crate::proc::threads() as u64,
        _ => {}
    }
    // Blocks of 512 bytes, as allocated in 4 KiB ones (a short symlink's
    // target is kept in its inode): ls -l's total counts them.
    if st.st_mode & S_IFMT != S_IFLNK {
        st.st_blocks = (st.st_size + 4095) / 4096 * 8;
    }
    st
}

pub fn fstat(fd: u64, buf: u64) -> Result<u64> {
    user::write_struct(buf, &stat(&fd::get(fd)?.borrow().node))?;
    Ok(0)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> Result<u64> {
    user::write_struct(buf, &stat(&stat_node(dirfd, path, flags)?))?;
    Ok(0)
}

/// stat's information in statx's form (all it asks for, and no more).
pub fn statx(dirfd: u64, path: u64, flags: u64, buf: u64) -> Result<u64> {
    let st = stat(&stat_node(dirfd, path, flags)?);
    let time =
        |secs, nsec| statx_timestamp { tv_sec: secs as i64, tv_nsec: nsec as u32, __reserved: 0 };
    let mut x: statx = unsafe { core::mem::zeroed() };
    x.stx_mask = STATX_BASIC_STATS;
    x.stx_blksize = st.st_blksize as u32;
    x.stx_nlink = st.st_nlink as u32;
    x.stx_uid = st.st_uid;
    x.stx_gid = st.st_gid;
    x.stx_mode = st.st_mode as u16;
    x.stx_ino = st.st_ino;
    x.stx_size = st.st_size as u64;
    x.stx_blocks = st.st_blocks as u64;
    x.stx_atime = time(st.st_atime, st.st_atime_nsec);
    x.stx_ctime = time(st.st_ctime, st.st_ctime_nsec);
    x.stx_mtime = time(st.st_mtime, st.st_mtime_nsec);
    x.stx_dev_minor = st.st_dev as u32;
    user::write_struct(buf, &x)?;
    Ok(0)
}

pub fn readlinkat(dirfd: u64, path: u64, buf: u64, len: u64) -> Result<u64> {
    let name = user::path(path)?;
    let node = lookup(dirfd, name, false)?;
    let target = match fs::link_target(&node) {
        Some(target) => target,
        None if fs::in_proc_fd(dirfd, name)? => fs::fd_link(&node),
        None => return Err(EINVAL),
    };
    let n = target.len().min(len as usize);
    user::bytes_mut(buf, n)?.copy_from_slice(&target[..n]);
    Ok(n as u64)
}

/// We run as root: only execute permission can be missing.
pub fn faccessat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let node = lookup(dirfd, user::path(path)?, true)?;
    let m = node.borrow().mode;
    if mode as u32 & X_OK != 0 && m & S_IFMT != S_IFDIR && m & 0o111 == 0 {
        return Err(EACCES);
    }
    Ok(0)
}

pub fn mkdirat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    // ".", "..", and "/" exist (tar makes "." first).
    let (dir, name) = parent_of(dirfd, path).map_err(|e| if e == EINVAL { EEXIST } else { e })?;
    let mode = S_IFDIR | mode as u32 & 0o7777 & !files().umask;
    fs::insert(&dir, name, mode, fs::empty_dir())?;
    Ok(0)
}

pub fn symlinkat(target: u64, dirfd: u64, path: u64) -> Result<u64> {
    let link = Kind::Symlink(user::path(target)?.to_vec());
    let (dir, name) = parent_of(dirfd, path)?;
    fs::insert(&dir, name, S_IFLNK | 0o777, link)?;
    Ok(0)
}

pub fn linkat(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    let follow = flags as u32 & AT_SYMLINK_FOLLOW != 0;
    let node = lookup(olddirfd, user::path(old)?, follow)?;
    let (dir, name) = parent_of(newdirfd, new)?;
    fs::link(&node, &dir, name)?;
    Ok(0)
}

pub fn unlinkat(dirfd: u64, path: u64, flags: u64) -> Result<u64> {
    let (dir, name) = parent_of(dirfd, path)?;
    fs::remove(&dir, name, flags as u32 & AT_REMOVEDIR != 0)?;
    Ok(0)
}

/// renameat with flags: RENAME_NOREPLACE fails on an existing target.
pub fn renameat2(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    let (from, old) = parent_of(olddirfd, old)?;
    let (to, new) = parent_of(newdirfd, new)?;
    match flags as u32 {
        0 => fs::rename(&from, old, &to, new)?,
        RENAME_NOREPLACE if fs::entries(&to)?.contains_key(new) => return Err(EEXIST),
        RENAME_NOREPLACE => fs::rename(&from, old, &to, new)?,
        _ => {
            crate::vmm::missing(format_args!("renameat2's flags {flags:#x}"));
            return Err(EINVAL);
        }
    }
    Ok(0)
}

/// A symlink's target changes, AT_SYMLINK_NOFOLLOW or not.
pub fn fchmodat(dirfd: u64, path: u64, mode: u64, flags: u64) -> Result<u64> {
    chmod(&stat_node(dirfd, path, flags & AT_EMPTY_PATH as u64)?, mode)
}

pub fn fchmod(fd: u64, mode: u64) -> Result<u64> {
    chmod(&fd::get(fd)?.borrow().node, mode)
}

fn chmod(node: &NodeRef, mode: u64) -> Result<u64> {
    let mut n = node.borrow_mut();
    n.mode = n.mode & S_IFMT | mode as u32 & 0o7777;
    Ok(0)
}

/// Sets a file's modification time (the only time kept; make and tar -x
/// count on it): `times` is two timespecs, access then modification, or
/// NULL for now. The file must exist (busybox's touch creates it on
/// ENOENT). A NULL path is `dirfd` itself (futimens).
pub fn utimensat(dirfd: u64, path: u64, times: u64, flags: u64) -> Result<u64> {
    let node = match path {
        0 => fd::get(dirfd)?.borrow().node.clone(),
        _ => lookup(dirfd, user::path(path)?, flags as u32 & AT_SYMLINK_NOFOLLOW == 0)?,
    };
    let (secs, nsec) = match times {
        0 => (0, UTIME_NOW as i64),
        _ => {
            // The second timespec: modification.
            let t: timespec = user::read_struct(times + size_of::<timespec>() as u64)?;
            (t.tv_sec, t.tv_nsec)
        }
    };
    let mut n = node.borrow_mut();
    match nsec as u32 {
        UTIME_OMIT => {}
        UTIME_NOW => n.mtime = crate::time::realtime_ns(),
        _ => n.mtime = secs * SEC as i64 + nsec,
    }
    Ok(0)
}

pub fn fchownat(dirfd: u64, path: u64, uid: u64, gid: u64, flags: u64) -> Result<u64> {
    chown(&stat_node(dirfd, path, flags)?, uid, gid)
}

pub fn fchown(fd: u64, uid: u64, gid: u64) -> Result<u64> {
    chown(&fd::get(fd)?.borrow().node, uid, gid)
}

/// No permission checks, as for root; -1 leaves an id as it is.
fn chown(node: &NodeRef, uid: u64, gid: u64) -> Result<u64> {
    let n = &mut *node.borrow_mut();
    for (id, new) in [(&mut n.uid, uid as u32), (&mut n.gid, gid as u32)] {
        if new != u32::MAX {
            *id = new;
        }
    }
    Ok(0)
}

/// A named pipe, or an empty file; devices aren't made here.
pub fn mknodat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let mode = mode as u32;
    let (ty, kind) = match mode & S_IFMT {
        S_IFIFO => (S_IFIFO, Kind::Fifo(crate::pipe::Pipe::fifo())),
        0 | S_IFREG => (S_IFREG, Kind::File(Data::default())),
        _ => {
            crate::vmm::missing(format_args!("mknod of a device"));
            return Err(EPERM);
        }
    };
    let (dir, name) = parent_of(dirfd, path)?;
    fs::insert(&dir, name, ty | mode & 0o7777 & !files().umask, kind)?;
    Ok(0)
}

/// File system statistics: a tmpfs-like answer, the same everywhere.
pub fn statfs(buf: u64) -> Result<u64> {
    let mut st: statfs = unsafe { core::mem::zeroed() };
    st.f_type = TMPFS_MAGIC as _;
    st.f_bsize = 4096;
    st.f_frsize = 4096;
    st.f_namelen = 255;
    // 4 GiB in 4 KiB blocks, half of them free.
    st.f_blocks = 1 << 20;
    st.f_bfree = 1 << 19;
    st.f_bavail = 1 << 19;
    user::write_struct(buf, &st)?;
    Ok(0)
}
