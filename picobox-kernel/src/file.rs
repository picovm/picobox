//! Files' syscalls. Open files: opening, reading and writing, seeking,
//! a directory's entries. Then a file's metadata, by path or fd (stat,
//! access, statfs). The syscalls that change a file's names or metadata
//! are in fs.rs, beside the tree; the fd table is in fd.rs.
//!
//! An open file's operations (`OpenFile`'s read_at, write_at, ready,
//! unread, room) each match once on its `Backing`, and each kind's code is
//! with its type: a pipe's `PipeEnds` in pipe.rs, a socket's (the VMM's
//! channels' too) in socket.rs, a terminal's in pty.rs, and an eventfd's,
//! an epoll's, and an inotify fd's in poll.rs. A tree file's operations
//! then match on its vnode's `Body`: a regular file's `Vnode` methods over
//! its `Pages` in fs.rs, and a device's `dev_read` and `dev_write` in
//! pseudo.rs.
//!
//! Sections, in order:
//! - Open files: `OpenFile`, its `Backing`, and what each kind does.
//! - Opening: `openat`.
//! - Reading and writing: read, write, their vectored and positioned
//!   forms, `lseek`, the truncates, `splice`.
//! - Directory entries: `getdents64`.
//! - Metadata: `stat` and its kin, `statfs`, `faccessat`.

use crate::fd::{self, install};
use crate::frame::PAGE;
use crate::fs::{self, Body, VnodeRef, lookup_at};
use crate::pipe::PipeEnds;
use crate::poll::{Epoll, EventFd};
use crate::pseudo::{self, ProcNode};
use crate::pty::PtyEnd;
use crate::time::SEC;
use crate::wait::would_block;
use crate::{Result, socket, user};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::mem::offset_of;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::MSG_PEEK;
use picobox_image::meta::{Perm, Stat};
use picobox_image::{DEV_PTMX, DEV_TTY};

// ## Open files

/// An open file: what it is of, with that kind's own state, and the flags
/// every kind has.
pub struct OpenFile {
    pub backing: Backing,
    pub flags: u32,
}

// An open file is made per open, and fits in 48 bytes (`last_name` boxed).
const _: () = assert!(size_of::<OpenFile>() <= 48);

/// What an open file is of: a file of the tree, or an anon file no path
/// names, which has no vnode, no image inode, and no inode number. Whether
/// a tree file is open as a file or as a directory is fixed at the open.
pub enum Backing {
    /// A file of the tree that isn't a directory, at its position `pos`.
    File {
        vnode: VnodeRef,
        pos: u64,
    },
    /// A directory: its listing's position (".", "..", then its entries),
    /// and the last name getdents64 gave, in name order, so that the
    /// listing goes on after that name even if names were removed meanwhile
    /// (`rm -r` deletes as it reads). The name is none once lseek moves it.
    Dir {
        vnode: VnodeRef,
        pos: u64,
        last_name: Option<Box<[u8]>>,
    },
    /// A pipe's end (pipe2's, or a named pipe's opened).
    Pipe(PipeEnds),
    /// An internet socket, or a Unix one (a socketpair's end too).
    Socket(socket::SocketRef),
    /// A pseudo-terminal's end: its master, or its terminal.
    Pty(PtyEnd),
    EventFd(EventFd),
    Epoll(Epoll),
    /// An inotify fd, which has no watches (main.rs's table refuses them;
    /// a known difference), so is never ready.
    Inotify,
}

pub type OpenFileRef = Rc<RefCell<OpenFile>>;

pub fn open_file(backing: Backing, flags: u32) -> OpenFileRef {
    Rc::new(RefCell::new(OpenFile { backing, flags }))
}

impl OpenFile {
    /// The file of the tree it is of; none for an anon file.
    pub fn vnode(&self) -> Option<&VnodeRef> {
        match &self.backing {
            Backing::File { vnode, .. } | Backing::Dir { vnode, .. } => Some(vnode),
            _ => None,
        }
    }

    /// Its position, a file's or a directory's; none for a stream.
    fn pos(&mut self) -> Option<&mut u64> {
        match &mut self.backing {
            Backing::File { pos, .. } | Backing::Dir { pos, .. } => Some(pos),
            _ => None,
        }
    }

    /// What fstat says: a tree file's stat, or an anon file's.
    pub fn stat(&self) -> stat {
        match &self.backing {
            Backing::File { vnode, .. } | Backing::Dir { vnode, .. } => stat_of(vnode),
            _ => {
                let (ino, st, rdev) = self.anon_stat();
                stat(ino, &st, rdev)
            }
        }
    }

