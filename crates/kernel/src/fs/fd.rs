//! A process's fd table and working directory, and `ioctl` and `fcntl`
//! on an fd. As in Linux, a dup'd or inherited fd shares its open file
//! (and offset) with the original.

use crate::file::{FileRef, fd_link, open_file};
use crate::fs::{self, Dev, Kind, NodeRef, lookup, new_node};
use crate::{Global, Result, user};
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::{FIOASYNC, FIOCLEX, FIONBIO, FIONCLEX, FIONREAD};

/// The most fds a process can have open, as Linux's default RLIMIT_NOFILE.
const MAX_FDS: usize = 1024;

#[derive(Clone)]
struct Fd {
    file: FileRef,
    cloexec: bool,
}

/// A process's fd table, cwd, root, and umask (Linux's files and fs),
/// shared by its threads and a CLONE_FILES child, copied by fork.
#[derive(Clone)]
pub struct Files {
    fds: Vec<Option<Fd>>,
    cwd: NodeRef,
    root: NodeRef,
    pub umask: u32,
}

pub type FilesRef = Rc<Global<Files>>;

/// The running process's files.
pub fn files() -> &'static mut Files {
    crate::proc::files_slot().as_ref().unwrap().get()
}

fn fds() -> &'static mut Vec<Option<Fd>> {
    &mut files().fds
}

/// /proc/self/fd's entries: each open fd, a link to its file (Chromium's
/// crash reporter lists them).
pub fn links() -> BTreeMap<Vec<u8>, NodeRef> {
    let link = |f: &FileRef| new_node(S_IFLNK | 0o777, Kind::Symlink(fd_link(&f.borrow().node)));
    let open = fds().iter().enumerate().filter_map(|(n, fd)| Some((n, fd.as_ref()?)));
    open.map(|(n, fd)| (alloc::format!("{n}").into_bytes(), link(&fd.file))).collect()
}

pub fn cwd() -> NodeRef {
    files().cwd.clone()
}

/// Where the running process's paths start: `/` unless it chroot'ed.
pub fn root() -> NodeRef {
    if crate::proc::started() { files().root.clone() } else { fs::root() }
}

/// stdin is the VMM's (a pipe, as under `docker run -i`) or /dev/null;
/// stdout and stderr are the VMM's, kept separate.
pub fn init(stdin: bool) -> FilesRef {
    let out = |dev| open_file(fs::new_node(S_IFIFO | 0o600, Kind::Dev(dev)), O_WRONLY);
    let stdin = if stdin {
        fs::new_node(S_IFIFO | 0o600, Kind::Dev(Dev::Stdin))
    } else {
        fs::new_node(S_IFCHR | 0o666, Kind::Dev(Dev::Null))
    };
    let stdin = open_file(stdin, O_RDONLY);
    let fd = |file| Some(Fd { file, cloexec: false });
    Rc::new(Global::new(Files {
        fds: alloc::vec![fd(stdin), fd(out(Dev::Stdout)), fd(out(Dev::Stderr))],
        cwd: fs::root(),
        root: fs::root(),
        umask: 0o022,
    }))
}

/// The working directory at boot, created if missing, as docker does.
pub fn set_cwd(path: &[u8]) {
    files().cwd = fs::mkdir_p(path, 0o755);
}

pub fn fork() -> FilesRef {
    Rc::new(Global::new(files().clone()))
}

