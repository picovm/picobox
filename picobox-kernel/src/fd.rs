//! A process's fd table and working directory, and `ioctl` and `fcntl`
//! on an fd. As in Linux, a dup'd or inherited fd shares its open file
//! (and offset) with the original.
//!
//! Sections, in order:
//! - The fd table: open, close, and dup an fd.
//! - The working directory, root, and umask.
//! - fcntl and ioctl.
//! - Record locks (fcntl's), let go at a close.
//! - flock's locks, of the open file, let go at its last close.

use crate::file::{Backing, OpenFile, OpenFileRef, open_file};
use crate::fs::{self, VnodeRef};
use crate::task::{self, files};
use crate::wait::{self, BLOCK, Key};
use crate::{Result, Unchecked, uaccess};
use alloc::vec::Vec;
use core::mem::offset_of;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::*;
use picobox_abi::*;

// ## The fd table

/// The most fds a process can have open: Docker's hard RLIMIT_NOFILE
/// (wineserver holds one for every file its clients have open, 1,592 for
/// Firefox). The table grows as fds are opened.
pub const MAX_FDS: usize = 524_288;
/// Docker's soft RLIMIT_NOFILE, a process's at boot (`Files.nofile`).
const SOFT_FDS: usize = 1024;

#[derive(Clone)]
struct Fd {
    file: OpenFileRef,
    cloexec: bool,
}

/// A process's fd table, cwd, root, and umask (Linux's files and fs),
/// shared by its threads, copied by fork.
#[derive(Clone)]
pub struct Files {
    fds: Vec<Option<Fd>>,
    cwd: VnodeRef,
    root: VnodeRef,
    pub umask: u32,
    /// Its soft RLIMIT_NOFILE: an fd at or past it is EMFILE.
    pub nofile: usize,
}

/// The files of pid 1, our init: the VMM's channels as sockets
/// (`socket::boot_channel`), with fd 0 CONTROL (close-on-exec), and fds 1
/// and 2 stdout and stderr.
pub fn init() -> Files {
    let fd = |channel, cloexec| Some(Fd { file: crate::socket::boot_channel(channel), cloexec });
    let (control, stdout, stderr) = (Channel::CONTROL, Channel::STDOUT, Channel::STDERR);
    let root = fs::tree_root();
    Files {
        fds: vec![fd(control, true), fd(stdout, false), fd(stderr, false)],
        cwd: root.clone(),
        root,
        umask: 0o022,
        nofile: SOFT_FDS,
    }
}

pub fn close(fd: u64) -> Result<u64> {
    fds().get_mut(number(fd)).and_then(Option::take).ok_or(EBADF)?;
    Ok(0)
}

/// Close fds `first` through `last`. Python's subprocess
/// closes all but the child's fds this way, and a process's end closes all.
pub fn close_range(first: u32, last: u32) {
    let end = (last as usize + 1).min(fds().len());
    // Each file drops only once it is out of its slot, as in `install_at`,
    // and the table is taken afresh for each, because the drop may walk
    // /proc/self/fd, which takes the table.
    for fd in first as usize..end {
        drop(fds()[fd].take());
    }
}

pub fn dup3(fd: u64, new: u64, flags: u64) -> Result<u64> {
    let file = hold(fd)?;
    let new = number(new);
    if new >= files().nofile {
        return Err(EBADF);
    }
    if number(fd) == new {
        return Err(EINVAL);
    }
    install_at(new, file, flags as u32 & O_CLOEXEC != 0);
    Ok(new as u64)
}

/// dup2 onto the same fd changes nothing (its close-on-exec stays).
pub fn dup2(fd: u64, new: u64) -> Result<u64> {
    let to = number(new);
    if number(fd) == to {
        hold(fd)?;
        return Ok(to as u64);
    }
    dup3(fd, new, 0)
}

pub fn hold(fd: u64) -> Result<OpenFileRef> {
    Ok(slot(fd)?.file.clone())
}

/// fd's file, not held: for a call done with it before anything can close it.
pub fn file(fd: u64) -> Result<&'static OpenFileRef> {
    Ok(&slot(fd)?.file)
}