    /// An anon file's number, stat, and device number, as its fstat gives
    /// them, made from its backing. A pipe's end has its pipe's; a socket
    /// has its own (the VMM's channels too, because stdio is sockets); a
    /// terminal's end has a character device's; and an eventfd, an epoll, or
    /// an inotify fd has Linux's anonymous inode, one number for them all.
    /// Each has one name, no size, and time 0. The numbers are
    /// `fs::new_ino`'s, or `u64::MAX` (the anonymous inode's), so none meets
    /// a tree file's.
    fn anon_stat(&self) -> (u64, Stat, u32) {
        // A device's number is a terminal's alone.
        let (ino, mode, rdev) = match &self.backing {
            // Its pipe's, which both its ends have, as Linux's.
            Backing::Pipe(ends) => (ends.pipe().borrow().ino, S_IFIFO | 0o600, 0),
            // Its own, as Linux's sockfs gives each socket an inode.
            Backing::Socket(socket) => (socket.borrow().ino, S_IFSOCK | 0o777, 0),
            // A terminal's its /dev/pts/N's, a master's its pipe's (pty.rs).
            Backing::Pty(end) => (end.ino(), S_IFCHR | 0o620, end.rdev),
            Backing::File { .. } | Backing::Dir { .. } => unreachable!("a file of the tree"),
            // An eventfd, an epoll, or an inotify fd: Linux's anonymous inode.
            _ => (u64::MAX, S_IFREG | 0o600, 0),
        };
        // Root's, as its index in the perms.
        let perm_index = fs::intern_perm(Perm { mode, uid: 0, gid: 0 });
        (ino, Stat { perm_index, nlink: 1, ..Stat::default() }, rdev)
    }

    pub fn readable(&self) -> bool {
        self.flags & O_ACCMODE != O_WRONLY
    }

    pub fn writable(&self) -> bool {
        self.flags & O_ACCMODE != O_RDONLY
    }

    pub fn nonblock(&self) -> bool {
        self.flags & O_NONBLOCK != 0
    }

    /// Read into `out`: a regular file from `at`, or else from its
    /// position, which moves on (other kinds have no position). Returns the
    /// bytes read.
    fn read_at(&mut self, out: &mut [u8], at: Option<u64>) -> Result<u64> {
        if !self.readable() {
            return Err(EBADF);
        }
        let nonblock = self.nonblock();
        let (file, pos) = match &mut self.backing {
            Backing::File { vnode, pos } => (&*vnode, pos),
            Backing::Dir { .. } => return Err(EISDIR),
            // No bytes asked: 0 at once, as Linux's pipe_read, not a wait
            // for input.
            Backing::Pipe(_) if out.is_empty() => return Ok(0),
            Backing::Pipe(ends) => return Ok(ends.recv(out, nonblock, 0, false)?.0 as u64),
            Backing::Socket(socket) => return Ok(socket::recv(socket, out, nonblock, 0)?.len),
            Backing::Pty(end) => return Ok(end.read(out, nonblock)? as u64),
            Backing::EventFd(eventfd) => return Ok(eventfd.read(out, nonblock)? as u64),
            // No event ever comes: a blocking read waits for a signal.
            Backing::Inotify => return Err(would_block(nonblock)),
            Backing::Epoll(_) => return Err(EINVAL),
        };
        pseudo::make_maps(file)?;
        let start = at.unwrap_or(*pos);
        let vnode = file.borrow();
        let n = match vnode.body {
            Body::File(_) => {
                drop(vnode); // fs::read borrows it
                fs::read(file, start, out)
            }
            Body::Dev(rdev) => pseudo::dev_read(rdev, out),
            // A symlink with O_PATH (the other kinds open as another).
            _ => return Err(EISDIR),
        };
        // pread's and splice's `at` leaves the file's own position where it was.
        if at.is_none() {
            *pos = start + n as u64;
        }
        Ok(n as u64)
    }

    /// A pipe's read that leaves what it read there (MSG_PEEK), for splice,
    /// which takes only what it wrote; None for any other file.
    fn peek(&self, out: &mut [u8]) -> Option<Result<u64>> {
        let Backing::Pipe(ends) = &self.backing else { return None };
        if !self.readable() {
            return Some(Err(EBADF));
        }
        Some(ends.recv(out, self.nonblock(), MSG_PEEK, false).map(|(n, _)| n as u64))
    }

