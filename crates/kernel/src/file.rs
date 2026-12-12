//! Open files, the fd table, the cwd, pipes, and the file syscalls. As in
//! Linux, a dup'd or inherited fd shares its open file (and offset) with
//! the original.

use crate::fs::{self, Data, Dev, Kind, NodeRef};
use crate::{BLOCK, Global, Result, console_write, user_bytes, user_bytes_mut, user_cstr};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ops::Bound::{Excluded, Included, Unbounded};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::{FIOCLEX, FIONBIO, FIONCLEX};
use linux_raw_sys::net::{AF_UNIX, SOCK_STREAM};

pub struct OpenFile {
    pub node: NodeRef,
    pos: u64,
    pub flags: u32,
    /// A directory's position and the name of the last entry getdents64
    /// returned there: it resumes after that name, so entries removed
    /// meanwhile don't make it skip others.
    cursor: Option<(u64, Vec<u8>)>,
}

pub type FileRef = Rc<RefCell<OpenFile>>;

pub fn open_file(node: NodeRef, flags: u32) -> FileRef {
    Rc::new(RefCell::new(OpenFile {
        node,
        pos: 0,
        flags,
        cursor: None,
    }))
}

/// Closing a pipe's last read or write end may unblock a process.
impl Drop for OpenFile {
    fn drop(&mut self) {
        let Kind::Pipe { rx, tx } = &self.node.borrow().kind else {
            return;
        };
        if let Some(rx) = rx {
            rx.borrow_mut().readers -= 1;
        }
        if let Some(tx) = tx {
            tx.borrow_mut().writers -= 1;
        }
        crate::proc::event();
    }
}

#[derive(Clone)]
struct Fd {
    file: FileRef,
    cloexec: bool,
}

/// A process's fd table and cwd.
#[derive(Clone)]
pub struct Files {
    fds: Vec<Option<Fd>>,
    cwd: Option<NodeRef>,
}

impl Files {
    /// Stands in for the running process's files in its process slot.
    pub const EMPTY: Files = Files {
        fds: Vec::new(),
        cwd: None,
    };
}

/// The running process's files.
static FILES: Global<Files> = Global::new(Files::EMPTY);
static UMASK: Global<u32> = Global::new(0o022);

fn fds() -> &'static mut Vec<Option<Fd>> {
    &mut FILES.get().fds
}

fn cwd() -> NodeRef {
    FILES.get().cwd.clone().unwrap()
}

/// stdin is the VMM's (a pipe, as under `docker run -i`) or else empty
/// (/dev/null); stdout and stderr share one console.
pub fn init(stdin: bool) {
    let console = open_file(
        fs::new_node(S_IFIFO | 0o600, Kind::Dev(Dev::Console)),
        O_WRONLY,
    );
    let stdin = match stdin {
        true => fs::new_node(S_IFIFO | 0o600, Kind::Dev(Dev::Stdin)),
        false => fs::new_node(S_IFCHR | 0o666, Kind::Dev(Dev::Null)),
    };
    let stdin = open_file(stdin, O_RDONLY);
    let fd = |file| {
        Some(Fd {
            file,
            cloexec: false,
        })
    };
    *FILES.get() = Files {
        fds: alloc::vec![fd(stdin), fd(console.clone()), fd(console)],
        cwd: Some(fs::root()),
    };
}

/// The working directory at boot, created if missing, as docker does.
pub fn set_cwd(path: &[u8]) {
    let mut dir = fs::root();
    for name in path.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
        dir = match fs::resolve(&dir, name, true) {
            Ok(d) => d,
            Err(_) => fs::insert(&dir, name, S_IFDIR | 0o755, fs::empty_dir()).unwrap(),
        };
    }
    FILES.get().cwd = Some(dir);
}

pub fn swap(other: &mut Files) {
    core::mem::swap(FILES.get(), other);
}

pub fn fork() -> Files {
    FILES.get().clone()
}

