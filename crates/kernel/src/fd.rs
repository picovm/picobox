//! A process's fd table and working directory, and `ioctl` and `fcntl`
//! on an fd. As in Linux, a dup'd or inherited fd shares its open file
//! (and offset) with the original.

use crate::file::{FileRef, OpenFile, Target, open_file};
use crate::fs::{self, InodeRef};
use crate::proc::{self, State, files};
use crate::sched::{self, Key};
use crate::{BLOCK, Global, Result, mm};
use alloc::vec::Vec;
use kernook_abi::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::*;

/// The most fds a process can have open, as Linux's default RLIMIT_NOFILE.
pub const MAX_FDS: usize = 1024;
/// The type byte of a socket's own ioctls (<linux/sockios.h>).
const SOCK_IOC_TYPE: u32 = 0x89;

#[derive(Clone)]
struct Fd {
    file: FileRef,
    cloexec: bool,
}

/// A close, or an exit's, may let a record lock go (`held`): the file's
/// F_SETLKW waiters look again.
impl Drop for Fd {
    fn drop(&mut self) {
        if !LOCKS.get().is_empty()
            && let Some(inode) = self.file.borrow().inode()
        {
            sched::wake(Key::Locks(inode.borrow().ino));
        }
    }
}

/// A process's fd table, cwd, root, and umask (Linux's files and fs),
/// shared by its threads, copied by fork.
#[derive(Clone)]
pub struct Files {
    fds: Vec<Option<Fd>>,
    cwd: InodeRef,
    root: InodeRef,
    pub umask: u32,
}

fn fds() -> &'static mut Vec<Option<Fd>> {
    &mut files().fds
}

/// Each open fd and its file, in order (/proc/self/fd's entries).
pub fn open_fds() -> impl Iterator<Item = (usize, &'static FileRef)> {
    fds().iter().enumerate().filter_map(|(n, fd)| Some((n, &fd.as_ref()?.file)))
}

pub fn cwd() -> InodeRef {
    files().cwd.clone()
}

/// Where the running process's paths start: `/` unless it chroot'ed.
pub fn root_dir() -> InodeRef {
    files().root.clone()
}

/// stdin, stdout, and stderr are the VMM's channels (pipes, as under
/// `docker run -i` without `-t`), stdin at its end at once for a run with
/// none.
pub fn init() -> Files {
    let fd = |c, flags| Some(Fd { file: open_file(Target::Channel(c), flags), cloexec: false });
    Files {
        fds: alloc::vec![fd(STDIN, O_RDONLY), fd(STDOUT, O_WRONLY), fd(STDERR, O_WRONLY)],
        cwd: fs::tree_root(),
        root: fs::tree_root(),
        umask: 0o022,
    }
}

/// The working directory at boot, created if missing, as docker does.
pub fn set_cwd(path: &[u8]) {
    files().cwd = fs::mkdir_p(path, 0o755);
}

pub fn umask(mask: u64) -> Result<u64> {
    let old = core::mem::replace(&mut files().umask, mask as u32 & 0o777);
    Ok(old as u64)
}

pub fn close_on_exec() {
    for slot in fds().iter_mut().filter(|s| s.as_ref().is_some_and(|f| f.cloexec)) {
        *slot = None;
    }
}

/// fd's entry, if it is open. An fd is an int, so a register's upper
/// half is ignored (Chromium's shared memory leaves garbage there).
fn slot(fd: u64) -> Result<&'static mut Fd> {
    fds().get_mut(fd as u32 as usize).and_then(Option::as_mut).ok_or(EBADF)
}

pub fn get(fd: u64) -> Result<FileRef> {
    Ok(slot(fd)?.file.clone())
}

/// fd's file, not held: for a call done with it before anything can close it.
pub fn file(fd: u64) -> Result<&'static FileRef> {
    Ok(&slot(fd)?.file)
}

/// fd's file of the tree, for a call that wants a directory: an object is
/// none (ENOTDIR).
pub fn dir_inode(fd: u64) -> Result<InodeRef> {
    file(fd)?.borrow().inode().cloned().ok_or(ENOTDIR)
}

/// Put `file` at the lowest free fd >= `min`.
pub fn install(file: FileRef, min: usize, cloexec: bool) -> Result<u64> {
    let fds = fds();
    let fd = (min..).find(|&i| fds.get(i).is_none_or(|f| f.is_none())).unwrap();
    if fd >= MAX_FDS {
        return Err(EMFILE);
    }
    install_at(fd, file, cloexec);
    Ok(fd as u64)
}

/// An fd for a new open file of `target`, opened for `access`; `flags` may
/// have O_NONBLOCK and O_CLOEXEC, which are also socket's SOCK_NONBLOCK and
/// SOCK_CLOEXEC, eventfd2's EFD_NONBLOCK and EFD_CLOEXEC, and
/// epoll_create1's EPOLL_CLOEXEC.
pub fn install_target(target: Target, access: u32, flags: u32) -> Result<u64> {
    install(open_file(target, access | flags & O_NONBLOCK), 0, flags & O_CLOEXEC != 0)
}

