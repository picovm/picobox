//! Open files and the file syscalls: paths, reading and writing, metadata,
//! directories, pipes and socketpairs. The fd table is in fd.rs.

use crate::fd::{cwd, file, files, install};
use crate::fs::{self, Data, Dev, Kind, NS, NodeRef};
use crate::{
    BLOCK, Result, STDERR, STDOUT, out, user_bytes, user_bytes_mut, user_cstr, write_struct,
};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ops::Bound::{Excluded, Included, Unbounded};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{AF_UNIX, SOCK_SEQPACKET, SOCK_STREAM};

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
    Rc::new(RefCell::new(OpenFile { node, pos: 0, flags, cursor: None }))
}

/// Resolve a path argument relative to `dirfd`.
pub fn lookup(dirfd: u64, path: &[u8], follow: bool) -> Result<NodeRef> {
    if path.is_empty() {
        return Err(ENOENT);
    }
    fs::resolve(&start(dirfd)?, path, follow)
}

fn start(dirfd: u64) -> Result<NodeRef> {
    if dirfd as i32 == AT_FDCWD { Ok(cwd()) } else { Ok(file(dirfd)?.borrow().node.clone()) }
}

fn parent_of(dirfd: u64, path: u64) -> Result<(NodeRef, &'static [u8])> {
    fs::resolve_parent(&start(dirfd)?, user_cstr(path)?)
}