pub fn exit() {
    *FILES.get() = Files::EMPTY;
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
    let fd = (min..)
        .find(|&i| fds.get(i).is_none_or(|f| f.is_none()))
        .unwrap();
    if fd >= 1024 {
        return Err(EMFILE);
    }
    if fd >= fds.len() {
        fds.resize(fd + 1, None);
    }
    fds[fd] = Some(Fd { file, cloexec });
    Ok(fd as u64)
}

/// Resolve a path argument relative to `dirfd`.
pub fn lookup(dirfd: u64, path: &[u8], follow: bool) -> Result<NodeRef> {
    if path.is_empty() {
        return Err(ENOENT);
    }
    fs::resolve(&start(dirfd)?, path, follow)
}

fn start(dirfd: u64) -> Result<NodeRef> {
    match dirfd as i32 {
        AT_FDCWD => Ok(cwd()),
        _ => Ok(file(dirfd)?.borrow().node.clone()),
    }
}

fn parent_of(dirfd: u64, path: u64) -> Result<(NodeRef, Vec<u8>)> {
    let (dir, name) = fs::resolve_parent(&start(dirfd)?, user_cstr(path)?)?;
    Ok((dir, name.to_vec()))
}

pub fn openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> Result<u64> {
    let flags = flags as u32;
    let path = user_cstr(path)?;
    let node = match lookup(dirfd, path, flags & O_NOFOLLOW == 0) {
        Ok(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return Err(EEXIST),
        Ok(node) => node,
        Err(ENOENT) if flags & O_CREAT != 0 => {
            let (dir, name) = fs::resolve_parent(&start(dirfd)?, path)?;
            let mode = S_IFREG | mode as u32 & 0o7777 & !*UMASK.get();
            fs::insert(&dir, name, mode, Kind::File(Data::Owned(Vec::new())))?
        }
        Err(e) => return Err(e),
    };
    let writable = flags & O_ACCMODE != O_RDONLY;
    match &mut node.borrow_mut().kind {
        Kind::Symlink(_) | Kind::SelfExe => return Err(ELOOP),
        Kind::Dir { .. } if writable => return Err(EISDIR),
        k if flags & O_DIRECTORY != 0 && !matches!(k, Kind::Dir { .. }) => return Err(ENOTDIR),
        Kind::File(d) if writable && flags & O_TRUNC != 0 => d.owned().clear(),
        _ => {}
    }
    install(open_file(node, flags), 0, flags & O_CLOEXEC != 0)
}

pub fn close(fd: u64) -> Result<u64> {
    let slot = fds().get_mut(fd as usize).ok_or(EBADF)?;
    slot.take().ok_or(EBADF)?;
    Ok(0)
}

pub fn read(fd: u64, buf: u64, len: u64) -> Result<u64> {
    let out = user_bytes_mut(buf, len as usize);
    let f = file(fd)?;
    let mut f = f.borrow_mut();
    let n = read_at(&f, out, f.pos)?;
    f.pos += n;
    Ok(n)
}

pub fn pread64(fd: u64, buf: u64, len: u64, off: u64) -> Result<u64> {
    let out = user_bytes_mut(buf, len as usize);
    read_at(&file(fd)?.borrow(), out, off)
}

fn read_at(f: &OpenFile, out: &mut [u8], off: u64) -> Result<u64> {
    if f.flags & O_ACCMODE == O_WRONLY {
        return Err(EBADF);
    }
    let wait = || {
        Err(if f.flags & O_NONBLOCK != 0 {
            EAGAIN
        } else {
            BLOCK
        })
    };
    let n = match &mut f.node.borrow_mut().kind {
        Kind::File(d) => {
            let data = d.bytes();
            let data = &data[(off as usize).min(data.len())..];
            let n = data.len().min(out.len());
            out[..n].copy_from_slice(&data[..n]);
            n
        }
        Kind::Pipe { rx: Some(pipe), .. } => {
            let mut pipe = pipe.borrow_mut();
            if pipe.buf.is_empty() {
                return if pipe.writers > 0 { wait() } else { Ok(0) };
            }
            let n = pipe.buf.len().min(out.len());
            for (o, b) in out.iter_mut().zip(pipe.buf.drain(..n)) {
                *o = b;
            }
            n
        }
        Kind::EventFd(count, semaphore) => {
            if out.len() < 8 {
                return Err(EINVAL);
            }
            if *count == 0 {
                return wait();
            }
            let n = if *semaphore { 1 } else { *count };
            *count -= n;
            out[..8].copy_from_slice(&n.to_le_bytes());
            8
        }
        Kind::Dev(Dev::Stdin) => crate::stdin_read(out),
        Kind::Dir { .. } => return Err(EISDIR),
        _ => 0,
    };
    Ok(n as u64)
}

pub fn write(fd: u64, buf: u64, len: u64) -> Result<u64> {
    write_bytes(&file(fd)?, user_bytes(buf, len as usize))
}

/// A write at `off`, leaving the file position alone.
pub fn pwrite64(fd: u64, buf: u64, len: u64, off: u64) -> Result<u64> {
    let f = file(fd)?;
    let pos = core::mem::replace(&mut f.borrow_mut().pos, off);
    let n = write_bytes(&f, user_bytes(buf, len as usize));
    f.borrow_mut().pos = pos;
    n
}

fn write_bytes(f: &FileRef, bytes: &[u8]) -> Result<u64> {
    let mut f = f.borrow_mut();
    if f.flags & O_ACCMODE == O_RDONLY {
        return Err(EBADF);
    }
    let mut node = f.node.borrow_mut();
    match &mut node.kind {
        Kind::File(d) => {
            let data = d.owned();
            let pos = if f.flags & O_APPEND != 0 {
                data.len()
            } else {
                f.pos as usize
            };
            if data.len() < pos + bytes.len() {
                data.resize(pos + bytes.len(), 0);
            }
            data[pos..pos + bytes.len()].copy_from_slice(bytes);
            drop(node);
            f.pos = (pos + bytes.len()) as u64;
        }
        Kind::Pipe { tx: Some(pipe), .. } => {
            let mut pipe = pipe.borrow_mut();
            if pipe.readers == 0 {
                return Err(EPIPE); // no SIGPIPE yet
            }
            pipe.buf.extend(bytes); // unbounded: writers never block
            crate::proc::event();
        }
        Kind::EventFd(count, _) => {
            let add = u64::from_le_bytes(bytes.get(..8).ok_or(EINVAL)?.try_into().unwrap());
            *count = count.checked_add(add).ok_or(EAGAIN)?;
            crate::proc::event();
        }
        Kind::Dev(Dev::Console) => console_write(bytes),
        _ => {}
    }
    Ok(bytes.len() as u64)
}

pub fn lseek(fd: u64, off: u64, whence: u64) -> Result<u64> {
    let f = file(fd)?;
    let mut f = f.borrow_mut();
    let size = match &f.node.borrow().kind {
        Kind::File(d) => d.bytes().len() as i64,
        Kind::Dir { .. } => 0,
        _ => return Err(ESPIPE),
    };
    let base = match whence as u32 {
        SEEK_SET => 0,
        SEEK_CUR => f.pos as i64,
        SEEK_END => size,
        _ => return Err(EINVAL),
    };
    let pos = base
        .checked_add(off as i64)
        .filter(|&p| p >= 0)
        .ok_or(EINVAL)?;
    f.pos = pos as u64;
    Ok(pos as u64)
}

pub fn ftruncate(fd: u64, len: u64) -> Result<u64> {
    let f = file(fd)?;
    let f = f.borrow();
    match &mut f.node.borrow_mut().kind {
        Kind::File(d) if f.flags & O_ACCMODE != O_RDONLY => d.owned().resize(len as usize, 0),
        _ => return Err(EINVAL),
    }
    Ok(0)
}

pub fn fstat(fd: u64, buf: u64) -> Result<u64> {
    write_stat(buf, &file(fd)?.borrow().node)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    let path = user_cstr(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return fstat(dirfd, buf);
    }
    write_stat(buf, &lookup(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)?)
}

fn write_stat(buf: u64, node: &NodeRef) -> Result<u64> {
    let st = fs::stat(node);
    let bytes =
        unsafe { core::slice::from_raw_parts(&st as *const stat as *const u8, size_of::<stat>()) };
    user_bytes_mut(buf, bytes.len()).copy_from_slice(bytes);
    Ok(0)
}

pub fn getdents64(fd: u64, buf: u64, len: u64) -> Result<u64> {
    let f = file(fd)?;
    let mut f = f.borrow_mut();
    let dir = f.node.clone();
    let parent = fs::parent(&dir);
    let entries = fs::entries(&dir)?;
    let from = match &f.cursor {
        Some((pos, name)) if *pos == f.pos => Some(Excluded(name.clone())),
        _ => (entries.keys().nth((f.pos as usize).saturating_sub(2))).map(|n| Included(n.clone())),
    };
    let mut rest = from
        .into_iter()
        .flat_map(|from| entries.range((from, Unbounded)));
    let out = user_bytes_mut(buf, len as usize);
    let mut used = 0;
    // Positions 0 and 1 are "." and "..", then the entries in name order.
    loop {
        let (node, name): (&NodeRef, &[u8]) = match f.pos {
            0 => (&dir, b"."),
            1 => (&parent, b".."),
            _ => match rest.next() {
                Some((name, node)) => (node, name),
                None => break,
            },
        };
        let (ino, mode) = if Rc::ptr_eq(node, &dir) {
            (0, S_IFDIR) // borrowed mutably by `entries`; its ino is unused
        } else {
            let n = node.borrow();
            (n.ino, n.mode)
        };
        // d_ino, d_off, d_reclen, d_type, name, NUL, padded to 8 bytes.
        let reclen = (19 + name.len() + 1).next_multiple_of(8);
        if used + reclen > out.len() {
            return if used == 0 {
                Err(EINVAL)
            } else {
                Ok(used as u64)
            };
        }
        let rec = &mut out[used..used + reclen];
        rec.fill(0);
        rec[0..8].copy_from_slice(&ino.to_le_bytes());
        rec[8..16].copy_from_slice(&(f.pos + 1).to_le_bytes());
        rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
        rec[18] = (mode >> 12) as u8; // DT_* is the S_IF* type, shifted
        rec[19..19 + name.len()].copy_from_slice(name);
        used += reclen;
        f.pos += 1;
        if f.pos > 2 {
            f.cursor = Some((f.pos, name.to_vec()));
        }
    }
    Ok(used as u64)
}

pub fn readlinkat(dirfd: u64, path: u64, buf: u64, len: u64) -> Result<u64> {
    let node = lookup(dirfd, user_cstr(path)?, false)?;
    let target = fs::link_target(&node).ok_or(EINVAL)?;
    let n = target.len().min(len as usize);
    user_bytes_mut(buf, n).copy_from_slice(&target[..n]);
    Ok(n as u64)
}

/// We run as root: only execute permission can be missing.
pub fn faccessat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let node = lookup(dirfd, user_cstr(path)?, true)?;
    let m = node.borrow().mode;
    if mode as u32 & X_OK != 0 && m & S_IFMT != S_IFDIR && m & 0o111 == 0 {
        return Err(EACCES);
    }
    Ok(0)
}