/// Put `file` at `fd`, growing the table.
fn install_at(fd: usize, file: FileRef, cloexec: bool) {
    let fds = fds();
    if fd >= fds.len() {
        fds.resize(fd + 1, None);
    }
    fds[fd] = Some(Fd { file, cloexec });
}

pub fn close(fd: u64) -> Result<u64> {
    fds().get_mut(fd as u32 as usize).and_then(Option::take).ok_or(EBADF)?;
    Ok(0)
}

pub fn chdir(path: u64) -> Result<u64> {
    files().cwd = dir(fs::path_at(AT_FDCWD as u64, mm::path(path)?, true)?)?;
    Ok(0)
}

pub fn fchdir(fd: u64) -> Result<u64> {
    files().cwd = dir(dir_inode(fd)?)?;
    Ok(0)
}

/// chroot: `path` becomes where absolute paths start and `..` stops.
pub fn chroot(path: u64) -> Result<u64> {
    files().root = dir(fs::path_at(AT_FDCWD as u64, mm::path(path)?, true)?)?;
    Ok(0)
}

/// `inode`, if it is a directory.
fn dir(inode: InodeRef) -> Result<InodeRef> {
    if fs::is_dir(&inode) { Ok(inode) } else { Err(ENOTDIR) }
}

/// Close fds `first` through `last` (Python's subprocess closes all but
/// the child's so). Its flags (CLOSE_RANGE_CLOEXEC, ...) aren't there.
pub fn close_range(first: u64, last: u64, flags: u64) -> Result<u64> {
    if flags != 0 {
        return Err(crate::unsupported!(EINVAL, "close_range's flags"));
    }
    if first > last {
        return Err(EINVAL);
    }
    let fds = fds();
    let end = (last.saturating_add(1) as usize).min(fds.len());
    fds.iter_mut().take(end).skip(first as usize).for_each(|slot| *slot = None);
    Ok(0)
}

/// getcwd: a path past PATH_MAX is ENAMETOOLONG, as Linux's.
pub fn getcwd(buf: u64, size: u64) -> Result<u64> {
    let mut path = fs::path_of(&cwd());
    path.push(0);
    if path.len() > PATH_MAX as usize {
        return Err(ENAMETOOLONG);
    }
    if path.len() > size as usize {
        return Err(ERANGE);
    }
    mm::bytes_mut(buf, path.len())?.copy_from_slice(&path);
    Ok(path.len() as u64)
}

pub fn ioctl(fd: u64, req: u64, arg: u64) -> Result<u64> {
    let f = get(fd)?;
    match req as u32 {
        FIOCLEX | FIONCLEX => set_cloexec(fd, req as u32 == FIOCLEX),
        FIONBIO => {
            let on = mm::read_struct::<u32>(arg)? != 0;
            let mut f = f.borrow_mut();
            f.flags = if on { f.flags | O_NONBLOCK } else { f.flags & !O_NONBLOCK };
            Ok(0)
        }
        // What a read would get now (the JDK's available() asks a pipe).
        FIONREAD => {
            let n = f.borrow().unread()?;
            mm::write_struct(arg, &(n as u32))?;
            Ok(0)
        }
        // Succeeds (as F_SETOWN does) though SIGIO is never sent: nginx
        // spawns no workers if it fails.
        FIOASYNC => Ok(0),
        _ => match &f.borrow().target {
            Target::Pty(end) => crate::pty::ioctl(end, req as u32, arg),
            // A socket's own requests (network devices, routes: Wine's
            // ipconfig asks a device's address so), none of them here.
            Target::Socket(_) if req as u32 >> 8 == SOCK_IOC_TYPE => {
                Err(crate::unsupported!(ENOTTY, "ioctl {req:#x} on a socket"))
            }
            _ => Err(ENOTTY), // only pseudo-terminals are terminals
        },
    }
}

fn set_cloexec(fd: u64, cloexec: bool) -> Result<u64> {
    slot(fd)?.cloexec = cloexec;
    Ok(0)
}

pub fn fcntl(fd: u64, cmd: u64, arg: u64) -> Result<u64> {
    let f = get(fd)?;
    match cmd as u32 {
        F_DUPFD | F_DUPFD_CLOEXEC => install(f, arg as usize, cmd as u32 == F_DUPFD_CLOEXEC),
        F_GETFD => Ok(if slot(fd)?.cloexec { FD_CLOEXEC as u64 } else { 0 }),
        F_SETFD => set_cloexec(fd, arg as u32 & FD_CLOEXEC != 0),
        F_SETFL => {
            let mut f = f.borrow_mut();
            let settable = O_NONBLOCK | O_APPEND;
            f.flags = f.flags & !settable | arg as u32 & settable;
            Ok(0)
        }
        F_GETFL => Ok(f.borrow().flags as u64),
        F_SETOWN => Ok(0),
        F_SETLK | F_SETLKW | F_GETLK => record_lock(&f.borrow(), cmd as u32, arg),
        // Open file descriptions' locks (systemd's) are always granted.
        F_OFD_SETLK | F_OFD_SETLKW => {
            let l_type = mm::read_struct::<i16>(arg)? as u32; // flock's first field
            access_for(&f.borrow(), l_type).map(|_| 0)
        }
        _ => Err(crate::unsupported!(EINVAL, "fcntl {cmd}")),
    }
}

