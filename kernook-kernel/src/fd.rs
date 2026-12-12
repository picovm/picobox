//! A process's fd table and working directory, and `ioctl` and `fcntl`
//! on an fd. As in Linux, a dup'd or inherited fd shares its open file
//! (and offset) with the original.
//!
//! Sections, in order:
//! - The fd table: open, close, and dup an fd.
//! - The working directory, root, and umask.
//! - fcntl and ioctl.
//! - Record locks (fcntl's), let go at a close.

use crate::file::{OpenFile, OpenFileRef, Target, open_file};
use crate::fs::{self, InodeRef};
use crate::process::{self, files};
use crate::sched::{self, Key};
use crate::{BLOCK, Global, Result, user};
use alloc::vec::Vec;
use core::mem::offset_of;
use core::ops::Range;
use kernook_abi::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::*;

// ## The fd table

/// The most fds a process can have open: Docker's hard RLIMIT_NOFILE
/// (wineserver holds one for every file its clients have open, 1,592 for
/// Firefox). The table grows as fds are opened.
pub const MAX_FDS: usize = 524_288;
/// Docker's soft RLIMIT_NOFILE, a process's at boot (`Files.nofile`).
pub const SOFT_FDS: usize = 1024;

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
    cwd: InodeRef,
    root: InodeRef,
    pub umask: u32,
    /// Its soft RLIMIT_NOFILE: an fd at or past it is EMFILE.
    pub nofile: usize,
}

/// stdin, stdout, and stderr are the VMM's channels (pipes, as under
/// `docker run -i` without `-t`), stdin at its end at once for a run with
/// none.
pub fn init() -> Files {
    let fd = |target, flags| Some(Fd { file: open_file(target, flags), cloexec: false });
    let out = |channel| fd(Target::Stdio(channel), O_WRONLY);
    Files {
        fds: alloc::vec![fd(Target::Stdin(0), O_RDONLY), out(STDOUT), out(STDERR)],
        cwd: fs::tree_root(),
        root: fs::tree_root(),
        umask: 0o022,
        nofile: SOFT_FDS,
    }
}

pub fn close(fd: u64) -> Result<u64> {
    fds().get_mut(fd as u32 as usize).and_then(Option::take).ok_or(EBADF)?;
    Ok(0)
}

/// Close fds `first` through `last` (Python's subprocess closes all but
/// the child's so). Its flags (CLOSE_RANGE_CLOEXEC, ...) aren't there.
pub fn close_range(first: u64, last: u64, flags: u64) -> Result<u64> {
    if flags != 0 {
        return Err(missing!(EINVAL, "close_range's flags"));
    }
    if first > last {
        return Err(EINVAL);
    }
    let fds = fds();
    let end = (last.saturating_add(1) as usize).min(fds.len());
    fds.iter_mut().take(end).skip(first as usize).for_each(|slot| *slot = None);
    Ok(0)
}

pub fn dup3(fd: u64, new: u64, flags: u64) -> Result<u64> {
    let (fd, new) = (fd as u32 as u64, new as u32 as u64);
    let file = get(fd)?;
    if new >= files().nofile as u64 {
        return Err(EBADF);
    }
    if fd == new {
        return Err(EINVAL);
    }
    install_at(new as usize, file, flags as u32 & O_CLOEXEC != 0);
    Ok(new)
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

pub fn get(fd: u64) -> Result<OpenFileRef> {
    Ok(slot(fd)?.file.clone())
}

/// fd's file, not held: for a call done with it before anything can close it.
pub fn file(fd: u64) -> Result<&'static OpenFileRef> {
    Ok(&slot(fd)?.file)
}

/// Put `file` at the lowest free fd >= `min`, if below the limit.
pub fn install(file: OpenFileRef, min: usize, cloexec: bool) -> Result<u64> {
    let Files { fds, nofile, .. } = files();
    if min >= *nofile {
        return Err(EINVAL); // F_DUPFD's from past the limit, as Linux's
    }
    let fd = (min..).find(|&i| fds.get(i).is_none_or(|f| f.is_none())).unwrap();
    if fd >= *nofile {
        return Err(EMFILE);
    }
    install_at(fd, file, cloexec);
    Ok(fd as u64)
}

/// Install both of `ends` by `install`, in turn, each fd written as an
/// int at `at` (pipe2's and socketpair's pair).
pub fn install_pair<T>(at: u64, ends: [T; 2], install: impl Fn(T) -> Result<u64>) -> Result<u64> {
    for (i, end) in ends.into_iter().enumerate() {
        let fd = install(end)?;
        user::write_struct(at + 4 * i as u64, &(fd as u32))?;
    }
    Ok(0)
}