pub fn mkdirat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let (dir, name) = parent_of(dirfd, path)?;
    let mode = S_IFDIR | mode as u32 & 0o7777 & !*UMASK.get();
    fs::insert(&dir, &name, mode, fs::empty_dir())?;
    Ok(0)
}

pub fn symlinkat(target: u64, dirfd: u64, path: u64) -> Result<u64> {
    let target = user_cstr(target)?.to_vec();
    let (dir, name) = parent_of(dirfd, path)?;
    fs::insert(
        &dir,
        &name,
        S_IFLNK | 0o777,
        Kind::Symlink(Data::Owned(target)),
    )?;
    Ok(0)
}

pub fn linkat(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    let follow = flags as u32 & AT_SYMLINK_FOLLOW != 0;
    let node = lookup(olddirfd, user_cstr(old)?, follow)?;
    let (dir, name) = parent_of(newdirfd, new)?;
    fs::link(&node, &dir, &name)?;
    Ok(0)
}

pub fn unlinkat(dirfd: u64, path: u64, flags: u64) -> Result<u64> {
    let (dir, name) = parent_of(dirfd, path)?;
    fs::remove(&dir, &name, flags as u32 & AT_REMOVEDIR != 0)?;
    Ok(0)
}

pub fn renameat(olddirfd: u64, old: u64, newdirfd: u64, new: u64) -> Result<u64> {
    let (from, old) = parent_of(olddirfd, old)?;
    let (to, new) = parent_of(newdirfd, new)?;
    fs::rename(&from, &old, &to, &new)?;
    Ok(0)
}