    /// Write `bytes` at `at`, or else at its position, which moves on past
    /// them (a regular file's). With O_APPEND a regular file is written at
    /// its end, by a pwrite too, as on Linux. Returns the bytes taken, and
    /// where they went.
    fn write_at(&mut self, bytes: &[u8], at: Option<u64>) -> Result<(u64, u64)> {
        if !self.writable() {
            return Err(EBADF);
        }
        let (nonblock, append) = (self.nonblock(), self.flags & O_APPEND != 0);
        let (file, pos) = match &mut self.backing {
            Backing::File { vnode, pos } => (&*vnode, pos),
            // SIGPIPE if no reader is left (a socket's is `socket::send`'s,
            // which may not want it).
            Backing::Pipe(ends) => {
                let sent = ends.send(bytes, Vec::new(), nonblock).map(|n| n as u64);
                return Ok((crate::signal::sigpipe(sent)?, 0));
            }
            Backing::Socket(socket) => {
                return Ok((socket::send(socket, nonblock, bytes, &[], Vec::new(), 0)?, 0));
            }
            Backing::Pty(end) => return Ok((end.write(bytes, nonblock)? as u64, 0)),
            Backing::EventFd(eventfd) => return Ok((eventfd.write(bytes)? as u64, 0)),
            // A directory isn't open to write (`openat`'s EISDIR).
            Backing::Dir { .. } | Backing::Epoll(_) | Backing::Inotify => return Err(EINVAL),
        };
        let start = at.unwrap_or(*pos);
        let vnode = file.borrow();
        let off = match vnode.body {
            Body::File(_) if append => vnode.stat.size,
            Body::File(_) => start,
            Body::Dev(rdev) => return Ok((pseudo::dev_write(rdev, bytes), start)),
            // A symlink with O_PATH.
            _ => return Err(EINVAL),
        };
        drop(vnode); // fs::write borrows it
        let n = fs::write(file, off, bytes)? as u64;
        // pwrite's and splice's `at` leaves the file's own position where it was.
        if at.is_none() {
            *pos = off + n;
        }
        Ok((n, off))
    }

    /// What the file is ready for, as POLL* bits (the same values as
    /// EPOLL*). Anything but a pipe, a socket, a terminal, an eventfd, an
    /// epoll (`Epoll::ready`), or an inotify fd (never ready) is always
    /// ready. A host socket's readiness comes from its poll's
    /// `net::poll_ready`.
    pub fn ready(&self) -> u32 {
        let ((read, write), extra) = match &self.backing {
            Backing::Pipe(ends) | Backing::Pty(PtyEnd { pipes: ends, .. }) => self.ends_ready(ends),
            Backing::Socket(socket) => socket::ready(socket),
            Backing::EventFd(eventfd) => (eventfd.ready(), 0),
            Backing::Epoll(epoll) => ((epoll.ready(0), false), 0),
            Backing::Inotify => ((false, false), 0),
            _ => ((true, true), 0),
        };
        let readable = if read && self.readable() { POLLIN } else { 0 };
        let writable = if write && self.writable() { POLLOUT } else { 0 };
        readable | writable | extra
    }

    /// What a pipe's ends are ready for, with POLLERR for a write end with
    /// no reader left. That is how asyncio, watching the end for EPOLLIN
    /// alone, learns that a child's stdin closed (python-chess waits for
    /// that after its engine quits).
    fn ends_ready(&self, ends: &PipeEnds) -> ((bool, bool), u32) {
        let broken = self.writable() && ends.room() == Err(EPIPE);
        // A read end with no writer left polls POLLHUP, and POLLIN only
        // while bytes are left, as on Linux: subprocess and asyncio
        // read a child's output to it.
        let ended = ends.ended() && self.readable();
        let error = if broken { POLLERR } else { 0 };
        let hangup = if ended { POLLHUP } else { 0 };
        (ends.ready(), error | hangup)
    }

    /// The events that ever came to it (bytes, room, a connection, a
    /// writer's or reader's close, a host socket's edge), which an EPOLLET
    /// entry reports when moved; none for a file always ready.
    pub fn events(&self) -> u64 {
        match &self.backing {
            Backing::Pipe(ends) | Backing::Pty(PtyEnd { pipes: ends, .. }) => ends.events(),
            Backing::Socket(socket) => socket::events(socket),
            Backing::EventFd(eventfd) => eventfd.writes.get(),
            _ => 0,
        }
    }

    /// The host channel a poll of the file asks about (`net::poll_ready`),
    /// if any.
    pub fn channel(&self) -> Option<picobox_abi::Channel> {
        match &self.backing {
            Backing::Socket(socket) => socket::channel(socket),
            _ => None,
        }
    }

    /// What a read would get now (FIONREAD): from a pipe, or a socket
    /// connected in the guest; ENOTTY from anything else (glibc's resolver
    /// asks a UDP socket, and copes).
    pub fn unread(&self) -> Result<usize> {
        match &self.backing {
            Backing::Pipe(ends) | Backing::Pty(PtyEnd { pipes: ends, .. }) => Ok(ends.unread()),
            Backing::Socket(socket) => socket::unread(socket).ok_or(ENOTTY),
            _ => Err(ENOTTY),
        }
    }

    /// How much a write may put in now: a pipe's or a socket's room, and
    /// no limit for anything else; EPIPE if the write must fail so.
    fn room(&self) -> Result<usize> {
        match &self.backing {
            Backing::Pipe(ends) => ends.room(),
            // No reader left, no limit: the write fails, EIO.
            Backing::Pty(PtyEnd { pipes, .. }) => Ok(pipes.room().unwrap_or(usize::MAX)),
            Backing::Socket(socket) => socket::room(socket),
            _ => Ok(usize::MAX),
        }
    }

    /// Whether the file is a stream, which splice's offsets can't name: a
    /// pipe, a socket, or a terminal.
    fn is_stream(&self) -> bool {
        matches!(self.backing, Backing::Pipe(_) | Backing::Socket(_) | Backing::Pty(_))
    }
}