/// An fd for a new open file of `target`, opened for `access`; `flags` may
/// have O_NONBLOCK and O_CLOEXEC, which are also socket's SOCK_NONBLOCK and
/// SOCK_CLOEXEC, eventfd2's EFD_NONBLOCK and EFD_CLOEXEC, and
/// epoll_create1's EPOLL_CLOEXEC.
pub fn install_target(target: Target, access: u32, flags: u32) -> Result<u64> {
    install(open_file(target, access | flags & O_NONBLOCK), 0, flags & O_CLOEXEC != 0)
}

/// Each open fd and its file, in order (/proc/self/fd's entries).
pub fn open_fds() -> impl Iterator<Item = (usize, &'static OpenFileRef)> {
    fds().iter().enumerate().filter_map(|(n, fd)| Some((n, &fd.as_ref()?.file)))
}

pub fn close_on_exec() {
    for slot in fds().iter_mut().filter(|s| s.as_ref().is_some_and(|f| f.cloexec)) {
        *slot = None;
    }
}

fn fds() -> &'static mut Vec<Option<Fd>> {
    &mut files().fds
}

/// fd's entry, if it is open. An fd is an int, so a register's upper
/// half is ignored (Chromium's shared memory leaves garbage there).
fn slot(fd: u64) -> Result<&'static mut Fd> {
    fds().get_mut(fd as u32 as usize).and_then(Option::as_mut).ok_or(EBADF)
}

/// Put `file` at `fd`, growing the table.
pub(crate) fn install_at(fd: usize, file: OpenFileRef, cloexec: bool) {
    let fds = fds();
    if fd >= fds.len() {
        fds.resize(fd + 1, None);
    }
    fds[fd] = Some(Fd { file, cloexec });
}

// ## The working directory, root, and umask

pub fn umask(mask: u64) -> Result<u64> {
    let old = core::mem::replace(&mut files().umask, mask as u32 & 0o777);
    Ok(old as u64)
}

/// `mode`'s permission bits as a new file gets them, under the umask.
pub fn umasked(mode: u32) -> u32 {
    mode & 0o7777 & !files().umask
}

pub fn chdir(path: u64) -> Result<u64> {
    change_dir(user::path(path)?)?;
    Ok(0)
}

/// The working directory to `path`, which must be one (chdir's).
pub fn change_dir(path: &[u8]) -> Result<()> {
    files().cwd = fs::as_dir(fs::inode_at(AT_FDCWD as u64, path, true)?)?;
    Ok(())
}

pub fn fchdir(fd: u64) -> Result<u64> {
    // An object is no directory.
    let inode = file(fd)?.borrow().inode().cloned().ok_or(ENOTDIR)?;
    files().cwd = fs::as_dir(inode)?;
    Ok(0)
}

/// chroot: `path` becomes where absolute paths start and `..` stops.
pub fn chroot(path: u64) -> Result<u64> {
    files().root = fs::as_dir(fs::inode_at(AT_FDCWD as u64, user::path(path)?, true)?)?;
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
    user::bytes_mut(buf, path.len())?.copy_from_slice(&path);
    Ok(path.len() as u64)
}

/// The working directory at boot, created if missing, as docker does.
pub fn set_cwd(path: &[u8]) -> Result<()> {
    files().cwd = fs::mkdir_p(path)?;
    Ok(())
}

pub fn cwd() -> InodeRef {
    files().cwd.clone()
}

/// Where the running process's paths start: `/` unless it chroot'ed.
pub fn root_dir() -> InodeRef {
    files().root.clone()
}

// ## fcntl and ioctl

/// The type byte of a socket's own ioctls (<linux/sockios.h>).
const SOCK_IOC_TYPE: u32 = 0x89;

pub fn fcntl(fd: u64, cmd: u64, arg: u64) -> Result<u64> {
    let f = get(fd)?;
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
        F_OFD_SETLK | F_OFD_SETLKW => {
            let l_type = user::read_struct::<i16>(arg)? as u32; // flock's first field
            if !matches!(l_type, F_RDLCK | F_WRLCK | F_UNLCK) {
                return Err(EINVAL);
            }
            access_for(&f.borrow(), l_type).map(|_| 0)
        }
        _ => Err(missing!(EINVAL, "fcntl {cmd}")),
    }
}

