//! Open files and the file syscalls: paths, reading and writing, metadata,
//! directories, pipes and socketpairs. The fd table is in fd.rs.

use crate::fd::{cwd, file, install};
use crate::fs::{self, Data, Dev, Kind, NodeRef};
use crate::{
    BLOCK, Global, Result, STDERR, STDOUT, out, user_bytes, user_bytes_mut, user_cstr, write_struct,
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
    Rc::new(RefCell::new(OpenFile {
        node,
        pos: 0,
        flags,
        cursor: None,
    }))
}

static UMASK: Global<u32> = Global::new(0o022);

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
    let node = match node.borrow().kind {
        Kind::SelfMaps => fs::new_node(S_IFREG | 0o444, Kind::File(Data::Owned(crate::mm::maps()))),
        _ => node.clone(),
    };
    let writable = flags & O_ACCMODE != O_RDONLY;
    let mut n = node.borrow_mut();
    match &mut n.kind {
        Kind::Symlink(_) | Kind::SelfExe => return Err(ELOOP),
        Kind::Dir { .. } if writable => return Err(EISDIR),
        k if flags & O_DIRECTORY != 0 && !matches!(k, Kind::Dir { .. }) => return Err(ENOTDIR),
        Kind::File(d) if writable && flags & O_TRUNC != 0 => {
            d.owned().clear();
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
        Kind::Inet(s) => {
            return crate::net::recv(s, out, f.flags & O_NONBLOCK != 0).map(|(n, _)| n);
        }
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
            crate::mm::refresh(&mut node, pos as u64, (pos + bytes.len()) as u64);
            node.mtime = crate::time::wall_ns();
            drop(node);
            f.pos = (pos + bytes.len()) as u64;
        }
        Kind::Pipe(stream) => {
            stream.write(bytes)?;
        }
        Kind::EventFd(count, _) => {
            let add = u64::from_le_bytes(bytes.get(..8).ok_or(EINVAL)?.try_into().unwrap());
            *count = count.checked_add(add).ok_or(EAGAIN)?;
            crate::proc::event();
        }
        Kind::Dev(Dev::Stdout) => out(STDOUT, bytes),
        Kind::Dev(Dev::Stderr) => out(STDERR, bytes),
        Kind::Inet(s) => return crate::net::send(s, bytes, &[], f.flags & O_NONBLOCK != 0),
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
    let mut node = f.node.borrow_mut();
    match &mut node.kind {
        Kind::File(d) if f.flags & O_ACCMODE != O_RDONLY => d.owned().resize(len as usize, 0),
        _ => return Err(EINVAL),
    }
    crate::mm::refresh(&mut node, len, u64::MAX);
    node.mtime = crate::time::wall_ns();
    Ok(0)
}

pub fn fstat(fd: u64, buf: u64) -> Result<u64> {
    write_stat(buf, &file(fd)?.borrow().node)
}

/// What stat and statx describe: the file at `path` from `dirfd`, or
/// `dirfd`'s with AT_EMPTY_PATH and no path.
fn stat_node(dirfd: u64, path: u64, flags: u64) -> Result<NodeRef> {
    let (flags, path) = (flags as u32, user_cstr(path)?);
    match path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        true => Ok(file(dirfd)?.borrow().node.clone()),
        false => lookup(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0),
    }
}

