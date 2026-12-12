//! A process's fd table and working directory. As in Linux, a dup'd or
//! inherited fd shares its open file (and offset) with the original.

use crate::file::{FileRef, lookup, open_file};
use crate::fs::{self, Dev, Kind, NodeRef};
use crate::{Global, Result, user_bytes, user_bytes_mut, user_cstr};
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
/// shared by its threads (CLONE_FILES), copied by fork.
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
    crate::proc::files().as_ref().unwrap().get()
}

fn fds() -> &'static mut Vec<Option<Fd>> {
    &mut files().fds
}

pub fn cwd() -> NodeRef {
    files().cwd.clone()
}

/// Where the running process's paths start: `/` unless it chroot'ed.
pub fn root() -> NodeRef {
    if crate::proc::started() { files().root.clone() } else { fs::root() }
}

/// stdin is the VMM's (a pipe, as under `docker run -i`) or else empty
/// (/dev/null); stdout and stderr are the VMM's, apart.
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
    let files = crate::proc::files();
    if Rc::strong_count(files.as_ref().unwrap()) > 1 {
        *files = Some(fork());
    }
}

pub fn umask(mask: u64) -> Result<u64> {
    let old = core::mem::replace(&mut files().umask, mask as u32 & 0o777);
    Ok(old as u64)
}

pub fn close_on_exec() {
    for slot in fds() {
        if slot.as_ref().is_some_and(|f| f.cloexec) {
            *slot = None;
        }
    }
}