/// At exec, a table shared with another process (CLONE_FILES) becomes
/// the process's own, as in Linux.
pub fn unshare() {
    let files = crate::proc::files_slot();
    if Rc::strong_count(files.as_ref().unwrap()) > 1 {
        *files = Some(fork());
    }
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

/// Put `file` at the lowest free fd >= `min`.
pub fn install(file: FileRef, min: usize, cloexec: bool) -> Result<u64> {
    let fds = fds();
    let fd = (min..).find(|&i| fds.get(i).is_none_or(|f| f.is_none())).unwrap();
    if fd >= MAX_FDS {
        return Err(EMFILE);
    }
    put(fd, file, cloexec);
    Ok(fd as u64)
}

/// An fd for a new file of `node`, opened for `access`; `flags` may have
/// O_NONBLOCK and O_CLOEXEC, which are also socket's SOCK_NONBLOCK and
/// SOCK_CLOEXEC, eventfd2's EFD_NONBLOCK and EFD_CLOEXEC, and
/// epoll_create1's EPOLL_CLOEXEC.
pub fn install_node(node: NodeRef, access: u32, flags: u32) -> Result<u64> {
    install(open_file(node, access | flags & O_NONBLOCK), 0, flags & O_CLOEXEC != 0)
}

/// Put `file` at `fd`, growing the table.
fn put(fd: usize, file: FileRef, cloexec: bool) {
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
    files().cwd = dir(lookup(AT_FDCWD as u64, user::path(path)?, true)?)?;
    Ok(0)
}

pub fn fchdir(fd: u64) -> Result<u64> {
    files().cwd = dir(get(fd)?.borrow().node.clone())?;
    Ok(0)
}

/// chroot: `path` becomes where absolute paths start and `..` stops.
pub fn chroot(path: u64) -> Result<u64> {
    files().root = dir(lookup(AT_FDCWD as u64, user::path(path)?, true)?)?;
    Ok(0)
}

/// `node`, if it is a directory.
fn dir(node: NodeRef) -> Result<NodeRef> {
    if fs::is_dir(&node) { Ok(node) } else { Err(ENOTDIR) }
}

/// Close fds `first` through `last` (Python's subprocess closes all but
/// the child's so). Its flags (CLOSE_RANGE_CLOEXEC, ...) aren't there.
pub fn close_range(first: u64, last: u64, flags: u64) -> Result<u64> {
    if flags != 0 {
        crate::host::missing(format_args!("close_range's flags (EINVAL)"));
        return Err(EINVAL);
    }
    if first > last {
        return Err(EINVAL);
    }
    let fds = fds();
    let end = (last.saturating_add(1) as usize).min(fds.len());
    fds.iter_mut().take(end).skip(first as usize).for_each(|slot| *slot = None);
    Ok(0)
}

pub fn getcwd(buf: u64, size: u64) -> Result<u64> {
    let mut path = fs::path_of(&cwd());
    path.push(0);
    if path.len() > size as usize {
        return Err(ERANGE);
    }
    user::bytes_mut(buf, path.len()).copy_from_slice(&path);
    Ok(path.len() as u64)
}

pub fn ioctl(fd: u64, req: u64, arg: u64) -> Result<u64> {
    let f = get(fd)?;
    match req as u32 {
        FIOCLEX | FIONCLEX => set_cloexec(fd, req as u32 == FIOCLEX),
        FIONBIO => {
            let on = user::read_struct::<u32>(arg) != 0;
            let mut f = f.borrow_mut();
            f.flags = if on { f.flags | O_NONBLOCK } else { f.flags & !O_NONBLOCK };
            Ok(0)
        }
        // What a read would get now (the JDK's available() asks a pipe).
        FIONREAD => {
            let n = match &f.borrow().node.borrow().kind {
                Kind::Pipe(s) => s.waiting(),
                Kind::Socket(s) => crate::net::waiting(s).ok_or(ENOTTY)?,
                _ => return Err(ENOTTY), // glibc's resolver asks a UDP socket, and copes
            };
            user::write_struct(arg, &(n as u32));
            Ok(0)
        }
        // Succeeds (as F_SETOWN does) though SIGIO is never sent: nginx
        // spawns no workers if it fails.
        FIOASYNC => Ok(0),
        _ => match &f.borrow().node.borrow().kind {
            Kind::Pty(end) => fs::pty::ioctl(end, req as u32, arg),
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
        F_DUPFD => install(f, arg as usize, false),
        F_DUPFD_CLOEXEC => install(f, arg as usize, true),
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
        // Record locks are always granted, as flock's, but as on Linux a
        // lock needs the matching access mode (SQLite deletes the WAL if a
        // read-only connection gets a write lock as it closes).
        F_SETLK | F_SETLKW | F_OFD_SETLK | F_OFD_SETLKW => {
            let l_type = user::read_struct::<i16>(arg) as u32; // flock's first field
            let f = f.borrow();
            match l_type {
                F_WRLCK if !f.writable() => Err(EBADF),
                F_RDLCK if !f.readable() => Err(EBADF),
                _ => Ok(0),
            }
        }
        // Nothing is in the way: l_type (flock's first field) becomes F_UNLCK.
        F_GETLK | F_OFD_GETLK => {
            user::write_struct(arg, &(F_UNLCK as i16));
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

pub fn dup(fd: u64) -> Result<u64> {
    install(get(fd)?, 0, false)
}

/// dup2 onto the same fd changes nothing (its close-on-exec stays).
pub fn dup2(fd: u64, new: u64) -> Result<u64> {
    if fd == new {
        get(fd)?;
        return Ok(new);
    }
    dup3(fd, new, 0)
}

pub fn dup3(fd: u64, new: u64, flags: u64) -> Result<u64> {
    let file = get(fd)?;
    if new >= MAX_FDS as u64 {
        return Err(EBADF);
    }
    if fd == new {
        return Err(EINVAL);
    }
    put(new as usize, file, flags as u32 & O_CLOEXEC != 0);
    Ok(new)
}
