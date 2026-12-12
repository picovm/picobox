//! A process's fd table and working directory, and `ioctl` and `fcntl`
//! on an fd. As in Linux, a dup'd or inherited fd shares its open file
//! (and offset) with the original.

use crate::file::{FileRef, Target, open_file};
use crate::fs::{self, InodeRef};
use crate::proc::files;
use crate::{Result, mm};
use alloc::vec::Vec;
use kernook_abi::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::*;

/// The most fds a process can have open, as Linux's default RLIMIT_NOFILE.
pub const MAX_FDS: usize = 1024;

#[derive(Clone)]
struct Fd {
    file: FileRef,
    cloexec: bool,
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
        // Record locks (and open file descriptions', systemd's) are always
        // granted, as flock's, but as on Linux a lock needs the matching
        // access mode (SQLite deletes the WAL if a read-only connection gets
        // a write lock as it closes).
        F_SETLK | F_SETLKW | F_OFD_SETLK | F_OFD_SETLKW => {
            let l_type = mm::read_struct::<i16>(arg)? as u32; // flock's first field
            let f = f.borrow();
            match l_type {
                F_WRLCK if !f.writable() => Err(EBADF),
                F_RDLCK if !f.readable() => Err(EBADF),
                _ => Ok(0),
            }
        }
        // Nothing is in the way: l_type (flock's first field) becomes
        // F_UNLCK. SQLite asks it of a WAL database's -shm at each open.
        F_GETLK => {
            mm::write_struct(arg, &(F_UNLCK as i16))?;
            Ok(0)
        }
        _ => Err(crate::unsupported!(EINVAL, "fcntl {cmd}")),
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