/// Put `file` at the lowest free fd >= `min`, if below the limit. `min`
/// is an int (F_DUPFD's), so the search can't overflow.
pub fn install(file: OpenFileRef, min: usize, cloexec: bool) -> Result<u64> {
    let Files { fds, nofile, .. } = files();
    let fd = (min..).find(|&i| fds.get(i).is_none_or(|f| f.is_none())).unwrap();
    if fd >= *nofile {
        return Err(EMFILE);
    }
    install_at(fd, file, cloexec);
    Ok(fd as u64)
}

/// Install both of `ends` with `install`, in turn, and write the two fds as
/// ints at `at` (pipe2's and socketpair's pair). If there is no fd for the
/// second, the first is closed again, because Linux makes neither.
pub fn install_pair<T>(at: u64, ends: [T; 2], install: impl Fn(T) -> Result<u64>) -> Result<u64> {
    let [first, second] = ends;
    let first = install(first)?;
    let second = install(second).inspect_err(|_| _ = close(first))?;
    uaccess::write_struct(at, &[first as u32, second as u32])?;
    Ok(0)
}

/// An fd for a new open file of `backing`, opened for `access`; `flags` may
/// have O_NONBLOCK and O_CLOEXEC, which are also socket's SOCK_NONBLOCK and
/// SOCK_CLOEXEC, eventfd2's EFD_NONBLOCK and EFD_CLOEXEC, inotify_init1's
/// IN_NONBLOCK and IN_CLOEXEC, and epoll_create1's EPOLL_CLOEXEC.
pub fn install_backing(backing: Backing, access: u32, flags: u32) -> Result<u64> {
    install(open_file(backing, access | flags & O_NONBLOCK), 0, flags & O_CLOEXEC != 0)
}

/// Each open fd and its file, in order (/proc/self/fd's entries).
pub fn open_fds() -> impl Iterator<Item = (usize, &'static OpenFileRef)> + Clone {
    fds().iter().enumerate().filter_map(|(n, fd)| Some((n, &fd.as_ref()?.file)))
}

/// Close the close-on-exec fds, each taken afresh, as in `close_range`.
pub fn close_on_exec() {
    for fd in 0..fds().len() {
        drop(fds()[fd].take_if(|f| f.cloexec));
    }
}

fn fds() -> &'static mut Vec<Option<Fd>> {
    &mut files().fds
}

/// fd's entry, if it is open.
fn slot(fd: u64) -> Result<&'static mut Fd> {
    fds().get_mut(number(fd)).and_then(Option::as_mut).ok_or(EBADF)
}

/// An fd as an index of the table. An fd is an int, so a register's
/// upper half is ignored (Chromium's shared memory leaves garbage there).
fn number(fd: u64) -> usize {
    fd as u32 as usize
}

/// Put `file` at `fd`, growing the table.
pub(crate) fn install_at(fd: usize, file: OpenFileRef, cloexec: bool) {
    let fds = fds();
    fds.resize(fds.len().max(fd + 1), None);
    // The old file drops only once it is out of its slot, because its drop
    // may walk /proc/self/fd/N (`Pty::drop`), which must find the new one.
    drop(fds[fd].replace(Fd { file, cloexec }));
}

// ## The working directory, root, and umask

pub fn umask(mask: u64) -> u64 {
    let old = core::mem::replace(&mut files().umask, mask as u32 & 0o777);
    old as u64
}

/// `mode`'s permission bits as a new file gets them, under the umask.
pub fn umasked(mode: u32) -> u32 {
    mode & 0o7777 & !files().umask
}

pub fn chdir(path: u64) -> Result<u64> {
    files().cwd = fs::as_dir(fs::lookup_at(AT_FDCWD as u64, uaccess::path(path)?, true)?)?;
    Ok(0)
}

pub fn fchdir(fd: u64) -> Result<u64> {
    // An anon file is no directory.
    let vnode = file(fd)?.borrow().vnode().cloned().ok_or(ENOTDIR)?;
    files().cwd = fs::as_dir(vnode)?;
    Ok(0)
}

/// chroot: `path` becomes where absolute paths start and `..` stops.
pub fn chroot(path: u64) -> Result<u64> {
    files().root = fs::as_dir(fs::lookup_at(AT_FDCWD as u64, uaccess::path(path)?, true)?)?;
    Ok(0)
}