/// stat's information in statx's form (all it asks for, and no more).
pub fn statx(dirfd: u64, path: u64, flags: u64, buf: u64) -> Result<u64> {
    let st = fs::stat(&stat_node(dirfd, path, flags)?);
    let time = |secs: u64, nsec: u64| statx_timestamp {
        tv_sec: secs as i64,
        tv_nsec: nsec as u32,
        __reserved: 0,
    };
    let mut x: statx = unsafe { core::mem::zeroed() };
    x.stx_mask = STATX_BASIC_STATS;
    (x.stx_blksize, x.stx_nlink) = (st.st_blksize as u32, st.st_nlink as u32);
    (x.stx_uid, x.stx_gid, x.stx_mode) = (st.st_uid, st.st_gid, st.st_mode as u16);
    (x.stx_ino, x.stx_size, x.stx_blocks) = (st.st_ino, st.st_size as u64, st.st_blocks as u64);
    x.stx_atime = time(st.st_atime as u64, st.st_atime_nsec as u64);
    x.stx_ctime = time(st.st_ctime as u64, st.st_ctime_nsec as u64);
    x.stx_mtime = time(st.st_mtime as u64, st.st_mtime_nsec as u64);
    x.stx_dev_minor = st.st_dev as u32;
    write_struct(buf, &x);
    Ok(0)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> Result<u64> {
    write_stat(buf, &stat_node(dirfd, path, flags)?)
}

fn write_stat(buf: u64, node: &NodeRef) -> Result<u64> {
    write_struct(buf, &fs::stat(node));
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
    // ".", "..", and "/" exist (tar makes "." first).
    let (dir, name) = parent_of(dirfd, path).map_err(|e| if e == EINVAL { EEXIST } else { e })?;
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

/// renameat with flags: RENAME_NOREPLACE fails on an existing target,
/// RENAME_EXCHANGE swaps the two names.
pub fn renameat2(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    let (from, old) = parent_of(olddirfd, old)?;
    let (to, new) = parent_of(newdirfd, new)?;
    match flags as u32 {
        0 => fs::rename(&from, &old, &to, &new)?,
        RENAME_NOREPLACE if fs::entries(&to)?.contains_key(&new) => return Err(EEXIST),
        RENAME_NOREPLACE => fs::rename(&from, &old, &to, &new)?,
        RENAME_EXCHANGE => fs::exchange(&from, &old, &to, &new)?,
        _ => return Err(EINVAL),
    }
    Ok(0)
}

pub fn fchmodat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    chmod(&lookup(dirfd, user_cstr(path)?, true)?, mode)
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
        _ => lookup(
            dirfd,
            user_cstr(path)?,
            flags as u32 & AT_SYMLINK_NOFOLLOW == 0,
        )?,
    };
    let (secs, nsec) = match times {
        0 => (0, UTIME_NOW as i64),
        _ => {
            let t = user_bytes(times + 16, 16);
            let word = |i: usize| i64::from_le_bytes(t[i..i + 8].try_into().unwrap());
            (word(0), word(8))
        }
    };
    let mut n = node.borrow_mut();
    match nsec as u32 {
        UTIME_OMIT => {}
        UTIME_NOW => n.mtime = crate::time::wall_ns(),
        _ => n.mtime = secs * 1_000_000_000 + nsec,
    }
    Ok(0)
}

pub fn fchownat(dirfd: u64, path: u64, uid: u64, gid: u64, flags: u64) -> Result<u64> {
    let (flags, path) = (flags as u32, user_cstr(path)?);
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return fchown(dirfd, uid, gid);
    }
    chown(
        &lookup(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)?,
        uid,
        gid,
    )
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

pub fn umask(mask: u64) -> Result<u64> {
    let old = core::mem::replace(UMASK.get(), mask as u32 & 0o777);
    Ok(old as u64)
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

pub fn pipe2(fds: u64, flags: u64) -> Result<u64> {
    let pipe = fs::Pipe::new();
    let ends = [
        (Some(pipe.clone()), None, O_RDONLY),
        (None, Some(pipe), O_WRONLY),
    ];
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
    let ends = [
        (Some(a.clone()), Some(b.clone()), O_RDWR),
        (Some(b), Some(a), O_RDWR),
    ];
    // SOCK_CLOEXEC and SOCK_NONBLOCK are O_CLOEXEC and O_NONBLOCK.
    install_pair(S_IFSOCK | 0o777, ends, ty, sv)
}

type End = (Option<fs::PipeRef>, Option<fs::PipeRef>, u32);

/// Give each end an fd, and write the two to `out`.
fn install_pair(mode: u32, ends: [End; 2], flags: u32, out: u64) -> Result<u64> {
    let (cloexec, nonblock) = (flags & O_CLOEXEC != 0, flags & O_NONBLOCK);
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
    (st.f_type, st.f_bsize, st.f_namelen, st.f_frsize) = (TMPFS_MAGIC as _, 4096, 255, 4096);
    (st.f_blocks, st.f_bfree, st.f_bavail) = (1 << 20, 1 << 19, 1 << 19);
    write_struct(buf, &st);
    Ok(0)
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