/// The vnode a walk ends at for `file`: its file of the tree, or, for an
/// anon file, one made for the walk (`fs::anon_vnode`), whose stat is its
/// fstat.
pub fn as_vnode(file: &OpenFileRef) -> VnodeRef {
    let f = file.borrow();
    if let Some(vnode) = f.vnode() {
        return vnode.clone();
    }
    let (ino, stat, _) = f.anon_stat();
    fs::anon_vnode(ino, stat, file.clone())
}

/// Whether `file`, and its socket if it is one, are free to borrow. They
/// are not while a call holds one: a socket's connect that walks to its
/// own /proc/self/fd/N holds it, and so does a read whose dropped file's
/// `Pty::drop` walks there (`pseudo::proc_child`). No call walks while
/// holding a pipe or a terminal.
pub fn is_borrowable(file: &OpenFileRef) -> bool {
    let Ok(f) = file.try_borrow() else { return false };
    match &f.backing {
        Backing::Socket(socket) => socket.try_borrow().is_ok(),
        _ => true,
    }
}

// ## Opening

/// open: the file at `path`, made if missing with O_CREAT, as `flags` ask.
pub fn openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> Result<u64> {
    let flags = flags as u32;
    let vnode = find_or_create(dirfd, user::path(path)?, flags, mode as u32)?;
    // Kept as F_GETFL gives them: without open's own, with O_LARGEFILE, as
    // Linux's.
    let kept = flags & !(O_CREAT | O_EXCL | O_NOCTTY | O_TRUNC | O_CLOEXEC) | O_LARGEFILE;
    install(open_file(opened(vnode, flags)?, kept), 0, flags & O_CLOEXEC != 0)
}

/// The backing an open of `vnode` with `flags` makes.
fn opened(vnode: VnodeRef, flags: u32) -> Result<Backing> {
    // Some files open as another: a named pipe as an end of its pipe;
    // /dev/ptmx as a new pseudo-terminal's master, /dev/pts/N as its
    // terminal, /dev/tty as the caller's controlling one (pty.rs).
    // /dev/ptmx opens with no borrow of it held: its walk to the new
    // /dev/pts/N may lead back to it (a link a program made there).
    if matches!(vnode.borrow().body, Body::Dev(DEV_PTMX)) {
        return Ok(Backing::Pty(crate::pty::open_master()?));
    }
    let writable = flags & O_ACCMODE != O_RDONLY;
    let dir = fs::is_dir(&vnode);
    let mut n = vnode.borrow_mut();
    Ok(match &mut n.body {
        Body::Fifo(_) if flags & O_DIRECTORY != 0 => return Err(ENOTDIR),
        Body::Fifo(pipe) => Backing::Pipe(crate::pipe::open_fifo(pipe, flags)),
        Body::Dev(DEV_TTY) => Backing::Pty(crate::pty::open_tty()?),
        Body::Terminal(pty) => Backing::Pty(crate::pty::open_terminal(pty)?),
        // /proc/self/fd/N of an anon file: stdout's socket (/dev/stdout) opens
        // it again (`socket::is_reopenable`); a pipe's end opens a new end of
        // its pipe as the open asks (a write end's to read too, as on Linux);
        // a terminal's end opens its terminal. Another socket's, an
        // eventfd's, an epoll's, or an inotify fd's doesn't open: ENXIO, a
        // socket's on Linux (the rest EACCES there).
        Body::Anon(file) => match &file.borrow().backing {
            Backing::Pipe(ends) => Backing::Pipe(crate::pipe::open_end(ends.pipe(), flags)),
            Backing::Pty(end) => Backing::Pty(end.reopen()?),
            Backing::Socket(socket) if socket::is_reopenable(socket) => {
                Backing::Socket(socket.clone())
            }
            _ => return Err(ENXIO),
        },
        // Found itself only with O_NOFOLLOW, and opened so only with
        // O_PATH (glibc's fchmodat with AT_SYMLINK_NOFOLLOW: GNU tar -x).
        Body::Symlink(_) if flags & O_PATH == 0 => return Err(ELOOP),
        _ if dir && writable => return Err(EISDIR),
        _ if flags & O_DIRECTORY != 0 && !dir => return Err(ENOTDIR),
        // A Unix socket's file (bind's) opens as nothing, as Linux's.
        Body::Socket(_) => return Err(ENXIO),
        _ if dir => Backing::Dir { vnode: vnode.clone(), pos: 0, last_name: None },
        Body::File(_) if writable && flags & O_TRUNC != 0 => {
            n.truncate(0)?;
            Backing::File { vnode: vnode.clone(), pos: 0 }
        }
        _ => Backing::File { vnode: vnode.clone(), pos: 0 },
    })
}