/// getcwd: a path of any length (Linux's past PATH_MAX is ENAMETOOLONG).
pub fn getcwd(buf: u64, size: u64) -> Result<u64> {
    let mut path = fs::path_of(&cwd());
    path.push(0);
    if path.len() > size as usize {
        return Err(ERANGE);
    }
    uaccess::bytes_mut(buf, path.len())?.copy_from_slice(&path);
    Ok(path.len() as u64)
}

pub fn cwd() -> VnodeRef {
    files().cwd.clone()
}

/// Where the running process's paths start: `/` unless it chroot'ed.
pub fn root_dir() -> VnodeRef {
    files().root.clone()
}

// ## fcntl and ioctl

/// The type byte of a socket's own ioctls (<linux/sockios.h>).
const SOCK_IOC_TYPE: u32 = 0x89;

pub fn fcntl(fd: u64, cmd: u64, arg: u64) -> Result<u64> {
    let f = hold(fd)?;
    match cmd as u32 {
        // An int, as Linux takes it.
        F_DUPFD | F_DUPFD_CLOEXEC => install(f, arg as u32 as usize, cmd as u32 == F_DUPFD_CLOEXEC),
        F_GETFD => Ok(if slot(fd)?.cloexec { FD_CLOEXEC as u64 } else { 0 }),
        F_SETFD => set_cloexec(fd, arg as u32 & FD_CLOEXEC != 0),
        F_SETFL => {
            let mut f = f.borrow_mut();
            let settable = O_NONBLOCK | O_APPEND;
            f.flags = (f.flags & !settable) | (arg as u32 & settable);
            Ok(0)
        }
        F_GETFL => Ok(f.borrow().flags as u64),
        F_SETOWN => Ok(0),
        F_SETLK | F_SETLKW | F_GETLK => record_lock(&f.borrow(), cmd as u32, arg),
        // Open file descriptions' locks (systemd's) are always granted.
        F_OFD_SETLK | F_OFD_SETLKW => Ok(0),
        _ => Err(missing!(EINVAL, "fcntl {cmd}")),
    }
}

pub fn ioctl(fd: u64, req: u64, arg: u64) -> Result<u64> {
    let f = hold(fd)?;
    match req as u32 {
        FIOCLEX | FIONCLEX => set_cloexec(fd, req as u32 == FIOCLEX),
        FIONBIO => {
            let on = uaccess::read_struct::<u32>(arg)? != 0;
            let mut f = f.borrow_mut();
            f.flags = if on { f.flags | O_NONBLOCK } else { f.flags & !O_NONBLOCK };
            Ok(0)
        }
        // What a read would get now (the JDK's available() asks a pipe).
        FIONREAD => {
            let n = f.borrow().unread()?;
            uaccess::write_struct(arg, &(n as u32))?;
            Ok(0)
        }
        // Succeeds (as F_SETOWN does) though SIGIO is never sent: nginx
        // spawns no workers if it fails.
        FIOASYNC => Ok(0),
        _ => match &f.borrow().backing {
            Backing::Pty(end) => crate::pty::ioctl(end, req as u32, arg),
            // A socket's own requests, of network devices (socket.rs).
            Backing::Socket(_) if req as u32 >> 8 == SOCK_IOC_TYPE => {
                crate::netdev::device_ioctl(req as u32, arg)
            }
            // Only pseudo-terminals are terminals.
            _ => Err(missing!(ENOTTY, "ioctl {req:#x}")),
        },
    }
}

fn set_cloexec(fd: u64, cloexec: bool) -> Result<u64> {
    slot(fd)?.cloexec = cloexec;
    Ok(0)
}

// ## Record locks

/// A process's record lock (fcntl's) on bytes [start, end) of a file in the
/// tree, named by its inode number. It is held until the process unlocks it
/// or closes any fd of the file (`Fd`'s Drop; an exit closes them all), as
/// on Linux; SQLite's unix VFS is written around that first close.
#[derive(Clone, Copy)]
struct Lock {
    ino: u64,
    pid: u32,
    start: u64,
    end: u64,
    write: bool,
}

/// Sorted by inode number, so that a call looks at its file's run alone
/// (`run_of`).
static LOCKS: Unchecked<Vec<Lock>> = Unchecked::new(Vec::new());

