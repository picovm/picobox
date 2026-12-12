//! Files' syscalls. Open files: opening, reading and writing, seeking,
//! a directory's entries. Then a file's metadata, by path or fd (stat,
//! access, statfs). The syscalls that change a file's names or metadata
//! are in fs.rs, beside the tree; the fd table is in fd.rs.
//!
//! An open file's operations (`OpenFile`'s read_at, write_at, ready,
//! unread, room) each match once on its `Target`, and what each does is
//! with its type: an object's, a VMM channel's (fd 0 to 2) in vmm.rs, a
//! pipe's `PipeEnd` in pipe.rs, a socket's in socket.rs, a terminal's in
//! pty.rs, an eventfd's and an epoll's in poll.rs; a tree file's then on
//! its inode's `Body`: a regular file's `Inode` methods over its `Pages` in
//! fs.rs, a device's `dev_read` in pseudo.rs.
//!
//! Sections, in order:
//! - Open files: `OpenFile`, its `Target`, and what each kind does.
//! - Opening: `openat`.
//! - Reading and writing: read, write, their vectored and positioned
//!   forms, `lseek`, the truncates, `splice`.
//! - Directory entries: `getdents64`.
//! - Metadata: `stat` and its kin, `statfs`, `faccessat`.

use crate::fd::{self, install};
use crate::frame::PAGE;
use crate::fs::{self, Body, Found, InodeRef, inode_at};
use crate::pipe::PipeEnd;
use crate::poll::{Epoll, EventFd};
use crate::pseudo::{self, ProcNode};
use crate::pty::PtyEnd;
use crate::time::SEC;
use crate::{Global, Result, hypercall, socket, user, would_block};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::mem::offset_of;
use kernook_abi::*;
use kernook_image::tree::{Perm, Stat};
use kernook_image::{DEV_PTMX, DEV_TTY};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## Open files

/// An open file: what it is of, with that kind's own state, and the flags
/// every kind has.
pub struct OpenFile {
    pub target: Target,
    pub flags: u32,
}

// An open file is made per open, and fits in 48 bytes (`last_name` boxed).
const _: () = assert!(size_of::<OpenFile>() <= 48);

/// What an open file is of: a file of the tree, or an object no path
/// names, which has no inode, no dinode, and no inode number. Which, a
/// file or a directory, is fixed at the open.
pub enum Target {
    /// A file of the tree that isn't a directory, at its position `pos`.
    File {
        inode: InodeRef,
        pos: u64,
    },
    /// A directory: its listing's position (".", "..", then its entries),
    /// and the last name getdents64 gave, in order of name, so it goes on
    /// after that name though names were removed meanwhile (`rm -r`
    /// deleting as it reads); none once lseek moves it.
    Dir {
        inode: InodeRef,
        pos: u64,
        last_name: Option<Box<[u8]>>,
    },
    /// The VMM's stdin (fd 0 at boot, `fd::init`) as the request it names
    /// gives it: 0, all of it (a run's, or pid 1's); a served command's,
    /// its request's (`serve.rs`).
    Stdin(u32),
    /// A VMM output channel's end (STDOUT or STDERR): fd 1's and 2's.
    Stdio(u32),
    /// A pipe's end (pipe2's, or a named pipe's opened).
    Pipe(PipeEnd),
    /// An internet socket, or a Unix one (a socketpair's end too).
    Socket(socket::SocketRef),
    /// A pseudo-terminal's end: its master, or its terminal.
    Pty(PtyEnd),
    EventFd(EventFd),
    Epoll(Epoll),
}

pub type OpenFileRef = Rc<RefCell<OpenFile>>;

pub fn open_file(target: Target, flags: u32) -> OpenFileRef {
    Rc::new(RefCell::new(OpenFile { target, flags }))
}

/// The last number given a pipe or a socket (`object_ino`). Counted, not
/// its address: a run's numbers, and so its journal, don't depend on the
/// heap's layout, and no kernel address shows. From 2^32, past any tree
/// file's (`fs::Fs.next_ino` counts from the image's inodes).
static OBJECT_INO: Global<u64> = Global::new(1 << 32);

/// An eventfd's and an epoll's number: Linux's anonymous inode's, one for
/// them all.
const ANON_INO: u64 = u64::MAX;
/// Stdio's channel 0's number, channel N's N less.
const STDIO_INO: u64 = u64::MAX - 1;