/// The file at `path`, or with O_CREAT, if it is missing, a new empty one
/// (EEXIST if it was there with O_EXCL; EISDIR for a directory, as on
/// Linux). Where `path` is a dangling symlink, the file is made at the
/// link's target (Django's FileSystemStorage saves through one, retrying
/// for as long as it gets EEXIST: django-16493), except with O_EXCL, for
/// which the name is the link's.
fn find_or_create(dirfd: u64, path: &[u8], flags: u32, mode: u32) -> Result<VnodeRef> {
    if flags & O_CREAT == 0 {
        return lookup_at(dirfd, path, flags & O_NOFOLLOW == 0);
    }
    // A file is no directory, there or not, as Linux has it.
    if path.ends_with(b"/") {
        return Err(EISDIR);
    }
    let mode = S_IFREG | fd::umasked(mode);
    let excl = flags & O_EXCL != 0;
    fs::walk_at(dirfd, path, flags & (O_EXCL | O_NOFOLLOW) == 0, |w| match &w.found {
        Some(found) if !excl && fs::is_dir(found) => Err(EISDIR),
        Some(found) if !excl => Ok(found.clone()),
        _ => fs::create(&w, mode, Body::EMPTY_FILE),
    })
}

/// The file behind `fd`, for mmap, and whether `fd` may write it.
pub fn mappable(fd: u64) -> Result<(VnodeRef, bool)> {
    let f = fd::hold(fd)?;
    let f = f.borrow();
    let vnode = f.vnode().ok_or(ENODEV)?;
    match (&vnode.borrow().body, f.flags & O_ACCMODE) {
        (Body::File(_), O_RDONLY | O_RDWR) => Ok((vnode.clone(), f.flags & O_ACCMODE == O_RDWR)),
        (Body::File(_), _) => Err(EACCES),
        _ => Err(ENODEV),
    }
}

// ## Reading and writing

/// read, or pread64 from `at` (the file's own position not moved).
pub fn read(fd: u64, buf: u64, len: u64, at: Option<u64>) -> Result<u64> {
    let at = at.map(offset).transpose()?;
    fd::hold(fd)?.borrow_mut().read_at(user::bytes_mut(buf, len as usize)?, at)
}

/// write, or pwrite64 at `at` (as `read`).
pub fn write(fd: u64, buf: u64, len: u64, at: Option<u64>) -> Result<u64> {
    let at = at.map(offset).transpose()?;
    Ok(fd::hold(fd)?.borrow_mut().write_at(user::bytes(buf, len as usize)?, at)?.0)
}

/// An offset a call is given, which must not be negative (as a signed
/// one), as Linux's.
pub fn offset(off: u64) -> Result<u64> {
    if (off as i64) < 0 { Err(EINVAL) } else { Ok(off) }
}

pub fn lseek(fd: u64, off: u64, whence: u64) -> Result<u64> {
    let f = fd::hold(fd)?;
    let mut f = f.borrow_mut();
    let (vnode, pos, last_name) = match &mut f.backing {
        Backing::File { vnode, pos } => (&*vnode, pos, None),
        Backing::Dir { vnode, pos, last_name } => (&*vnode, pos, Some(last_name)),
        _ => return Err(ESPIPE),
    };
    let n = vnode.borrow();
    let size = match n.body {
        Body::File(_) => n.stat.size as i64,
        // A directory, and a /proc text that isn't made yet (a seek doesn't
        // make it), are empty to seek in, their end 0, where Linux's
        // seq_file has no end (EINVAL); Python's open asks where
        // it is.
        Body::Dir(_) | Body::Proc(ProcNode::Maps) => 0,
        // As Linux's: at 0, whatever was asked (Python checks that it can).
        Body::Dev(_) => return Ok(0),
        _ => return Err(ESPIPE),
    };
    let base = match whence as u32 {
        SEEK_SET => 0,
        SEEK_CUR => *pos as i64,
        SEEK_END => size,
        _ => return Err(missing!(EINVAL, "lseek's whence {whence}")),
    };
    *pos = base.checked_add(off as i64).filter(|&p| p >= 0).ok_or(EINVAL)? as u64;
    if let Some(last_name) = last_name {
        *last_name = None;
    }
    Ok(*pos)
}