pub fn fchmodat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let node = lookup(dirfd, user_cstr(path)?, true)?;
    let mut n = node.borrow_mut();
    n.mode = n.mode & S_IFMT | mode as u32 & 0o7777;
    Ok(0)
}

pub fn umask(mask: u64) -> Result<u64> {
    let old = core::mem::replace(UMASK.get(), mask as u32 & 0o777);
    Ok(old as u64)
}

pub fn chdir(path: u64) -> Result<u64> {
    let node = lookup(AT_FDCWD as u64, user_cstr(path)?, true)?;
    if !fs::is_dir(&node) {
        return Err(ENOTDIR);
    }
    FILES.get().cwd = Some(node);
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

/// Copy from a file to any fd, as read + write. `offset`, if not NULL,
/// replaces the file position.
pub fn sendfile(out: u64, input: u64, offset: u64, count: u64) -> Result<u64> {
    let (out, input) = (file(out)?, file(input)?);
    let mut buf = [0u8; 4096];
    let len = (count as usize).min(buf.len());
    let n = if offset == 0 {
        let mut f = input.borrow_mut();
        let n = read_at(&f, &mut buf[..len], f.pos)?;
        f.pos += n;
        n
    } else {
        let off = user_bytes_mut(offset, 8);
        let pos = u64::from_le_bytes(off[..].try_into().unwrap());
        let n = read_at(&input.borrow(), &mut buf[..len], pos)?;
        off.copy_from_slice(&(pos + n).to_le_bytes());
        n
    };
    write_bytes(&out, &buf[..n as usize])
}

pub fn ioctl(fd: u64, req: u64, arg: u64) -> Result<u64> {
    match req as u32 {
        FIOCLEX | FIONCLEX => set_cloexec(fd, req as u32 == FIOCLEX),
        FIONBIO => {
            let on = u32::from_le_bytes(user_bytes(arg, 4).try_into().unwrap()) != 0;
            let f = file(fd)?;
            let mut f = f.borrow_mut();
            f.flags = if on {
                f.flags | O_NONBLOCK
            } else {
                f.flags & !O_NONBLOCK
            };
            Ok(0)
        }
        _ => file(fd).and(Err(ENOTTY)), // nothing is a terminal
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
        F_GETFD => Ok(fds()[fd as usize].as_ref().unwrap().cloexec as u64),
        F_SETFD => set_cloexec(fd, arg as u32 & FD_CLOEXEC != 0),
        F_SETFL => {
            let mut f = f.borrow_mut();
            let settable = O_NONBLOCK | O_APPEND;
            f.flags = f.flags & !settable | arg as u32 & settable;
            Ok(0)
        }
        F_GETFL => Ok(f.borrow().flags as u64),
        _ => Err(EINVAL),
    }
}

pub fn dup(fd: u64) -> Result<u64> {
    install(file(fd)?, 0, false)
}

pub fn dup3(fd: u64, new: u64, flags: u64) -> Result<u64> {
    let file = file(fd)?;
    if new >= 1024 {
        return Err(EBADF);
    }
    let fds = fds();
    if new as usize >= fds.len() {
        fds.resize(new as usize + 1, None);
    }
    let cloexec = flags as u32 & O_CLOEXEC != 0;
    fds[new as usize] = Some(Fd { file, cloexec });
    Ok(new)
}

pub fn pipe2(fds: u64, flags: u64) -> Result<u64> {
    let pipe = fs::Pipe::new();
    let ends = [
        (Some(pipe.clone()), None, O_RDONLY),
        (None, Some(pipe), O_WRONLY),
    ];
    install_pair(S_IFIFO | 0o600, ends, flags as u32, fds)
}

/// Two connected ends, each reading what the other writes (AF_UNIX
/// SOCK_STREAM only; node uses them for its children's stdio).
pub fn socketpair(domain: u64, ty: u64, sv: u64) -> Result<u64> {
    let ty = ty as u32;
    if domain as u32 != AF_UNIX || ty & 0xf != SOCK_STREAM {
        return Err(EOPNOTSUPP);
    }
    let (a, b) = (fs::Pipe::new(), fs::Pipe::new());
    let ends = [
        (Some(a.clone()), Some(b.clone()), O_RDWR),
        (Some(b), Some(a), O_RDWR),
    ];
    // SOCK_CLOEXEC and SOCK_NONBLOCK are O_CLOEXEC and O_NONBLOCK.
    install_pair(S_IFSOCK | 0o777, ends, ty, sv)
}

type End = (
    Option<Rc<RefCell<fs::Pipe>>>,
    Option<Rc<RefCell<fs::Pipe>>>,
    u32,
);

/// Give each end an fd, and write the two to `out`.
fn install_pair(mode: u32, ends: [End; 2], flags: u32, out: u64) -> Result<u64> {
    let (cloexec, nonblock) = (flags & O_CLOEXEC != 0, flags & O_NONBLOCK);
    for (i, (rx, tx, access)) in ends.into_iter().enumerate() {
        let node = fs::new_node(mode, Kind::Pipe { rx, tx });
        let fd = install(open_file(node, access | nonblock), 0, cloexec)?;
        user_bytes_mut(out + 4 * i as u64, 4).copy_from_slice(&(fd as u32).to_le_bytes());
    }
    Ok(0)
}

/// The file behind `fd`, for mmap.
pub fn node(fd: u64) -> Result<NodeRef> {
    let f = file(fd)?;
    let f = f.borrow();
    match (&f.node.borrow().kind, f.flags & O_ACCMODE) {
        (Kind::File(_), O_RDONLY | O_RDWR) => Ok(f.node.clone()),
        (Kind::File(_), _) => Err(EACCES),
        _ => Err(ENODEV),
    }
}

/// File system statistics: a tmpfs-like answer, the same everywhere.
pub fn statfs(buf: u64) -> Result<u64> {
    let mut st: statfs = unsafe { core::mem::zeroed() };
    (st.f_type, st.f_bsize, st.f_namelen, st.f_frsize) = (TMPFS_MAGIC as _, 4096, 255, 4096);
    (st.f_blocks, st.f_bfree, st.f_bavail) = (1 << 20, 1 << 19, 1 << 19);
    let bytes = unsafe {
        core::slice::from_raw_parts(&st as *const statfs as *const u8, size_of::<statfs>())
    };
    user_bytes_mut(buf, bytes.len()).copy_from_slice(bytes);
    Ok(0)
}