/// A new pipe's or socket's number, its own for its life.
pub fn object_ino() -> u64 {
    *OBJECT_INO.get() += 1;
    *OBJECT_INO.get()
}

impl OpenFile {
    /// The file of the tree it is of; none for an object.
    pub fn inode(&self) -> Option<&InodeRef> {
        match &self.target {
            Target::File { inode, .. } | Target::Dir { inode, .. } => Some(inode),
            _ => None,
        }
    }

    /// Its position, a file's or a directory's; none for a stream.
    fn pos(&mut self) -> Option<&mut u64> {
        match &mut self.target {
            Target::File { pos, .. } | Target::Dir { pos, .. } => Some(pos),
            _ => None,
        }
    }

    /// What fstat says: a tree file's stat, or an object's.
    pub fn stat(&self) -> stat {
        match &self.target {
            Target::File { inode, .. } | Target::Dir { inode, .. } => stat_of(inode),
            _ => {
                let (ino, st, rdev) = self.object_stat();
                stat(ino, &st, rdev)
            }
        }
    }

    /// An object's number, stat, and device number, as its fstat says them, made from its
    /// target: a channel a pipe of its own, as stdio's pipes are under
    /// docker; a pipe's end its pipe's; a socket its own; a terminal's end a
    /// character device's; an eventfd or an epoll Linux's anonymous inode,
    /// one number for them all. One name, no size, time 0. The numbers are
    /// `object_ino`'s, or near `u64::MAX` (ANON_INO, STDIO_INO), so none
    /// meets a tree file's.
    fn object_stat(&self) -> (u64, Stat, u32) {
        // A device's number is a terminal's alone.
        let (ino, mode, rdev) = match &self.target {
            Target::Stdin(_) => (STDIO_INO - STDIN as u64, S_IFIFO | 0o600, 0),
            Target::Stdio(channel) => (STDIO_INO - *channel as u64, S_IFIFO | 0o600, 0),
            // Its pipe's, which both its ends have, as Linux's.
            Target::Pipe(ends) => (ends.pipe().borrow().ino, S_IFIFO | 0o600, 0),
            // Its own, as Linux's sockfs gives each socket an inode.
            Target::Socket(socket) => (socket.borrow().ino, S_IFSOCK | 0o777, 0),
            // A terminal's its /dev/pts/N's, a master's its pipe's (pty.rs).
            Target::Pty(end) => (end.ino(), S_IFCHR | 0o620, end.rdev),
            Target::EventFd(_) | Target::Epoll(_) => (ANON_INO, S_IFREG | 0o600, 0),
            Target::File { .. } | Target::Dir { .. } => unreachable!("a file of the tree"),
        };
        // Root's, as its index in the perms.
        let perm = fs::perm_index(Perm { mode, uid: 0, gid: 0 });
        (ino, Stat { perm, nlink: 1, ..Stat::default() }, rdev)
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

    /// Read into `out`, a regular file from `at`, or from its position,
    /// moved on (other kinds have no position): the bytes read.
    fn read_at(&mut self, out: &mut [u8], at: Option<u64>) -> Result<u64> {
        if !self.readable() {
            return Err(EBADF);
        }
        let nonblock = self.nonblock();
        let (file, pos) = match &mut self.target {
            Target::File { inode, pos } => (&*inode, pos),
            Target::Dir { .. } => return Err(EISDIR),
            // No bytes asked: 0 at once, as Linux's pipe_read, not a wait
            // for input (nor, for stdin, a READ on STDIN journaled).
            Target::Stdin(_) | Target::Pipe(_) if out.is_empty() => return Ok(0),
            Target::Stdin(request) => return Ok(crate::serve::stdin_read(*request, out)? as u64),
            Target::Stdio(_) => return Ok(0), // stdout's or stderr's, reopened to read
            Target::Pipe(ends) => return Ok(ends.recv(out, nonblock, 0, false)?.0 as u64),
            Target::Socket(socket) => return Ok(socket::recv(socket, out, nonblock, 0)?.len),
            Target::Pty(end) => return Ok(end.read(out, nonblock)? as u64),
            Target::EventFd(eventfd) => return Ok(eventfd.read(out, nonblock)? as u64),
            Target::Epoll(_) => return Err(EINVAL),
        };
        pseudo::make_maps(file)?;
        let start = at.unwrap_or(*pos);
        let inode = file.borrow();
        let n = match inode.body {
            Body::File(_) => {
                drop(inode); // fs::read borrows it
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

    /// Write `bytes` at `at`, or at its position, moved on past them (a
    /// regular file's; its end with O_APPEND, a pwrite's too, as Linux's):
    /// the bytes taken, and where they went.
    fn write_at(&mut self, bytes: &[u8], at: Option<u64>) -> Result<(u64, u64)> {
        if !self.writable() {
            return Err(EBADF);
        }
        let (nonblock, append) = (self.nonblock(), self.flags & O_APPEND != 0);
        let (file, pos) = match &mut self.target {
            Target::File { inode, pos } => (&*inode, pos),
            // Dropped: stdin's reopened to write (/proc/self/fd/0).
            Target::Stdin(_) => return Ok((bytes.len() as u64, 0)),
            Target::Stdio(channel) => {
                let stream = if *channel == STDOUT { Stream::Stdout } else { Stream::Stderr };
                // A WRITE at a time, none after one that absorbed a fault:
                // a huge buffer over a gap would go out as zeros without end.
                for chunk in bytes.chunks(MAX_WRITE).take_while(|_| !user::absorbed()) {
                    hypercall::output(stream, chunk);
                }
                return Ok((bytes.len() as u64, 0));
            }
            // SIGPIPE if no reader is left (a socket's is `socket::send`'s,
            // which may not want it).
            Target::Pipe(ends) => {
                let sent = ends.send(bytes, Vec::new(), nonblock).map(|n| n as u64);
                return Ok((crate::signal::sigpipe(sent)?, 0));
            }
            Target::Socket(socket) => {
                return Ok((socket::send(socket, nonblock, bytes, &[], Vec::new(), 0)?, 0));
            }
            Target::Pty(end) => return Ok((end.write(bytes, nonblock)? as u64, 0)),
            Target::EventFd(eventfd) => return Ok((eventfd.write(bytes)? as u64, 0)),
            // A directory isn't open to write (`openat`'s EISDIR).
            Target::Dir { .. } | Target::Epoll(_) => return Err(EINVAL),
        };
        let start = at.unwrap_or(*pos);
        let inode = file.borrow();
        let off = match inode.body {
            Body::File(_) if append => inode.stat.size,
            Body::File(_) => start,
            Body::Dev(_) => return Ok((bytes.len() as u64, start)), // dropped
            // A symlink with O_PATH.
            _ => return Err(EINVAL),
        };
        drop(inode); // fs::write borrows it
        let n = fs::write(file, off, bytes)? as u64;
        // pwrite's and splice's `at` leaves the file's own position where it was.
        if at.is_none() {
            *pos = off + n;
        }
        Ok((n, off))
    }

    /// What the file is ready for, as POLL* bits (the same values as
    /// EPOLL*); anything but a pipe, a socket, a terminal, an eventfd, or
    /// an epoll (`Epoll::ready`) is always ready. A host socket's comes from its poll's `net::ask`.
    pub fn ready(&self) -> u32 {
        let ((read, write), extra) = match &self.target {
            Target::Pipe(ends) | Target::Pty(PtyEnd { pipes: ends, .. }) => self.ends_ready(ends),
            Target::Socket(socket) => socket::ready(socket),
            Target::EventFd(eventfd) => (eventfd.ready(), 0),
            Target::Epoll(epoll) => ((epoll.ready(0), false), 0),
            _ => ((true, true), 0),
        };
        let readable = if read && self.readable() { POLLIN } else { 0 };
        let writable = if write && self.writable() { POLLOUT } else { 0 };
        readable | writable | extra
    }

    /// What a pipe's ends are ready for, and POLLERR for a write end with no
    /// reader left.
    fn ends_ready(&self, ends: &PipeEnd) -> ((bool, bool), u32) {
        let broken = ends.broken() && self.writable();
        // A read end with no writer left polls POLLHUP, and POLLIN only
        // while bytes are left (Linux's pipe_poll): subprocess and asyncio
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
        match &self.target {
            Target::Pipe(ends) | Target::Pty(PtyEnd { pipes: ends, .. }) => ends.events(),
            Target::Socket(socket) => socket::events(socket),
            Target::EventFd(eventfd) => eventfd.writes.get(),
            _ => 0,
        }
    }

    /// The host channel a poll of the file asks about (`net::ask`),
    /// if any.
    pub fn channel(&self) -> Option<u32> {
        match &self.target {
            Target::Socket(socket) => socket::channel(socket),
            _ => None,
        }
    }

    /// What a read would get now (FIONREAD): from a pipe, or a socket
    /// connected in the guest; ENOTTY from anything else (glibc's resolver
    /// asks a UDP socket, and copes).
    pub fn unread(&self) -> Result<usize> {
        match &self.target {
            Target::Pipe(ends) | Target::Pty(PtyEnd { pipes: ends, .. }) => Ok(ends.unread()),
            Target::Socket(socket) => socket::unread(socket).ok_or(ENOTTY),
            _ => Err(ENOTTY),
        }
    }

    /// How much a write may put in now: a pipe's or a socket's room, and
    /// no limit for anything else.
    fn room(&self) -> usize {
        match &self.target {
            Target::Pipe(ends) | Target::Pty(PtyEnd { pipes: ends, .. }) => ends.room(),
            Target::Socket(socket) => socket::room(socket),
            _ => usize::MAX,
        }
    }

    /// Whether the file is a stream, which splice's offsets can't name: a
    /// pipe, a socket, or a terminal.
    fn is_stream(&self) -> bool {
        matches!(self.target, Target::Pipe(_) | Target::Socket(_) | Target::Pty(_))
    }
}

/// The inode a walk ends at for `file`: its file of the tree, or for an
/// object one made for the walk (`fs::object_inode`), whose stat is its
/// fstat.
pub fn as_inode(file: &OpenFileRef) -> InodeRef {
    let f = file.borrow();
    if let Some(inode) = f.inode() {
        return inode.clone();
    }
    let (ino, stat, _) = f.object_stat();
    fs::object_inode(ino, stat, file.clone())
}

// ## Opening

/// open: the file at `path`, made if missing with O_CREAT, as `flags` ask.
pub fn openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> Result<u64> {
    let flags = flags as u32;
    let inode = find_or_create(dirfd, user::path(path)?, flags, mode as u32)?;
    // Kept as F_GETFL gives them: without open's own, with O_LARGEFILE, as
    // Linux's.
    let kept = flags & !(O_CREAT | O_EXCL | O_NOCTTY | O_TRUNC | O_CLOEXEC) | O_LARGEFILE;
    let cloexec = flags & O_CLOEXEC != 0;
    // Some files open as another: a named pipe as an end of its pipe;
    // /dev/ptmx as a new pseudo-terminal's master, /dev/pts/N as its
    // terminal, /dev/tty as the caller's controlling one (pty.rs).
    let object = match &mut inode.borrow_mut().body {
        Body::Fifo(_) if flags & O_DIRECTORY != 0 => return Err(ENOTDIR),
        Body::Fifo(pipe) => Some(Target::Pipe(crate::pipe::open_fifo(pipe, flags))),
        Body::Dev(DEV_PTMX) => Some(Target::Pty(crate::pty::open_master()?)),
        Body::Dev(DEV_TTY) => Some(Target::Pty(crate::pty::open_tty()?)),
        Body::Terminal(pty, _) => Some(Target::Pty(crate::pty::open_terminal(pty)?)),
        // /proc/self/fd/N of an object: a channel's (/dev/stdout) opens it
        // again, a pipe's end a new end of its pipe as the open asks (a
        // write end's to read too, as Linux's), a terminal's its terminal;
        // a socket's, an eventfd's, or an epoll's doesn't, as Linux's.
        Body::Object(file) => Some(match &file.borrow().target {
            Target::Stdin(request) => Target::Stdin(*request),
            Target::Stdio(c) => Target::Stdio(*c),
            Target::Pipe(ends) => Target::Pipe(crate::pipe::open_end(ends.pipe(), flags)),
            Target::Pty(end) => Target::Pty(end.reopen()?),
            Target::Socket(_) => return Err(ENXIO), // as Linux's
            _ => return Err(EACCES),
        }),
        _ => None,
    };
    if let Some(object) = object {
        return install(open_file(object, kept), 0, cloexec);
    }
    let writable = flags & O_ACCMODE != O_RDONLY;
    let dir = fs::is_dir(&inode);
    let mut n = inode.borrow_mut();
    match &mut n.body {
        // Found itself only with O_NOFOLLOW, and opened so only with
        // O_PATH (glibc's fchmodat with AT_SYMLINK_NOFOLLOW: GNU tar -x).
        Body::Symlink(_) if flags & O_PATH == 0 => return Err(ELOOP),
        _ if dir && writable => return Err(EISDIR),
        _ if flags & O_DIRECTORY != 0 && !dir => return Err(ENOTDIR),
        // A Unix socket's file (bind's) opens as nothing, as Linux's.
        Body::Socket(_) => return Err(ENXIO),
        Body::File(_) if writable && flags & O_TRUNC != 0 => n.truncate(0)?,
        _ => {}
    }
    drop(n);
    let target = if dir {
        Target::Dir { inode, pos: 0, last_name: None }
    } else {
        Target::File { inode, pos: 0 }
    };
    install(open_file(target, kept), 0, cloexec)
}

/// The file at `path`, or with O_CREAT, if missing, a new empty one
/// (EEXIST if it was there with O_EXCL; EISDIR for a directory, as
/// Linux's), where it is a dangling symlink at its target (Django's
/// FileSystemStorage saves through one, retrying for as long as it gets
/// EEXIST: django-16493), but with O_EXCL, whose name is the link's.
fn find_or_create(dirfd: u64, path: &[u8], flags: u32, mode: u32) -> Result<InodeRef> {
    if flags & O_CREAT == 0 {
        return inode_at(dirfd, path, flags & O_NOFOLLOW == 0);
    }
    // A file is no directory, there or not, as Linux has it.
    if path.ends_with(b"/") {
        return Err(EISDIR);
    }
    let mode = S_IFREG | fd::umasked(mode);
    let excl = flags & O_EXCL != 0;
    fs::walk_at(dirfd, path, flags & (O_EXCL | O_NOFOLLOW) == 0, |w| match &w.found {
        Some(found) if !excl && found.is_dir() => Err(EISDIR),
        Some(_) if !excl => w.inode().ok_or(ENOENT),
        _ => fs::create(&w, mode, Body::EMPTY_FILE),
    })
}

/// The file behind `fd`, for mmap, and whether `fd` may write it.
pub fn mappable(fd: u64) -> Result<(InodeRef, bool)> {
    let f = fd::get(fd)?;
    let f = f.borrow();
    let inode = f.inode().ok_or(ENODEV)?;
    match (&inode.borrow().body, f.flags & O_ACCMODE) {
        (Body::File(_), O_RDONLY | O_RDWR) => Ok((inode.clone(), f.flags & O_ACCMODE == O_RDWR)),
        (Body::File(_), _) => Err(EACCES),
        _ => Err(ENODEV),
    }
}

// ## Reading and writing

/// read, or pread64 from `at` (the file's own position not moved).
pub fn read(fd: u64, buf: u64, len: u64, at: Option<u64>) -> Result<u64> {
    fd::get(fd)?.borrow_mut().read_at(user::bytes_mut(buf, len as usize)?, at)
}

/// write, or pwrite64 at `at` (as `read`).
pub fn write(fd: u64, buf: u64, len: u64, at: Option<u64>) -> Result<u64> {
    Ok(fd::get(fd)?.borrow_mut().write_at(user::bytes(buf, len as usize)?, at)?.0)
}

/// An offset a call is given, which must not be negative (as a signed
/// one), as Linux's.
pub fn offset(off: u64) -> Result<u64> {
    if (off as i64) < 0 { Err(EINVAL) } else { Ok(off) }
}

pub fn lseek(fd: u64, off: u64, whence: u64) -> Result<u64> {
    let f = fd::get(fd)?;
    let mut f = f.borrow_mut();
    let (inode, pos, last_name) = match &mut f.target {
        Target::File { inode, pos } => (&*inode, pos, None),
        Target::Dir { inode, pos, last_name } => (&*inode, pos, Some(last_name)),
        _ => return Err(ESPIPE),
    };
    let n = inode.borrow();
    let size = match n.body {
        Body::File(_) => n.stat.size as i64,
        Body::Dir(_) => 0,
        // A /proc text not made yet, which a seek doesn't make: as Linux's
        // seq_file, no end to seek from (Python's open asks where it is).
        Body::Proc(ProcNode::Maps) if whence as u32 == SEEK_END => return Err(EINVAL),
        Body::Proc(ProcNode::Maps) => 0,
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
    let f = fd::get(fd)?;
    let f = f.borrow();
    let mut inode = f.inode().ok_or(EINVAL)?.borrow_mut();
    match &mut inode.body {
        Body::File(_) if f.writable() => inode.truncate(len)?,
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// truncate(2): `ftruncate` of the file a path names, a symlink followed.
pub fn truncate(path: u64, len: u64) -> Result<u64> {
    let inode = fs::inode_at(AT_FDCWD as u64, user::path(path)?, true)?;
    let mut inode = inode.borrow_mut();
    match inode.body {
        Body::File(_) => inode.truncate(len).map(|_| 0),
        Body::Dir(_) => Err(EISDIR),
        _ => Err(EINVAL),
    }
}

/// Copy between fds, as read + write, with no pipe needed at either end,
/// unlike Linux (GNU grep splices into /dev/null). An offset, if not NULL,
/// stands for that file's position and moves on. A file's position moves
/// by what was written; a pipe's bytes are gone even if the write fails.
pub fn splice(input: u64, in_off: u64, out: u64, out_off: u64, count: u64) -> Result<u64> {
    let (out, input) = (fd::get(out)?, fd::get(input)?);
    if (in_off != 0 && input.borrow().is_stream()) || (out_off != 0 && out.borrow().is_stream()) {
        return Err(ESPIPE);
    }
    if !out.borrow().writable() {
        return Err(EBADF);
    }
    if count == 0 {
        return Ok(0);
    }
    // No more than a pipe out has room for: what was read would be lost.
    let room = out.borrow().room();
    if room == 0 {
        return Err(would_block(out.borrow().nonblock()));
    }
    let mut buf = [0u8; PAGE as usize];
    let len = (count as usize).min(buf.len()).min(room);
    let at = |file: &OpenFileRef| file.borrow_mut().pos().map_or(0, |pos| *pos);
    let pos = if in_off == 0 { at(&input) } else { offset(user::read_struct(in_off)?)? };
    let n = input.borrow_mut().read_at(&mut buf[..len], Some(pos))?;
    let bytes = &buf[..n as usize];
    let to = if out_off == 0 { at(&out) } else { offset(user::read_struct(out_off)?)? };
    let (written, to) = out.borrow_mut().write_at(bytes, Some(to))?;
    let moved = |file: &OpenFileRef, at| {
        if let Some(pos) = file.borrow_mut().pos() {
            *pos = at;
        }
    };
    match out_off {
        0 => moved(&out, to + written),
        _ => user::write_struct(out_off, &(to + written))?,
    }
    match in_off {
        0 => moved(&input, pos + written),
        _ => user::write_struct(in_off, &(pos + written))?,
    }
    Ok(written)
}

/// readv and writev (`io` read or write), and from `at`, moved on past
/// each buffer, preadv and pwritev. Each buffer in turn, as Linux does: a
/// short transfer ends the call (a socket takes what it can). An error
/// once some bytes moved is the next call's, so that they don't move twice
/// when a blocked call restarts; so a read that would block ends a readv
/// that read some, as musl's stdio reads.
pub fn vectored(fd: u64, iov: u64, count: u64, mut at: Option<u64>, io: Io) -> Result<u64> {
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

// ## Directory entries

/// Positions 0 and 1 are "." and "..", then the entries in order.
const DOTS: u64 = 2;
/// Where a getdents64 record's name starts, after its fixed fields.
const D_NAME: usize = offset_of!(linux_dirent64, d_name);

pub fn getdents64(fd: u64, buf: u64, len: u64) -> Result<u64> {
    let file = fd::get(fd)?;
    let dir = file.borrow().inode().ok_or(ENOTDIR)?.clone();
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
    let Target::Dir { pos, last_name, .. } = &mut f.target else { unreachable!("a directory") };
    // The buffer checked first: an EFAULT returns with the name in place.
    let out = user::bytes_mut(buf, len as usize)?;
    // Going on where it was; else from the start, to the position sought.
    let mut last = last_name.take();
    let skip = if last.is_some() { 0 } else { pos.saturating_sub(DOTS) as usize };
    let mut rest = names.list(n.lower_dentries(), last.as_deref()).skip(skip);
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
        dirent(&mut out[used..used + reclen], ino, *pos + 1, ty, name);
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
fn dirent(rec: &mut [u8], ino: u64, next: u64, ty: u32, name: &[u8]) {
    let reclen = rec.len() as u16;
    rec.fill(0);
    rec[offset_of!(linux_dirent64, d_ino)..][..8].copy_from_slice(&ino.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_off)..][..8].copy_from_slice(&next.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_reclen)..][..2].copy_from_slice(&reclen.to_le_bytes());
    rec[offset_of!(linux_dirent64, d_type)] = (ty >> 12) as u8; // DT_* is the S_IF* type, shifted
    rec[D_NAME..][..name.len()].copy_from_slice(name);
}

// ## Metadata

pub fn fstat(fd: u64, buf: u64) -> Result<u64> {
    user::write_struct(buf, &fd::get(fd)?.borrow().stat())?;
    Ok(0)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> Result<u64> {
    user::write_struct(buf, &stat_found(&found_at_flags(dirfd, path, flags)?))?;
    Ok(0)
}

/// stat's information in statx's form (all it asks for, and no more).
pub fn statx(dirfd: u64, path: u64, flags: u64, buf: u64) -> Result<u64> {
    let st = stat_found(&found_at_flags(dirfd, path, flags)?);
    let time =
        |secs, nsec| statx_timestamp { tv_sec: secs as i64, tv_nsec: nsec as u32, __reserved: 0 };
    // SAFETY: a C struct of integers: all zeros is a value.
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
    (x.stx_rdev_major, x.stx_rdev_minor) = (st.st_rdev as u32 >> 8, st.st_rdev as u32 & 0xff);
    user::write_struct(buf, &x)?;
    Ok(0)
}

/// File system statistics: a tmpfs-like answer, the same everywhere, as
/// x86-64's struct statfs (fifteen 8-byte words): 4 GiB in 4 KiB blocks,
/// half of them free. Made by data/make.sh.
const STATFS: &[u8; 120] = include_bytes!("../data/statfs.bin");

pub fn statfs(buf: u64) -> Result<u64> {
    user::write_struct(buf, STATFS)?;
    Ok(0)
}

/// We run as root: only execute permission can be missing.
pub fn faccessat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let m = fs::found_at(dirfd, user::path(path)?, true)?.mode();
    if mode as u32 & X_OK != 0 && m & S_IFMT != S_IFDIR && m & 0o111 == 0 {
        return Err(EACCES);
    }
    Ok(0)
}

/// What stat and statx describe: the file at `path` from `dirfd`, or
/// `dirfd`'s with AT_EMPTY_PATH and no path, its inode not made for an
/// image file none holds.
fn found_at_flags(dirfd: u64, path: u64, flags: u64) -> Result<Found> {
    let flags = flags as u32;
    let path = user::path(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return Ok(Found::Inode(as_inode(fd::file(dirfd)?)));
    }
    fs::found_at(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)
}

/// What stat says of what a walk found: an inode (`stat_of`), or an image
/// file none holds, from its dinode (a device's number its `off`).
fn stat_found(found: &Found) -> stat {
    match *found {
        Found::Inode(ref inode) => stat_of(inode),
        Found::Lower { ino, .. } => {
            let dinode = fs::dinode(ino);
            stat(found.ino(), &dinode.stat, dinode.off)
        }
    }
}

/// The block stat reports, ext4's: st_blksize, a directory's size, and
/// what st_blocks counts in.
const BLOCK: u64 = 4096;

/// What stat says of inode `ino`, a device's number `rdev`.
fn stat(ino: u64, of: &Stat, rdev: u32) -> stat {
    // SAFETY: a C struct of integers: all zeros is a value.
    let mut st: stat = unsafe { core::mem::zeroed() };
    st.st_dev = 1;
    st.st_ino = ino;
    let perm = fs::perm(of.perm);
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
    // A directory's size is a block's, as ext4's (its inode's `size` is
    // its children in the metadata).
    st.st_size = if ty == S_IFDIR { BLOCK as _ } else { of.size as _ };
    // Blocks of 512 bytes, as allocated in 4 KiB ones (a short symlink's
    // target is kept in its inode): ls -l's total counts them.
    if ty != S_IFLNK {
        st.st_blocks = ((st.st_size as u64).div_ceil(BLOCK) * 8) as _;
    }
    st
}

/// What stat says of `inode`: /proc's files have no size, as Linux's, and
/// /proc/self/task's link count is 2 and one per thread; an object's is its
/// fstat.
fn stat_of(inode: &InodeRef) -> stat {
    let n = inode.borrow();
    let rdev = match n.body {
        Body::Dev(rdev) | Body::Terminal(_, rdev) => rdev,
        Body::Object(ref file) => return file.borrow().stat(),
        _ => 0,
    };
    let mut st = stat(n.ino, &n.stat, rdev);
    if let Body::Proc(file) = n.body {
        pseudo::proc_stat(file, &mut st);
    }
    st
}