pub fn ftruncate(fd: u64, len: u64) -> Result<u64> {
    let f = fd::hold(fd)?;
    let f = f.borrow();
    let mut vnode = f.vnode().ok_or(EINVAL)?.borrow_mut();
    match &mut vnode.body {
        Body::File(_) if f.writable() => vnode.truncate(len)?,
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// truncate(2): `ftruncate` of the file a path names, a symlink followed.
pub fn truncate(path: u64, len: u64) -> Result<u64> {
    let vnode = fs::lookup_at(AT_FDCWD as u64, user::path(path)?, true)?;
    let mut vnode = vnode.borrow_mut();
    match vnode.body {
        Body::File(_) => vnode.truncate(len).map(|_| 0),
        // A directory's, as Linux's (stress-ng's hdd); anything else's too,
        // where Linux's is EINVAL.
        _ => Err(EISDIR),
    }
}

/// The most a copy call moves: Linux's MAX_RW_COUNT, INT_MAX down to a page.
const MAX_RW_COUNT: u64 = 0x7fff_f000;

/// Copy between fds, as read + write, with no pipe needed at either end,
/// unlike Linux (GNU grep splices into /dev/null). An offset, if not NULL,
/// stands in for that file's position and moves on. A file's position
/// moves by what was written, and a pipe gives up only what was written,
/// leaving the rest there, as on Linux (`splicepart.rs`); but bytes read
/// from a socket or a terminal are gone if the write takes less.
pub fn splice(input: u64, in_off: u64, out: u64, out_off: u64, count: u64) -> Result<u64> {
    let (out, input) = (fd::hold(out)?, fd::hold(input)?);
    if (in_off != 0 && input.borrow().is_stream()) || (out_off != 0 && out.borrow().is_stream()) {
        return Err(ESPIPE);
    }
    if !out.borrow().writable() {
        return Err(EBADF);
    }
    if count == 0 {
        return Ok(0);
    }
    // A copy of a file into itself is EINVAL, where Linux refuses only
    // ranges that overlap: copied on, it would read what it
    // wrote, and no program copies within a file.
    if let (Some(from), Some(to)) = (input.borrow().vnode(), out.borrow().vnode())
        && Rc::ptr_eq(from, to)
        && matches!(from.borrow().body, Body::File(_))
    {
        return Err(EINVAL);
    }
    // Read no more than a pipe out has room for, and nothing if its write
    // must fail (EPIPE, and SIGPIPE, as for a write), because what was read
    // would be lost.
    let room = match out.borrow().room() {
        Ok(room) => room,
        Err(e) => return crate::signal::sigpipe(Err(e)),
    };
    if room == 0 {
        return Err(would_block(out.borrow().nonblock()));
    }
    // From a regular file, copy a page a step up to the count (cp copies a
    // file in one call), but no more than Linux's most for one call, which a
    // sparse file's huge count would otherwise pass without end. From
    // anything else, copy one page.
    let regular =
        input.borrow().vnode().is_some_and(|vnode| matches!(vnode.borrow().body, Body::File(_)));
    let most = if regular { MAX_RW_COUNT } else { PAGE };
    let limit = count.min(room as u64).min(most);
    let mut buf = [0u8; PAGE as usize];
    let at = |file: &OpenFileRef| file.borrow_mut().pos().map_or(0, |pos| *pos);
    let pos = if in_off == 0 { at(&input) } else { offset(user::read_struct(in_off)?)? };
    let mut end = if out_off == 0 { at(&out) } else { offset(user::read_struct(out_off)?)? };
    // Only a stream out may take less than it is given (a file or
    // /dev/null takes all), so only then is a pipe in peeked at first.
    let may_cut = out.borrow().is_stream();
    let mut written = 0;
    while written < limit {
        let len = (limit - written).min(PAGE) as usize;
        let peeked = if may_cut { input.borrow().peek(&mut buf[..len]) } else { None };
        let peeks = peeked.is_some();
        let read = match peeked {
            Some(read) => read,
            None => input.borrow_mut().read_at(&mut buf[..len], Some(pos + written)),
        };
        // A read or a write error, once some bytes moved, is the next
        // call's, as a writev's.
        let step = match read {
            Ok(n) => out.borrow_mut().write_at(&buf[..n as usize], Some(end)),
            Err(error) => Err(error),
        };
        let (n, at) = match step {
            Err(_) if written > 0 => break,
            step => step?,
        };
        if peeks {
            input.borrow_mut().read_at(&mut buf[..n as usize], None)?; // what went, taken
        }
        written += n;
        end = at + n; // past an O_APPEND write's end
        if n < len as u64 {
            break;
        }
    }
    let moved = |file: &OpenFileRef, at| {
        if let Some(pos) = file.borrow_mut().pos() {
            *pos = at;
        }
    };
    match out_off {
        0 => moved(&out, end),
        _ => user::write_struct(out_off, &end)?,
    }
    match in_off {
        0 => moved(&input, pos + written),
        _ => user::write_struct(in_off, &(pos + written))?,
    }
    Ok(written)
}

/// readv and writev (`io` is read or write), and, from `at`, which moves
/// on past each buffer, preadv and pwritev. Each buffer is done in turn,
/// as Linux does, and a short transfer ends the call (a socket takes what
/// it can). An error once some bytes moved is left for the next call, so
/// that they don't move twice when a blocked call restarts; so a read that
/// would block ends a readv that read some, as musl's stdio reads.
pub fn vectored(fd: u64, iov: u64, count: u64, at: Option<u64>, io: Io) -> Result<u64> {
    // Checked before the iovecs are read, as Linux checks it.
    let mut at = at.map(offset).transpose()?;
    let mut total = 0;
    for v in user::iovecs(iov, count as usize, EINVAL)? {
        let n = match io(fd, v.iov_base as u64, v.iov_len, at) {
            Err(_) if total > 0 => break,
            r => r?,
        };
        total += n;
        if let Some(off) = &mut at {
            *off += n;
        }
        if n < v.iov_len {
            break;
        }
    }
    Ok(total)
}
type Io = fn(u64, u64, u64, Option<u64>) -> Result<u64>;

/// preadv2 and pwritev2 (`io` is read or write): preadv and pwritev, with
/// no flags. An offset of -1 (use the file's position) hasn't been needed
/// yet.
pub fn vectored2(fd: u64, iov: u64, count: u64, at: u64, flags: u64, io: Io) -> Result<u64> {
    if flags != 0 || at as i64 == -1 {
        return Err(missing!(ENOSYS, "preadv2 or pwritev2 flags {flags:#x} or position -1"));
    }
    vectored(fd, iov, count, Some(at), io)
}

// ## Directory entries

/// Positions 0 and 1 are "." and "..", then the entries in order.
const DOTS: u64 = 2;
/// Where a getdents64 record's name starts, after its fixed fields.
const D_NAME: usize = offset_of!(linux_dirent64, d_name);

pub fn getdents64(fd: u64, buf: u64, len: u64) -> Result<u64> {
    let file = fd::hold(fd)?;
    let dir = file.borrow().vnode().ok_or(ENOTDIR)?.clone();
    // Not 0 for ".": glibc's readdir skips those, as deleted. Read before
    // the listing borrows the directory (the root is its own parent).
    let (dir_ino, parent_ino) = (dir.borrow().ino, fs::parent(&dir).borrow().ino);
    // /proc/self/fd's: the fds open as it is read, as Linux lists them
    // (this one among them, so before it is borrowed for writing).
    let n = dir.borrow();
    let links = pseudo::listing(&n);
    let names = match (&links, &n.body) {
        (Some(links), _) => links,
        (None, Body::Dir(names)) => names,
        _ => return Err(ENOTDIR),
    };
    let f = &mut *file.borrow_mut();
    let Backing::Dir { pos, last_name, .. } = &mut f.backing else { unreachable!("a directory") };
    // The buffer checked first: an EFAULT returns with the name in place.
    let out = user::bytes_mut(buf, len as usize)?;
    // Going on where it was; else from the start, to the position sought.
    let mut last = last_name.take();
    let skip = if last.is_some() { 0 } else { pos.saturating_sub(DOTS) as usize };
    let mut rest = names.list(n.image_dirents(), last.as_deref()).skip(skip);
    let mut used = 0;
    let mut given = None;
    let full = loop {
        let (name, ino, ty) = match *pos {
            0 => (&b"."[..], dir_ino, S_IFDIR),
            1 => (&b".."[..], parent_ino, S_IFDIR),
            _ => match rest.next() {
                Some(next) => next,
                None => break false,
            },
        };
        // The name ends in a NUL, and records are padded to 8 bytes.
        let reclen = (D_NAME + name.len() + 1).next_multiple_of(8);
        if used + reclen > out.len() {
            break true;
        }
        put_dirent64(&mut out[used..used + reclen], ino, *pos + 1, ty, name);
        used += reclen;
        *pos += 1;
        if *pos > DOTS {
            given = Some(name);
        }
    };
    if let Some(name) = given {
        last = Some(name.into());
    }
    *last_name = last;
    if full && used == 0 { Err(EINVAL) } else { Ok(used as u64) }
}

/// One getdents64 record (struct linux_dirent64) filling `rec`: `next` is
/// the position after it, `ty` the file's mode's `S_IFMT` bits.
fn put_dirent64(rec: &mut [u8], ino: u64, next: u64, ty: u32, name: &[u8]) {
    let reclen = rec.len() as u16;
    rec.fill(0);
    rec[offset_of!(linux_dirent64, d_ino)..][..8].copy_from_slice(&ino.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_off)..][..8].copy_from_slice(&next.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_reclen)..][..2].copy_from_slice(&reclen.to_le_bytes());
    // DT_* is the S_IFMT type shifted down to the low bits.
    let dt = ty >> S_IFMT.trailing_zeros();
    rec[offset_of!(linux_dirent64, d_type)] = dt as u8;
    rec[D_NAME..][..name.len()].copy_from_slice(name);
}