pub fn openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> Result<u64> {
    let flags = flags as u32;
    let path = user_cstr(path)?;
    let node = match lookup(dirfd, path, flags & O_NOFOLLOW == 0) {
        Ok(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return Err(EEXIST),
        Ok(node) => node,
        Err(ENOENT) if flags & O_CREAT != 0 => {
            let (dir, name) = fs::resolve_parent(&start(dirfd)?, path)?;
            let mode = S_IFREG | mode as u32 & 0o7777 & !files().umask;
            fs::insert(&dir, name, mode, Kind::File(Data::Owned(Vec::new())))?
        }
        Err(e) => return Err(e),
    };
    let node = match &mut node.borrow_mut().kind {
        Kind::SelfMaps => fs::new_node(S_IFREG | 0o444, Kind::File(Data::Owned(crate::mm::maps()))),
        Kind::Fifo(pipe) => fs::new_node(S_IFIFO | 0o600, fs::open_fifo(pipe, flags & O_ACCMODE)),
        _ => node.clone(),
    };
    let writable = flags & O_ACCMODE != O_RDONLY;
    let mut n = node.borrow_mut();
    match &mut n.kind {
        Kind::Symlink(_) | Kind::SelfExe => return Err(ELOOP),
        Kind::Dir { .. } if writable => return Err(EISDIR),
        k if flags & O_DIRECTORY != 0 && !matches!(k, Kind::Dir { .. }) => return Err(ENOTDIR),
        Kind::File(d) if writable && flags & O_TRUNC != 0 => {
            *d = Data::Owned(Vec::new()); // not owned(), which copies the image's
            crate::mm::refresh(&mut n, 0, u64::MAX);
            n.mtime = crate::time::wall_ns();
        }
        _ => {}
    }
    drop(n);
    install(open_file(node, flags), 0, flags & O_CLOEXEC != 0)
}

pub fn read(fd: u64, buf: u64, len: u64) -> Result<u64> {
    read_into(fd, user_bytes_mut(buf, len as usize))
}

pub fn read_into(fd: u64, out: &mut [u8]) -> Result<u64> {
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
    let nonblock = f.flags & O_NONBLOCK != 0;
    let wait = || Err(if nonblock { EAGAIN } else { BLOCK });
    let n = match &mut f.node.borrow_mut().kind {
        Kind::File(d) => {
            let data = d.bytes();
            let data = &data[(off as usize).min(data.len())..];
            let n = data.len().min(out.len());
            out[..n].copy_from_slice(&data[..n]);
            n
        }
        Kind::Pipe(stream) => match stream.read(out) {
            Some(n) => n,
            None => return wait(),
        },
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
        Kind::Dev(Dev::Zero) => {
            out.fill(0);
            out.len()
        }
        Kind::Dev(Dev::Random) => {
            crate::sys::random(out);
            out.len()
        }
        Kind::Inet(s) => return crate::net::recv(s, out, nonblock).map(|(n, _)| n),
        Kind::Dir { .. } => return Err(EISDIR),
        _ => 0,
    };
    Ok(n as u64)
}

pub fn write(fd: u64, buf: u64, len: u64) -> Result<u64> {
    write_from(fd, user_bytes(buf, len as usize))
}

pub fn write_from(fd: u64, bytes: &[u8]) -> Result<u64> {
    write_bytes(&file(fd)?, bytes)
}

/// A write at `off`, leaving the file position alone.
pub fn pwrite64(fd: u64, buf: u64, len: u64, off: u64) -> Result<u64> {
    write_at(&file(fd)?, user_bytes(buf, len as usize), off)
}

/// A write at `pos`, the file's position unchanged.
fn write_at(f: &FileRef, bytes: &[u8], pos: u64) -> Result<u64> {
    let old = core::mem::replace(&mut f.borrow_mut().pos, pos);
    let n = write_bytes(f, bytes);
    f.borrow_mut().pos = old;
    n
}

fn write_bytes(f: &FileRef, bytes: &[u8]) -> Result<u64> {
    let mut f = f.borrow_mut();
    if f.flags & O_ACCMODE == O_RDONLY {
        return Err(EBADF);
    }
    let nonblock = f.flags & O_NONBLOCK != 0;
    let mut node = f.node.borrow_mut();
    match &mut node.kind {
        Kind::File(d) => {
            let pos = if f.flags & O_APPEND != 0 { d.bytes().len() } else { f.pos as usize };
            let data = d.grow(pos + bytes.len())?;
            data.resize(data.len().max(pos + bytes.len()), 0);
            data[pos..pos + bytes.len()].copy_from_slice(bytes);
            crate::mm::refresh(&mut node, pos as u64, (pos + bytes.len()) as u64);
            node.mtime = crate::time::wall_ns();
            drop(node);
            f.pos = (pos + bytes.len()) as u64;
        }
        Kind::Pipe(stream) => {
            let n =
                stream.write(bytes).map_err(|e| if e == BLOCK && nonblock { EAGAIN } else { e });
            return crate::proc::sigpipe(n.map(|n| n as u64));
        }
        Kind::EventFd(count, _) => {
            let add = u64::from_le_bytes(bytes.get(..8).ok_or(EINVAL)?.try_into().unwrap());
            *count = count.checked_add(add).ok_or(EAGAIN)?;
            crate::proc::event();
        }
        Kind::Dev(Dev::Stdout) => out(STDOUT, bytes),
        Kind::Dev(Dev::Stderr) => out(STDERR, bytes),
        Kind::Inet(s) => {
            return crate::proc::sigpipe(crate::net::send(s, bytes, &[], nonblock));
        }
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
        // As Linux's: at 0, whatever was asked (Python checks that it can).
        Kind::Dev(Dev::Null | Dev::Zero | Dev::Random) => return Ok(0),
        _ => return Err(ESPIPE),
    };
    let base = match whence as u32 {
        SEEK_SET => 0,
        SEEK_CUR => f.pos as i64,
        SEEK_END => size,
        _ => return Err(EINVAL),
    };
    let pos = base.checked_add(off as i64).filter(|&p| p >= 0).ok_or(EINVAL)?;
    f.pos = pos as u64;
    Ok(pos as u64)
}

pub fn ftruncate(fd: u64, len: u64) -> Result<u64> {
    let f = file(fd)?;
    let f = f.borrow();
    let mut node = f.node.borrow_mut();
    match &mut node.kind {
        Kind::File(d) if f.flags & O_ACCMODE != O_RDONLY => {
            d.grow(len as usize)?.resize(len as usize, 0)
        }
        _ => return Err(EINVAL),
    }
    crate::mm::refresh(&mut node, len, u64::MAX);
    node.mtime = crate::time::wall_ns();
    Ok(0)
}

pub fn fstat(fd: u64, buf: u64) -> Result<u64> {
    write_struct(buf, &fs::stat(&file(fd)?.borrow().node))
}

/// What stat and statx describe: the file at `path` from `dirfd`, or
/// `dirfd`'s with AT_EMPTY_PATH and no path.
fn stat_node(dirfd: u64, path: u64, flags: u64) -> Result<NodeRef> {
    let flags = flags as u32;
    let path = user_cstr(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        Ok(file(dirfd)?.borrow().node.clone())
    } else {
        lookup(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)
    }
}

/// stat's information in statx's form (all it asks for, and no more).
pub fn statx(dirfd: u64, path: u64, flags: u64, buf: u64) -> Result<u64> {
    let st = fs::stat(&stat_node(dirfd, path, flags)?);
    let time =
        |secs, nsec| statx_timestamp { tv_sec: secs as i64, tv_nsec: nsec as u32, __reserved: 0 };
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
    write_struct(buf, &x)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> Result<u64> {
    write_struct(buf, &fs::stat(&stat_node(dirfd, path, flags)?))
}

/// Positions 0 and 1 are "." and "..", then the entries in name order.
const DOTS: u64 = 2;
/// Where d_name starts: after d_ino (8), d_off (8), d_reclen (2), d_type (1).
const NAME: usize = 19;

pub fn getdents64(fd: u64, buf: u64, len: u64) -> Result<u64> {
    let f = file(fd)?;
    let mut f = f.borrow_mut();
    let dir = f.node.clone();
    // Not 0 for ".": glibc's readdir skips those, as deleted. Read before
    // `entries` borrows the directory (the root is its own parent).
    let (dir_ino, parent_ino) = (dir.borrow().ino, fs::parent(&dir).borrow().ino);
    let entries = fs::entries(&dir)?;
    let from = match &f.cursor {
        Some((pos, name)) if *pos == f.pos => Some(Excluded(name.clone())),
        _ => {
            let index = f.pos.saturating_sub(DOTS) as usize;
            entries.keys().nth(index).map(|n| Included(n.clone()))
        }
    };
    // No `from` (past the end): no entries.
    let mut rest = from.into_iter().flat_map(|from| entries.range((from, Unbounded)));
    let out = user_bytes_mut(buf, len as usize);
    let mut used = 0;
    loop {
        let (ino, mode, name): (u64, u32, &[u8]) = match f.pos {
            0 => (dir_ino, S_IFDIR, b"."),
            1 => (parent_ino, S_IFDIR, b".."),
            _ => match rest.next() {
                Some((name, node)) => (node.borrow().ino, node.borrow().mode, name),
                None => break,
            },
        };
        // The name ends in a NUL, and records are padded to 8 bytes.
        let reclen = (NAME + name.len() + 1).next_multiple_of(8);
        if used + reclen > out.len() {
            return if used == 0 { Err(EINVAL) } else { Ok(used as u64) };
        }
        let rec = &mut out[used..used + reclen];
        rec.fill(0);
        rec[0..8].copy_from_slice(&ino.to_le_bytes());
        rec[8..16].copy_from_slice(&(f.pos + 1).to_le_bytes());
        rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
        rec[18] = (mode >> 12) as u8; // DT_* is the S_IF* type, shifted
        rec[NAME..NAME + name.len()].copy_from_slice(name);
        used += reclen;
        f.pos += 1;
        if f.pos > DOTS {
            f.cursor = Some((f.pos, name.to_vec()));
        }
    }
    Ok(used as u64)
}

pub fn readlinkat(dirfd: u64, path: u64, buf: u64, len: u64) -> Result<u64> {
    let name = user_cstr(path)?;
    let node = lookup(dirfd, name, false)?;
    // /proc/self/fd/N links to fd N's file, by its path (systemd finds an
    // fd's so), or a nameless one's kind and inode, as Linux names them.
    // (Only a path through an fd directory takes the second lookup.)
    let through_fd = || name.windows(3).any(|w| w == b"fd/");
    let target = match fs::link_target(&node) {
        Some(target) => target,
        None if through_fd() && matches!(parent_of(dirfd, path)?.0.borrow().kind, Kind::SelfFd) => {
            let named = node.borrow().parent.upgrade().is_some() || Rc::ptr_eq(&node, &fs::root());
            let n = node.borrow();
            match n.kind {
                _ if named => fs::path_of(&node),
                Kind::Pipe(_) => alloc::format!("pipe:[{}]", n.ino).into_bytes(),
                Kind::Inet(_) => alloc::format!("socket:[{}]", n.ino).into_bytes(),
                _ => alloc::format!("anon_inode:[{}]", n.ino).into_bytes(),
            }
        }
        None => return Err(EINVAL),
    };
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
    // ".", "..", and "/" exist (tar makes "." first).
    let (dir, name) = parent_of(dirfd, path).map_err(|e| if e == EINVAL { EEXIST } else { e })?;
    let mode = S_IFDIR | mode as u32 & 0o7777 & !files().umask;
    fs::insert(&dir, name, mode, fs::empty_dir())?;
    Ok(0)
}

pub fn symlinkat(target: u64, dirfd: u64, path: u64) -> Result<u64> {
    let link = Kind::Symlink(Data::Owned(user_cstr(target)?.to_vec()));
    let (dir, name) = parent_of(dirfd, path)?;
    fs::insert(&dir, name, S_IFLNK | 0o777, link)?;
    Ok(0)
}

pub fn linkat(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    let follow = flags as u32 & AT_SYMLINK_FOLLOW != 0;
    let node = lookup(olddirfd, user_cstr(old)?, follow)?;
    let (dir, name) = parent_of(newdirfd, new)?;
    fs::link(&node, &dir, name)?;
    Ok(0)
}

pub fn unlinkat(dirfd: u64, path: u64, flags: u64) -> Result<u64> {
    let (dir, name) = parent_of(dirfd, path)?;
    fs::remove(&dir, name, flags as u32 & AT_REMOVEDIR != 0)?;
    Ok(0)
}

/// renameat with flags: RENAME_NOREPLACE fails on an existing target,
/// RENAME_EXCHANGE swaps the two names.
pub fn renameat2(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    let (from, old) = parent_of(olddirfd, old)?;
    let (to, new) = parent_of(newdirfd, new)?;
    match flags as u32 {
        0 => fs::rename(&from, old, &to, new)?,
        RENAME_NOREPLACE if fs::entries(&to)?.contains_key(new) => return Err(EEXIST),
        RENAME_NOREPLACE => fs::rename(&from, old, &to, new)?,
        RENAME_EXCHANGE => fs::exchange(&from, old, &to, new)?,
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// A symlink's target changes, AT_SYMLINK_NOFOLLOW or not.
pub fn fchmodat(dirfd: u64, path: u64, mode: u64, flags: u64) -> Result<u64> {
    chmod(&stat_node(dirfd, path, flags & AT_EMPTY_PATH as u64)?, mode)
}

pub fn fchmod(fd: u64, mode: u64) -> Result<u64> {
    chmod(&file(fd)?.borrow().node, mode)
}

fn chmod(node: &NodeRef, mode: u64) -> Result<u64> {
    let mut n = node.borrow_mut();
    n.mode = n.mode & S_IFMT | mode as u32 & 0o7777;
    Ok(0)
}

/// Sets a file's modification time (the only time kept; make and tar -x
/// count on it): `times` is two timespecs, access then modification, or
/// NULL for now. The file must exist (busybox's touch creates it on
/// ENOENT). A NULL path is `dirfd` itself (futimens).
pub fn utimensat(dirfd: u64, path: u64, times: u64, flags: u64) -> Result<u64> {
    let node = match path {
        0 => file(dirfd)?.borrow().node.clone(),
        _ => lookup(dirfd, user_cstr(path)?, flags as u32 & AT_SYMLINK_NOFOLLOW == 0)?,
    };
    let (secs, nsec) = match times {
        0 => (0, UTIME_NOW as i64),
        _ => {
            let t = user_bytes(times + 16, 16); // the second: modification
            let word = |i: usize| i64::from_le_bytes(t[i..i + 8].try_into().unwrap());
            (word(0), word(8))
        }
    };
    let mut n = node.borrow_mut();
    match nsec as u32 {
        UTIME_OMIT => {}
        UTIME_NOW => n.mtime = crate::time::wall_ns(),
        _ => n.mtime = secs * NS + nsec,
    }
    Ok(0)
}

pub fn fchownat(dirfd: u64, path: u64, uid: u64, gid: u64, flags: u64) -> Result<u64> {
    chown(&stat_node(dirfd, path, flags)?, uid, gid)
}

pub fn fchown(fd: u64, uid: u64, gid: u64) -> Result<u64> {
    chown(&file(fd)?.borrow().node, uid, gid)
}

/// No permission checks, as for root; -1 leaves an id as it is.
fn chown(node: &NodeRef, uid: u64, gid: u64) -> Result<u64> {
    let n = &mut *node.borrow_mut();
    for (id, new) in [(&mut n.uid, uid as u32), (&mut n.gid, gid as u32)] {
        if new != u32::MAX {
            *id = new;
        }
    }
    Ok(0)
}

/// Copy from a file to any fd, as read + write. `offset`, if not NULL,
/// replaces the file position.
pub fn sendfile(out: u64, input: u64, offset: u64, count: u64) -> Result<u64> {
    splice(input, offset, out, 0, count)
}

/// Copy between fds, as read + write (Linux wants a pipe at one end; GNU
/// grep drains its input into /dev/null so). An offset, if not NULL,
/// stands for that file's position and moves on. A file's position moves
/// by what was written; a pipe's bytes are gone even if the write fails.
pub fn splice(input: u64, in_off: u64, out: u64, out_off: u64, count: u64) -> Result<u64> {
    let (out, input) = (file(out)?, file(input)?);
    let pipe = |f: &FileRef| matches!(f.borrow().node.borrow().kind, Kind::Pipe(_));
    if in_off != 0 && pipe(&input) || out_off != 0 && pipe(&out) {
        return Err(ESPIPE);
    }
    if out.borrow().flags & O_ACCMODE == O_RDONLY {
        return Err(EBADF);
    }
    if count == 0 {
        return Ok(0);
    }
    let at = |off: u64| (off != 0).then(|| crate::user_u64(off));
    // No more than a pipe out has room for: what was read would be lost.
    let room = match &out.borrow().node.borrow().kind {
        Kind::Pipe(stream) => stream.room(),
        Kind::Inet(socket) => crate::net::room(socket),
        _ => usize::MAX,
    };
    if room == 0 {
        return Err(if out.borrow().flags & O_NONBLOCK != 0 { EAGAIN } else { BLOCK });
    }
    let mut buf = [0u8; 4096];
    let len = (count as usize).min(buf.len()).min(room);
    let pos = at(in_off).unwrap_or(input.borrow().pos);
    let n = read_at(&input.borrow(), &mut buf[..len], pos)?;
    let bytes = &buf[..n as usize];
    let written = match at(out_off) {
        None => write_bytes(&out, bytes)?,
        Some(to) => {
            let w = write_at(&out, bytes, to)?;
            crate::write_u64s(out_off, &[to + w]);
            w
        }
    };
    match in_off {
        0 => input.borrow_mut().pos = pos + written,
        _ => crate::write_u64s(in_off, &[pos + written]),
    }
    Ok(written)
}

/// A named pipe, or an empty file; devices aren't made here.
pub fn mknodat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let mode = mode as u32;
    let (ty, kind) = match mode & S_IFMT {
        S_IFIFO => (S_IFIFO, Kind::Fifo(fs::Pipe::fifo())),
        0 | S_IFREG => (S_IFREG, Kind::File(Data::Owned(Vec::new()))),
        _ => return Err(EPERM),
    };
    let (dir, name) = fs::resolve_parent(&start(dirfd)?, user_cstr(path)?)?;
    fs::insert(&dir, name, ty | mode & 0o7777 & !files().umask, kind)?;
    Ok(0)
}

pub fn pipe2(fds: u64, flags: u64) -> Result<u64> {
    let pipe = fs::Pipe::new();
    let ends = [(Some(pipe.clone()), None, O_RDONLY), (None, Some(pipe), O_WRONLY)];
    install_pair(S_IFIFO | 0o600, ends, flags as u32, fds)
}

/// Two connected ends, each reading what the other writes: AF_UNIX
/// SOCK_STREAM (node uses them for its children's stdio), or SOCK_SEQPACKET
/// as a stream (Rust's spawning sends its few bytes so, read at once).
pub fn socketpair(domain: u64, ty: u64, sv: u64) -> Result<u64> {
    let ty = ty as u32;
    if domain as u32 != AF_UNIX || !matches!(ty & 0xf, SOCK_STREAM | SOCK_SEQPACKET) {
        return Err(EOPNOTSUPP);
    }
    let (a, b) = (fs::Pipe::new(), fs::Pipe::new());
    let ends = [(Some(a.clone()), Some(b.clone()), O_RDWR), (Some(b), Some(a), O_RDWR)];
    // SOCK_CLOEXEC and SOCK_NONBLOCK are O_CLOEXEC and O_NONBLOCK.
    install_pair(S_IFSOCK | 0o777, ends, ty, sv)
}

type End = (Option<fs::PipeRef>, Option<fs::PipeRef>, u32);

/// Give each end an fd, and write the two to `out`.
fn install_pair(mode: u32, ends: [End; 2], flags: u32, out: u64) -> Result<u64> {
    let cloexec = flags & O_CLOEXEC != 0;
    let nonblock = flags & O_NONBLOCK;
    for (i, (rx, tx, access)) in ends.into_iter().enumerate() {
        let node = fs::new_node(mode, Kind::Pipe(fs::Stream { rx, tx }));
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
    st.f_type = TMPFS_MAGIC as _;
    st.f_bsize = 4096;
    st.f_frsize = 4096;
    st.f_namelen = 255;
    // 4 GiB in 4 KiB blocks, half of them free.
    st.f_blocks = 1 << 20;
    st.f_bfree = 1 << 19;
    st.f_bavail = 1 << 19;
    write_struct(buf, &st)
}

/// Reads into each buffer in turn, as far as the data goes; once some is
/// read, a read that would block ends it (musl's stdio reads so).
pub fn readv(fd: u64, iov: u64, count: u64) -> Result<u64> {
    vectored(iov, count, |base, len| read(fd, base, len))
}

pub fn writev(fd: u64, iov: u64, count: u64) -> Result<u64> {
    vectored(iov, count, |base, len| write(fd, base, len))
}

/// Each buffer in turn, as Linux does: a short transfer ends the call (a
/// socket takes what it can), and an error once some bytes moved is the
/// next call's (they must not move twice when a blocked call restarts).
fn vectored(iov: u64, count: u64, mut io: impl FnMut(u64, u64) -> Result<u64>) -> Result<u64> {
    let mut total = 0;
    for v in user_bytes(iov, count as usize * 16).chunks(16) {
        let base = u64::from_le_bytes(v[..8].try_into().unwrap());
        let len = u64::from_le_bytes(v[8..].try_into().unwrap());
        let n = match io(base, len) {
            Err(_) if total > 0 => break,
            r => r?,
        };
        total += n;
        if n < len {
            break;
        }
    }
    Ok(total)
}