/// Where file `ino`'s locks are in LOCKS.
fn run_of(locks: &[Lock], ino: u64) -> Range<usize> {
    locks.partition_point(|l| l.ino < ino)..locks.partition_point(|l| l.ino <= ino)
}

/// A close, or an exit's close, lets go of its process's record locks on
/// the file, and the file's F_SETLKW waiters look again. Every fd is
/// dropped in its own process (by a close, exec, or the process's end),
/// because a fork's copy belongs to the child.
impl Drop for Fd {
    fn drop(&mut self) {
        let locks = LOCKS.get();
        if locks.is_empty() {
            return;
        }
        let Some(ino) = self.file.borrow().vnode().map(|vnode| vnode.borrow().ino) else {
            return;
        };
        let pid = task::process().pid;
        let run = run_of(locks, ino);
        if locks.extract_if(run, |l| l.pid == pid).count() > 0 {
            wait::wake(Key::Ino(ino));
        }
    }
}

/// F_GETLK, F_SETLK, and F_SETLKW, of byte ranges as Linux's: SQLite
/// locks a byte or a range for each of its states, and `wineserver -k`
/// signals the pid that F_GETLK finds holding its server's lock. Another
/// process's lock in the way makes F_SETLKW wait until a lock on the file
/// is let go, by an unlock, a close, or an exit. A process's own locks
/// never conflict: a new one replaces what it held of its range. Touching
/// locks stay apart (Linux joins them), so F_GETLK may report one of
/// them. A file not of the tree is never locked. A type not one of the
/// three is EINVAL, as an unlock is to F_GETLK.
fn record_lock(f: &OpenFile, cmd: u32, arg: u64) -> Result<u64> {
    let mut asked: flock = uaccess::read_struct(arg)?;
    let l_type = asked.l_type as u32;
    let unlock = l_type == F_UNLCK && cmd != F_GETLK; // F_GETLK asks of a lock, not an unlock
    if !matches!(l_type, F_RDLCK | F_WRLCK) && !unlock {
        return Err(EINVAL);
    }
    // A lock needs the matching access mode, as on Linux (SQLite deletes the
    // WAL if a read-only connection gets a write lock as it closes).
    let wrong_mode = match l_type {
        F_WRLCK => !f.is_writable(),
        F_RDLCK => !f.is_readable(),
        _ => false,
    };
    if cmd != F_GETLK && wrong_mode {
        return Err(EBADF);
    }
    let (pid, ino) = (task::process().pid, f.vnode().map(|vnode| vnode.borrow().ino));
    let base = match (asked.l_whence as u32, &f.backing) {
        (SEEK_SET, _) => 0,
        (SEEK_CUR, Backing::File { pos, .. } | Backing::Dir { pos, .. }) => *pos,
        (SEEK_CUR, _) => 0, // a stream's, never locked
        (SEEK_END, _) => f.vnode().map_or(0, |vnode| vnode.borrow().stat.size),
        _ => return Err(EINVAL),
    };
    // A negative length means the bytes before the start; 0 means to the
    // end, however far. The sums are checked, because the program's numbers
    // may be anything.
    let mut from = (base as i64).checked_add(asked.l_start);
    if asked.l_len < 0 {
        from = from.and_then(|from| from.checked_add(asked.l_len));
    }
    let start = from.and_then(|from| u64::try_from(from).ok()).ok_or(EINVAL)?;
    let len = asked.l_len.unsigned_abs();
    let end = if len == 0 { u64::MAX } else { start.saturating_add(len) };
    let write = l_type == F_WRLCK;
    let locks = LOCKS.get();
    let run = ino.map_or(0..0, |ino| run_of(locks, ino));
    let overlaps = |l: &Lock| l.start < end && start < l.end;
    let theirs = |l: &&Lock| l.pid != pid && overlaps(l) && (l.write || write);
    match (cmd, locks[run.clone()].iter().find(theirs)) {
        (F_GETLK, found) => {
            asked.l_type = F_UNLCK as i16;
            if let Some(lock) = found {
                asked = flock {
                    l_type: if lock.write { F_WRLCK } else { F_RDLCK } as i16,
                    l_whence: SEEK_SET as i16,
                    l_start: lock.start as i64,
                    l_len: if lock.end == u64::MAX { 0 } else { (lock.end - lock.start) as i64 },
                    l_pid: lock.pid as i32,
                };
            }
            // Written field by field over the caller's flock, leaving its
            // padding as the caller's bytes, as Linux does (a copy's padding
            // is unspecified).
            let at = |offset: usize| arg + offset as u64;
            uaccess::write_struct(at(offset_of!(flock, l_type)), &asked.l_type)?;
            uaccess::write_struct(at(offset_of!(flock, l_whence)), &asked.l_whence)?;
            uaccess::write_struct(at(offset_of!(flock, l_start)), &asked.l_start)?;
            uaccess::write_struct(at(offset_of!(flock, l_len)), &asked.l_len)?;
            uaccess::write_struct(at(offset_of!(flock, l_pid)), &asked.l_pid)?;
            Ok(0)
        }
        (F_SETLKW, Some(lock)) if l_type != F_UNLCK => {
            wait::wait_on(Key::Ino(lock.ino));
            Err(BLOCK)
        }
        (_, Some(_)) if l_type != F_UNLCK => Err(EAGAIN),
        _ => {
            let Some(ino) = ino else { return Ok(0) };
            // What it held of the range goes and the parts outside the range
            // are kept; all are put back at the start of the file's run.
            let cut: Vec<Lock> =
                locks.extract_if(run.clone(), |l| l.pid == pid && overlaps(l)).collect();
            for lock in cut {
                if lock.start < start {
                    locks.insert(run.start, Lock { end: start, ..lock });
                }
                if end < lock.end {
                    locks.insert(run.start, Lock { start: end, ..lock });
                }
            }
            if l_type != F_UNLCK {
                locks.insert(run.start, Lock { ino, pid, start, end, write });
            }
            wait::wake(Key::Ino(ino)); // one let go, or made a read lock
            Ok(0)
        }
    }
}

