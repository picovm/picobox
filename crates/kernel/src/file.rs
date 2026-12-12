//! Open files, the fd table, the cwd, and the file syscalls. As in Linux, a
//! dup'd fd shares its open file (and offset) with the original.

use crate::fs::{self, Data, Dev, Kind, NodeRef};
use crate::{Global, Result, console_write, user_bytes, user_bytes_mut, user_cstr};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::{FIOCLEX, FIONCLEX};

pub struct OpenFile {
    node: NodeRef,
    pos: u64,
    flags: u32,
}

type FileRef = Rc<RefCell<OpenFile>>;

static FDS: Global<Vec<Option<FileRef>>> = Global::new(Vec::new());
static CWD: Global<Option<NodeRef>> = Global::new(None);
static UMASK: Global<u32> = Global::new(0o022);

fn fds() -> &'static mut Vec<Option<FileRef>> {
    FDS.get()
}

fn cwd() -> NodeRef {
    CWD.get().clone().unwrap()
}

/// stdin reads as empty (/dev/null); stdout and stderr share one console.
pub fn init() {
    *CWD.get() = Some(fs::root());
    let open = |node, flags| {
        Some(Rc::new(RefCell::new(OpenFile {
            node,
            pos: 0,
            flags,
        })))
    };
    let console = open(
        fs::new_node(S_IFIFO | 0o600, Kind::Dev(Dev::Console)),
        O_WRONLY,
    );
    *fds() = alloc::vec![
        open(
            fs::new_node(S_IFCHR | 0o666, Kind::Dev(Dev::Null)),
            O_RDONLY
        ),
        console.clone(),
        console,
    ];
}

fn file(fd: u64) -> Result<FileRef> {
    fds().get(fd as usize).cloned().flatten().ok_or(EBADF)
}

/// Put `f` at the lowest free fd >= `min`.
fn install(f: FileRef, min: usize) -> Result<u64> {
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
    fds[fd] = Some(f);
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
        Kind::Symlink(_) => return Err(ELOOP),
        Kind::Dir { .. } if writable => return Err(EISDIR),
        k if flags & O_DIRECTORY != 0 && !matches!(k, Kind::Dir { .. }) => return Err(ENOTDIR),
        Kind::File(d) if writable && flags & O_TRUNC != 0 => d.owned().clear(),
        _ => {}
    }
    install(
        Rc::new(RefCell::new(OpenFile {
            node,
            pos: 0,
            flags,
        })),
        0,
    )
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
    let n = match &f.node.borrow().kind {
        Kind::File(d) => {
            let data = d.bytes();
            let data = &data[(off as usize).min(data.len())..];
            let n = data.len().min(out.len());
            out[..n].copy_from_slice(&data[..n]);
            n
        }
        Kind::Dir { .. } => return Err(EISDIR),
        Kind::Dev(Dev::Zero) => {
            out.fill(0);
            out.len()
        }
        Kind::Dev(Dev::Random) => {
            out.iter_mut().for_each(|b| *b = crate::sys::random_byte());
            out.len()
        }
        _ => 0,
    };
    Ok(n as u64)
}

pub fn write(fd: u64, buf: u64, len: u64) -> Result<u64> {
    write_bytes(&file(fd)?, user_bytes(buf, len as usize))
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
    let out = user_bytes_mut(buf, len as usize);
    let mut used = 0;
    // Positions 0 and 1 are "." and "..", then the entries in name order.
    loop {
        let (node, name): (&NodeRef, &[u8]) = match f.pos {
            0 => (&dir, b"."),
            1 => (&parent, b".."),
            p => match entries.iter().nth(p as usize - 2) {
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
    }
    Ok(used as u64)
}

pub fn readlinkat(dirfd: u64, path: u64, buf: u64, len: u64) -> Result<u64> {
    let node = lookup(dirfd, user_cstr(path)?, false)?;
    let Kind::Symlink(target) = &node.borrow().kind else {
        return Err(EINVAL);
    };
    let n = target.bytes().len().min(len as usize);
    user_bytes_mut(buf, n).copy_from_slice(&target.bytes()[..n]);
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
    *CWD.get() = Some(node);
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

/// Nothing is a terminal; close-on-exec is moot without execve.
pub fn ioctl(fd: u64, req: u64) -> Result<u64> {
    file(fd)?;
    match req as u32 {
        FIOCLEX | FIONCLEX => Ok(0),
        _ => Err(ENOTTY),
    }
}

pub fn fcntl(fd: u64, cmd: u64, arg: u64) -> Result<u64> {
    let f = file(fd)?;
    match cmd as u32 {
        F_DUPFD | F_DUPFD_CLOEXEC => install(f, arg as usize),
        F_GETFD | F_SETFD | F_SETFL => Ok(0),
        F_GETFL => Ok(f.borrow().flags as u64),
        _ => Err(EINVAL),
    }
}

pub fn dup(fd: u64) -> Result<u64> {
    install(file(fd)?, 0)
}

pub fn dup2(fd: u64, new: u64) -> Result<u64> {
    let f = file(fd)?;
    if new >= 1024 {
        return Err(EBADF);
    }
    let fds = fds();
    if new as usize >= fds.len() {
        fds.resize(new as usize + 1, None);
    }
    fds[new as usize] = Some(f);
    Ok(new)
}

/// Everything is always ready: files, the console, /dev/null. There are no
/// pipes or sockets yet.
pub fn ppoll(fds: u64, count: u64) -> Result<u64> {
    let mut ready = 0;
    // struct pollfd: fd (i32), events (i16), revents (i16).
    for p in user_bytes_mut(fds, count as usize * 8).chunks_mut(8) {
        let fd = i32::from_le_bytes(p[..4].try_into().unwrap());
        let events = u16::from_le_bytes(p[4..6].try_into().unwrap());
        let revents = match fd {
            ..0 => 0,
            _ if file(fd as u64).is_err() => POLLNVAL as u16,
            _ => events & (POLLIN | POLLOUT) as u16,
        };
        p[6..].copy_from_slice(&revents.to_le_bytes());
        ready += (revents != 0) as u64;
    }
    Ok(ready)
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