pub fn ioctl(fd: u64, req: u64, arg: u64) -> Result<u64> {
    let f = get(fd)?;
    match req as u32 {
        FIOCLEX | FIONCLEX => set_cloexec(fd, req as u32 == FIOCLEX),
        FIONBIO => {
            let on = user::read_struct::<u32>(arg)? != 0;
            let mut f = f.borrow_mut();
            f.flags = if on { f.flags | O_NONBLOCK } else { f.flags & !O_NONBLOCK };
            Ok(0)
        }
        // What a read would get now (the JDK's available() asks a pipe).
        FIONREAD => {
            let n = f.borrow().unread()?;
            user::write_struct(arg, &(n as u32))?;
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
                Err(missing!(ENOTTY, "ioctl {req:#x} on a socket"))
            }
            _ => Err(ENOTTY), // only pseudo-terminals are terminals
        },
    }
}

fn set_cloexec(fd: u64, cloexec: bool) -> Result<u64> {
    slot(fd)?.cloexec = cloexec;
    Ok(0)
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

// ## Record locks

/// A process's record lock (fcntl's) on bytes [start, end) of a file of
/// the tree, by its inode number, held until the process unlocks it or
/// closes any fd of the file (`Fd`'s Drop; an exit closes them all), as
/// Linux's: SQLite's unix VFS is written around that first close.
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
static LOCKS: Global<Vec<Lock>> = Global::new(Vec::new());

/// Where file `ino`'s locks are in LOCKS.
fn run_of(locks: &[Lock], ino: u64) -> Range<usize> {
    locks.partition_point(|l| l.ino < ino)..locks.partition_point(|l| l.ino <= ino)
}

/// A close, or an exit's, lets go of its process's record locks on the
/// file, and the file's F_SETLKW waiters look again. Every fd is dropped
/// in its own process (a close, exec, or the process's end), as a fork's
/// copy is the child's.
impl Drop for Fd {
    fn drop(&mut self) {
        let locks = LOCKS.get();
        if locks.is_empty() {
            return;
        }
        let Some(ino) = self.file.borrow().inode().map(|inode| inode.borrow().ino) else {
            return;
        };
        let pid = process::process().pid;
        let run = run_of(locks, ino);
        if locks.extract_if(run, |l| l.pid == pid).count() > 0 {
            sched::wake(Key::Locks(ino));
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
    let mut asked: flock = user::read_struct(arg)?;
    let l_type = asked.l_type as u32;
    let unlock = l_type == F_UNLCK && cmd != F_GETLK; // F_GETLK asks of a lock, not an unlock
    if !matches!(l_type, F_RDLCK | F_WRLCK) && !unlock {
        return Err(EINVAL);
    }
    if cmd != F_GETLK {
        access_for(f, l_type)?;
    }
    let (pid, ino) = (process::process().pid, f.inode().map(|inode| inode.borrow().ino));
    let base = match (asked.l_whence as u32, &f.target) {
        (SEEK_SET, _) => 0,
        (SEEK_CUR, Target::File { pos, .. } | Target::Dir { pos, .. }) => *pos,
        (SEEK_CUR, _) => 0, // a stream's, never locked
        (SEEK_END, _) => f.inode().map_or(0, |inode| inode.borrow().stat.size),
        _ => return Err(EINVAL),
    };
    // A negative length is the bytes before; 0 is to the end, however far.
    // Checked: the program's numbers may be anything.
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
            // Field by field over the caller's flock, its padding left as
            // the caller's bytes, as Linux's (a copy's padding is unspecified).
            let at = |offset: usize| arg + offset as u64;
            user::write_struct(at(offset_of!(flock, l_type)), &asked.l_type)?;
            user::write_struct(at(offset_of!(flock, l_whence)), &asked.l_whence)?;
            user::write_struct(at(offset_of!(flock, l_start)), &asked.l_start)?;
            user::write_struct(at(offset_of!(flock, l_len)), &asked.l_len)?;
            user::write_struct(at(offset_of!(flock, l_pid)), &asked.l_pid)?;
            Ok(0)
        }
        (F_SETLKW, Some(lock)) if l_type != F_UNLCK => {
            sched::wait_on(Key::Locks(lock.ino));
            Err(BLOCK)
        }
        (_, Some(_)) if l_type != F_UNLCK => Err(EAGAIN),
        _ => {
            let Some(ino) = ino else { return Ok(0) };
            // What it held of the range goes, the parts outside it kept,
            // all put back at the start of the file's run.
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
            sched::wake(Key::Locks(ino)); // one let go, or made a read lock
            Ok(0)
        }
    }
}