pub fn file(fd: u64) -> Result<FileRef> {
    let slot = fds().get(fd as usize).and_then(Option::as_ref);
    slot.map(|f| f.file.clone()).ok_or(EBADF)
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

/// Put `file` at `fd`, growing the table.
fn put(fd: usize, file: FileRef, cloexec: bool) {
    let fds = fds();
    if fd >= fds.len() {
        fds.resize(fd + 1, None);
    }
    fds[fd] = Some(Fd { file, cloexec });
}

pub fn close(fd: u64) -> Result<u64> {
    let slot = fds().get_mut(fd as usize).ok_or(EBADF)?;
    slot.take().ok_or(EBADF)?;
    Ok(0)
}

pub fn chdir(path: u64) -> Result<u64> {
    cd(lookup(AT_FDCWD as u64, user_cstr(path)?, true)?)
}

pub fn fchdir(fd: u64) -> Result<u64> {
    cd(file(fd)?.borrow().node.clone())
}

fn cd(node: NodeRef) -> Result<u64> {
    if !fs::is_dir(&node) {
        return Err(ENOTDIR);
    }
    files().cwd = node;
    Ok(0)
}

/// Terminal-Bench's path-tracing runs its program in a chroot jail.
pub fn chroot(path: u64) -> Result<u64> {
    let node = lookup(AT_FDCWD as u64, user_cstr(path)?, true)?;
    if !fs::is_dir(&node) {
        return Err(ENOTDIR);
    }
    files().root = node;
    Ok(0)
}

/// Close (or, with CLOSE_RANGE_CLOEXEC, mark close-on-exec) fds `first`
/// through `last` (Python's subprocess closes all but the child's so).
pub fn close_range(first: u64, last: u64, flags: u64) -> Result<u64> {
    if first > last {
        return Err(EINVAL);
    }
    const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;
    let cloexec = flags as u32 & CLOSE_RANGE_CLOEXEC != 0;
    let fds = fds();
    let end = (last.saturating_add(1) as usize).min(fds.len());
    for slot in fds.iter_mut().take(end).skip(first as usize) {
        if !cloexec {
            *slot = None;
        } else if let Some(fd) = slot {
            fd.cloexec = true;
        }
    }
    Ok(0)
}

pub fn getcwd(buf: u64, size: u64) -> Result<u64> {
    let mut path = fs::path_of(&cwd());
    path.push(0);
    if path.len() > size as usize {
        return Err(ERANGE);
    }
    user_bytes_mut(buf, path.len()).copy_from_slice(&path);
    Ok(path.len() as u64)
}

pub fn ioctl(fd: u64, req: u64, arg: u64) -> Result<u64> {
    match req as u32 {
        FIOCLEX | FIONCLEX => set_cloexec(fd, req as u32 == FIOCLEX),
        FIONBIO => {
            let on = u32::from_le_bytes(user_bytes(arg, 4).try_into().unwrap()) != 0;
            let f = file(fd)?;
            let mut f = f.borrow_mut();
            f.flags = if on { f.flags | O_NONBLOCK } else { f.flags & !O_NONBLOCK };
            Ok(0)
        }
        // What a read would get now (the JDK's available() asks a pipe).
        FIONREAD => {
            let f = file(fd)?;
            let n = match &f.borrow().node.borrow().kind {
                Kind::Pipe(s) => s.rx.as_ref().map_or(0, |p| p.borrow().buf.len()),
                _ => return Err(ENOTTY), // glibc's resolver asks a UDP socket, and copes
            };
            user_bytes_mut(arg, 4).copy_from_slice(&(n as u32).to_le_bytes());
            Ok(0)
        }
        _ => {
            file(fd)?;
            // SIGIO is never sent, but nginx's master asks for it on its
            // channel to a worker (and F_SETOWN), and spawns none without.
            if req as u32 == FIOASYNC { Ok(0) } else { Err(ENOTTY) } // nothing is a terminal
        }
    }
}

fn set_cloexec(fd: u64, cloexec: bool) -> Result<u64> {
    let slot = fds().get_mut(fd as usize).and_then(Option::as_mut);
    slot.ok_or(EBADF)?.cloexec = cloexec;
    Ok(0)
}

pub fn fcntl(fd: u64, cmd: u64, arg: u64) -> Result<u64> {
    let f = file(fd)?;
    match cmd as u32 {
        F_DUPFD => install(f, arg as usize, false),
        F_DUPFD_CLOEXEC => install(f, arg as usize, true),
        F_GETFD => {
            let cloexec = fds()[fd as usize].as_ref().unwrap().cloexec;
            Ok(if cloexec { FD_CLOEXEC as u64 } else { 0 })
        }
        F_SETFD => set_cloexec(fd, arg as u32 & FD_CLOEXEC != 0),
        F_SETFL => {
            let mut f = f.borrow_mut();
            let settable = O_NONBLOCK | O_APPEND;
            f.flags = f.flags & !settable | arg as u32 & settable;
            Ok(0)
        }
        F_GETFL => Ok(f.borrow().flags as u64),
        F_SETOWN => Ok(0),
        // Record locks are always granted, as flock's: one environment, few
        // contenders, but a write lock needs the file open to write, a read
        // lock to read, as on Linux (SQLite, closing a read-only connection,
        // deletes the WAL if it gets one). So nothing is in the way: l_type
        // (struct flock's first field) becomes F_UNLCK.
        F_SETLK | F_SETLKW | F_OFD_SETLK | F_OFD_SETLKW => {
            let l_type = i16::from_le_bytes(user_bytes(arg, 2).try_into().unwrap()) as u32;
            match (l_type, f.borrow().flags & O_ACCMODE) {
                (F_WRLCK, O_RDONLY) | (F_RDLCK, O_WRONLY) => Err(EBADF),
                _ => Ok(0),
            }
        }
        F_GETLK | F_OFD_GETLK => {
            user_bytes_mut(arg, 2).copy_from_slice(&(F_UNLCK as i16).to_le_bytes());
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

pub fn dup(fd: u64) -> Result<u64> {
    install(file(fd)?, 0, false)
}

/// dup2 onto the same fd changes nothing (its close-on-exec stays).
pub fn dup2(fd: u64, new: u64) -> Result<u64> {
    if fd == new {
        file(fd)?;
        return Ok(new);
    }
    dup3(fd, new, 0)
}

pub fn dup3(fd: u64, new: u64, flags: u64) -> Result<u64> {
    let file = file(fd)?;
    if new >= MAX_FDS as u64 {
        return Err(EBADF);
    }
    if fd == new {
        return Err(EINVAL);
    }
    put(new as usize, file, flags as u32 & O_CLOEXEC != 0);
    Ok(new)
}