// ## flock

/// A flock lock: all of file `ino`, held by an open file (`owner`, which
/// keeps its address while it lives), shared or exclusive. An open file
/// holds one at most. Linux keeps these apart from record locks, so
/// neither is ever in the other's way.
struct WholeLock {
    ino: u64,
    owner: *const OpenFile,
    exclusive: bool,
}

static WHOLE_LOCKS: Unchecked<Vec<WholeLock>> = Unchecked::new(Vec::new());

/// flock, which Django's file storage uses to keep a second open of a file
/// out: another open file's lock in the way is EWOULDBLOCK with LOCK_NB, or
/// waits until one on the file is let go. A conversion lets go of the open
/// file's own lock first, so a failed one leaves none, as Linux's.
pub fn flock(fd: u64, op: u32) -> Result<u64> {
    let f = file(fd)?.borrow();
    let exclusive = match op & !LOCK_NB {
        LOCK_UN => None,
        LOCK_SH => Some(false),
        LOCK_EX => Some(true),
        _ => return Err(EINVAL),
    };
    let owner: *const OpenFile = &*f;
    unlock_whole(owner);
    let Some(exclusive) = exclusive else { return Ok(0) };
    let Some(ino) = f.vnode().map(|vnode| vnode.borrow().ino) else {
        // A pipe's, a socket's, or a terminal's, which Linux locks too.
        missing!("flock of an anon file");
        return Ok(0);
    };
    let locks = WHOLE_LOCKS.get();
    if locks.iter().any(|l| l.ino == ino && (l.exclusive || exclusive)) {
        if op & LOCK_NB != 0 {
            return Err(EWOULDBLOCK);
        }
        wait::wait_on(Key::Ino(ino));
        return Err(BLOCK);
    }
    locks.push(WholeLock { ino, owner, exclusive });
    Ok(0)
}

/// Lets go of `owner`'s flock lock, if it holds one, and its file's waiters
/// look again.
fn unlock_whole(owner: *const OpenFile) {
    let locks = WHOLE_LOCKS.get();
    if let Some(i) = locks.iter().position(|l| l.owner == owner) {
        let ino = locks.swap_remove(i).ino;
        wait::wake(Key::Ino(ino));
    }
}

/// An open file's flock lock goes with its last reference: its last fd's
/// close (a dup's or a fork's copy is the same open file), or its last
/// in-flight SCM_RIGHTS message's. A mapping of the file keeps its vnode,
/// not the open file, so not the lock either.
impl Drop for OpenFile {
    fn drop(&mut self) {
        unlock_whole(self);
    }
}