// ## Metadata

pub fn fstat(fd: u64, buf: u64) -> Result<u64> {
    user::write_struct(buf, &fd::hold(fd)?.borrow().stat())?;
    Ok(0)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> Result<u64> {
    user::write_struct(buf, &stat_of(&fs::vnode_at(dirfd, path, flags)?))?;
    Ok(0)
}

/// stat's information in statx's form (all it asks for, and no more).
pub fn statx(dirfd: u64, path: u64, flags: u64, buf: u64) -> Result<u64> {
    let vnode = fs::vnode_at(dirfd, path, flags)?;
    let st = stat_of(&vnode);
    let time =
        |secs, nsec| statx_timestamp { tv_sec: secs as i64, tv_nsec: nsec as u32, __reserved: 0 };
    // SAFETY: a C struct of integers: all zeros is a value.
    let mut x: statx = unsafe { core::mem::zeroed() };
    x.stx_mask = STATX_BASIC_STATS;
    x.stx_attributes_mask = STATX_ATTR_NODUMP as u64;
    if vnode.borrow().is_as_image() {
        x.stx_attributes = STATX_ATTR_NODUMP as u64;
    }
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
    // A device's number is major << 8 | minor (pty.rs's `TERMINAL_RDEV`).
    let rdev = st.st_rdev as u32;
    x.stx_rdev_major = rdev >> MINOR_BITS;
    x.stx_rdev_minor = rdev & ((1 << MINOR_BITS) - 1);
    user::write_struct(buf, &x)?;
    Ok(0)
}

/// The bits of a device number's minor (`statx`).
const MINOR_BITS: u32 = 8;

/// File system statistics: a tmpfs-like answer, the same everywhere, as
/// x86-64's struct statfs (fifteen 8-byte words): 4 GiB in 4 KiB blocks,
/// half of them free. Made by data/make.sh.
const STATFS: &[u8; 120] = include_bytes!("../data/statfs.bin");

/// statfs: one answer for every file system; the path only has to exist.
pub fn statfs(path: u64, buf: u64) -> Result<u64> {
    lookup_at(AT_FDCWD as u64, user::path(path)?, true)?;
    write_statfs(buf)
}

pub fn fstatfs(fd: u64, buf: u64) -> Result<u64> {
    fd::hold(fd)?;
    write_statfs(buf)
}

fn write_statfs(buf: u64) -> Result<u64> {
    user::write_struct(buf, STATFS)?;
    Ok(0)
}

/// syncfs: nothing to persist, once the fd is there.
pub fn syncfs(fd: u64) -> Result<u64> {
    fd::hold(fd)?;
    Ok(0)
}

/// faccessat, and faccessat2 with `flags`. We run as root: only execute
/// permission can be missing. AT_EACCESS changes nothing, because no ids
/// are checked (glibc's eaccess asks for it); the other flags are logged.
pub fn faccessat(dirfd: u64, path: u64, mode: u64, flags: u64) -> Result<u64> {
    if flags & !(AT_EACCESS as u64) != 0 {
        missing!("faccessat2's flags {flags:#x}");
    }
    let m = lookup_at(dirfd, user::path(path)?, true)?.borrow().mode();
    if mode as u32 & X_OK != 0 && m & S_IFMT != S_IFDIR && m & 0o111 == 0 {
        return Err(EACCES);
    }
    Ok(0)
}

/// The block stat reports, ext4's: st_blksize, a directory's size, and
/// what st_blocks counts in.
const BLOCK: u64 = 4096;

/// What stat says of the file numbered `ino`, a device's number `rdev`.
fn stat(ino: u64, of: &Stat, rdev: u32) -> stat {
    // SAFETY: a C struct of integers: all zeros is a value.
    let mut st: stat = unsafe { core::mem::zeroed() };
    st.st_dev = 1;
    st.st_ino = ino;
    let perm = fs::perm_at(of.perm_index);
    let ty = perm.mode & S_IFMT;
    st.st_nlink = of.nlink as _;
    st.st_mode = perm.mode as _;
    st.st_uid = perm.uid as _;
    st.st_gid = perm.gid as _;
    st.st_blksize = BLOCK as _;
    if ty == S_IFCHR {
        st.st_rdev = rdev as _;
    }
    let secs = of.mtime.div_euclid(SEC as i64);
    let nsec = of.mtime.rem_euclid(SEC as i64);
    (st.st_atime, st.st_mtime, st.st_ctime) = (secs as _, secs as _, secs as _);
    (st.st_atime_nsec, st.st_mtime_nsec, st.st_ctime_nsec) = (nsec as _, nsec as _, nsec as _);
    // A directory's size is a block's, as ext4's (its vnode's `size` is
    // its image inode's count of children, which nothing reads).
    st.st_size = if ty == S_IFDIR { BLOCK as _ } else { of.size as _ };
    // Blocks of 512 bytes, as allocated in 4 KiB ones (a short symlink's
    // target is kept in its vnode): ls -l's total counts them.
    if ty != S_IFLNK {
        st.st_blocks = ((st.st_size as u64).div_ceil(BLOCK) * (BLOCK / 512)) as _;
    }
    st
}

/// What stat says of `vnode`. /proc's files have no size, as on Linux, and
/// /proc/self/task's link count is 2 plus one per thread; an anon file's stat
/// is its fstat.
fn stat_of(vnode: &VnodeRef) -> stat {
    let n = vnode.borrow();
    let rdev = match n.body {
        Body::Dev(rdev) => rdev,
        Body::Terminal(ref pty) => crate::pty::rdev(pty),
        Body::Anon(ref file) => return file.borrow().stat(),
        _ => 0,
    };
    let mut st = stat(n.ino, &n.stat, rdev);
    if let Body::Proc(file) = n.body {
        pseudo::proc_stat(file, &mut st);
    }
    st
}