/// A lock needs the matching access mode, as on Linux (SQLite deletes the
/// WAL if a read-only connection gets a write lock as it closes).
fn access_for(f: &OpenFile, l_type: u32) -> Result<()> {
    match l_type {
        F_WRLCK if !f.writable() => Err(EBADF),
        F_RDLCK if !f.readable() => Err(EBADF),
        _ => Ok(()),
    }
}

/// A process's record lock (fcntl's) on a file of the tree, by its inode
/// number: of the whole file, whatever bytes it names (wineserver's lock
/// is byte 0 of its lock file), and held while the process has the file
/// open (`held`), where Linux's goes at the first close of it.
#[derive(Clone, Copy)]
struct Lock {
    ino: u64,
    pid: u32,
    write: bool,
}

static LOCKS: Global<Vec<Lock>> = Global::new(Vec::new());

/// Whether `lock`'s process still has its file open.
fn held(lock: &Lock) -> bool {
    let Some(State::Live { files, .. }) = proc::find(lock.pid).map(|p| &p.state) else {
        return false;
    };
    let of_file = |fd: &Fd| fd.file.borrow().inode().is_some_and(|i| i.borrow().ino == lock.ino);
    files.fds.iter().flatten().any(of_file)
}

/// F_GETLK, F_SETLK, and F_SETLKW: `wineserver -k` signals the pid that
/// F_GETLK finds holding its server's lock, and a second server, whose
/// F_SETLK fails, doesn't start. Another process's lock in the way makes
/// F_SETLKW wait until a lock on the file is let go, by an unlock, a
/// close, or an exit. A file not of the tree is never locked.
fn record_lock(f: &OpenFile, cmd: u32, arg: u64) -> Result<u64> {
    let mut asked: flock = mm::read_struct(arg)?;
    let l_type = asked.l_type as u32;
    if cmd != F_GETLK {
        access_for(f, l_type)?;
    }
    let (pid, ino) = (proc::process().pid, f.inode().map(|inode| inode.borrow().ino));
    let write = l_type == F_WRLCK;
    let locks = LOCKS.get();
    locks.retain(held);
    let theirs = |l: &&Lock| Some(l.ino) == ino && l.pid != pid && (l.write || write);
    match (cmd, locks.iter().find(theirs)) {
        (F_GETLK, found) => {
            let held_as = |l: &Lock| if l.write { F_WRLCK } else { F_RDLCK };
            asked.l_type = found.map_or(F_UNLCK, held_as) as i16;
            asked.l_pid = found.map_or(asked.l_pid, |l| l.pid as i32);
            mm::write_struct(arg, &asked).map(|_| 0)
        }
        (F_SETLKW, Some(lock)) if l_type != F_UNLCK => {
            sched::wait_on(Key::Locks(lock.ino));
            Err(BLOCK)
        }
        (_, Some(_)) if l_type != F_UNLCK => Err(EAGAIN),
        _ => {
            locks.retain(|l| Some(l.ino) != ino || l.pid != pid);
            if let Some(ino) = ino {
                if l_type != F_UNLCK {
                    locks.push(Lock { ino, pid, write });
                }
                sched::wake(Key::Locks(ino)); // one let go, or made a read lock
            }
            Ok(0)
        }
    }
}

pub fn dup(fd: u64) -> Result<u64> {
    install(get(fd)?, 0, false)
}

/// dup2 onto the same fd changes nothing (its close-on-exec stays).
/// dup2 and dup3 take fds as ints, as every call does (`slot`): their
/// registers' upper halves are ignored, compared or not.
pub fn dup2(fd: u64, new: u64) -> Result<u64> {
    let (fd, new) = (fd as u32 as u64, new as u32 as u64);
    if fd == new {
        get(fd)?;
        return Ok(new);
    }
    dup3(fd, new, 0)
}

pub fn dup3(fd: u64, new: u64, flags: u64) -> Result<u64> {
    let (fd, new) = (fd as u32 as u64, new as u32 as u64);
    let file = get(fd)?;
    if new >= MAX_FDS as u64 {
        return Err(EBADF);
    }
    if fd == new {
        return Err(EINVAL);
    }
    install_at(new as usize, file, flags as u32 & O_CLOEXEC != 0);
    Ok(new)
}
