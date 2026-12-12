//! The file system: the read-only image the VMM mapped at IMAGE, and the
//! file descriptor table. Writes to files are not supported yet.

use crate::{console_write, user_bytes, user_bytes_mut, user_cstr};
use core::mem::size_of;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::{FIOCLEX, FIONCLEX};
use worldline_image::{Entry, Image};

pub type Result<T> = core::result::Result<T, u32>;

/// Image length, from the boot information.
pub fn image() -> Image<'static> {
    let len = unsafe { (worldline_abi::BOOT as *const u64).read() } as usize;
    let bytes = unsafe { core::slice::from_raw_parts(worldline_abi::IMAGE as *const u8, len) };
    Image::new(bytes).expect("bad image")
}

#[derive(Clone, Copy)]
enum Fd {
    Closed,
    /// Reads as empty; no input yet.
    Stdin,
    Console,
    /// A file or directory; for a directory, `pos` counts entries.
    File {
        entry: u32,
        pos: u64,
    },
}

static mut FDS: [Fd; 256] = {
    let mut fds = [Fd::Closed; 256];
    fds[0] = Fd::Stdin;
    fds[1] = Fd::Console;
    fds[2] = Fd::Console;
    fds
};

/// One CPU and no preemption, so no one else holds this reference.
#[allow(clippy::deref_addrof)] // `&mut FDS` is denied in Rust 2024
fn fds() -> &'static mut [Fd; 256] {
    unsafe { &mut *(&raw mut FDS) }
}

fn fd(fd: u64) -> Result<&'static mut Fd> {
    match fds().get_mut(fd as usize) {
        Some(Fd::Closed) | None => Err(EBADF),
        Some(f) => Ok(f),
    }
}

/// Resolve `path` from `start`, following symlinks, and the last component
/// too if `follow`.
fn resolve(start: Entry, path: &[u8], follow: bool) -> Result<Entry> {
    resolve_depth(start, path, follow, 0)
}

fn resolve_depth(start: Entry, path: &[u8], follow: bool, depth: u32) -> Result<Entry> {
    let img = image();
    let mut cur = if path.starts_with(b"/") {
        img.root()
    } else {
        start
    };
    let mut parts = path
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .peekable();
    while let Some(name) = parts.next() {
        if !cur.is_dir() {
            return Err(ENOTDIR);
        }
        let last = parts.peek().is_none();
        cur = match name {
            b"." => cur,
            b".." => img.entry(cur.parent),
            _ => {
                let next = img.child(&cur, name).ok_or(ENOENT)?;
                if next.is_symlink() && (!last || follow || path.ends_with(b"/")) {
                    if depth == 40 {
                        return Err(ELOOP);
                    }
                    resolve_depth(cur, img.data(&next), true, depth + 1)?
                } else {
                    next
                }
            }
        };
    }
    if path.ends_with(b"/") && !cur.is_dir() {
        return Err(ENOTDIR);
    }
    Ok(cur)
}

/// Resolve a path argument relative to `dirfd`.
pub fn lookup(dirfd: u64, path: &[u8], follow: bool) -> Result<Entry> {
    let start = if dirfd as i32 == AT_FDCWD {
        image().root() // no chdir yet
    } else {
        match fd(dirfd)? {
            Fd::File { entry, .. } => image().entry(*entry),
            _ => return Err(ENOTDIR),
        }
    };
    if path.is_empty() {
        return Err(ENOENT);
    }
    resolve(start, path, follow)
}

pub fn openat(dirfd: u64, path: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    let e = lookup(dirfd, user_cstr(path)?, flags & O_NOFOLLOW == 0)?;
    if flags & O_ACCMODE != O_RDONLY || flags & (O_CREAT | O_TRUNC) != 0 {
        return Err(EROFS);
    }
    if e.is_symlink() {
        return Err(ELOOP);
    }
    if flags & O_DIRECTORY != 0 && !e.is_dir() {
        return Err(ENOTDIR);
    }
    let n = fds()
        .iter()
        .position(|f| matches!(f, Fd::Closed))
        .ok_or(EMFILE)?;
    fds()[n] = Fd::File {
        entry: e.index,
        pos: 0,
    };
    Ok(n as u64)
}

pub fn close(n: u64) -> Result<u64> {
    *fd(n)? = Fd::Closed;
    Ok(0)
}

pub fn read(n: u64, buf: u64, len: u64) -> Result<u64> {
    match fd(n)? {
        Fd::Stdin => Ok(0),
        Fd::Console | Fd::Closed => Err(EBADF),
        Fd::File { entry, pos } => {
            let got = read_at(*entry, buf, len, *pos)?;
            *pos += got;
            Ok(got)
        }
    }
}

pub fn pread64(n: u64, buf: u64, len: u64, off: u64) -> Result<u64> {
    match fd(n)? {
        Fd::File { entry, .. } => read_at(*entry, buf, len, off),
        _ => Err(ESPIPE),
    }
}

fn read_at(entry: u32, buf: u64, len: u64, off: u64) -> Result<u64> {
    let img = image();
    let e = img.entry(entry);
    if e.is_dir() {
        return Err(EISDIR);
    }
    let data = img.data(&e);
    let data = &data[(off as usize).min(data.len())..];
    let n = data.len().min(len as usize);
    user_bytes_mut(buf, n).copy_from_slice(&data[..n]);
    Ok(n as u64)
}

pub fn write(n: u64, buf: u64, len: u64) -> Result<u64> {
    match fd(n)? {
        Fd::Console => {
            console_write(user_bytes(buf, len as usize));
            Ok(len)
        }
        _ => Err(EBADF),
    }
}

pub fn lseek(n: u64, off: u64, whence: u64) -> Result<u64> {
    let Fd::File { entry, pos } = fd(n)? else {
        return Err(ESPIPE);
    };
    let base = match whence as u32 {
        SEEK_SET => 0,
        SEEK_CUR => *pos as i64,
        SEEK_END => image().entry(*entry).size as i64,
        _ => return Err(EINVAL),
    };
    let new = base
        .checked_add(off as i64)
        .filter(|&p| p >= 0)
        .ok_or(EINVAL)?;
    *pos = new as u64;
    Ok(new as u64)
}

pub fn fstat(n: u64, buf: u64) -> Result<u64> {
    let st = match fd(n)? {
        Fd::Stdin => special_stat(S_IFCHR | 0o666), // like /dev/null
        Fd::Console => special_stat(S_IFIFO | 0o600), // like a pipe
        Fd::File { entry, .. } => entry_stat(&image().entry(*entry)),
        Fd::Closed => return Err(EBADF),
    };
    write_stat(buf, st)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    let path = user_cstr(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return fstat(dirfd, buf);
    }
    let e = lookup(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    write_stat(buf, entry_stat(&e))
}

fn write_stat(buf: u64, st: stat) -> Result<u64> {
    let bytes =
        unsafe { core::slice::from_raw_parts(&st as *const stat as *const u8, size_of::<stat>()) };
    user_bytes_mut(buf, bytes.len()).copy_from_slice(bytes);
    Ok(0)
}

fn special_stat(mode: u32) -> stat {
    let mut st: stat = unsafe { core::mem::zeroed() };
    st.st_mode = mode as _;
    st.st_nlink = 1;
    st.st_blksize = 4096;
    st
}

fn entry_stat(e: &Entry) -> stat {
    let img = image();
    let mut st = special_stat(e.mode);
    st.st_dev = 1;
    st.st_ino = e.index as u64 + 1;
    st.st_uid = e.uid as _;
    st.st_gid = e.gid as _;
    if e.is_dir() {
        st.st_size = 4096;
        st.st_nlink = 2 + img.children(e).filter(Entry::is_dir).count() as u64;
    } else {
        st.st_size = e.size as _;
    }
    st.st_blocks = (st.st_size + 511) / 512;
    (st.st_atime, st.st_mtime, st.st_ctime) = (e.mtime as _, e.mtime as _, e.mtime as _);
    st
}

pub fn getdents64(n: u64, buf: u64, len: u64) -> Result<u64> {
    let Fd::File { entry, pos } = fd(n)? else {
        return Err(ENOTDIR);
    };
    let img = image();
    let dir = img.entry(*entry);
    if !dir.is_dir() {
        return Err(ENOTDIR);
    }
    let out = user_bytes_mut(buf, len as usize);
    let mut used = 0;
    // Positions 0 and 1 are "." and "..", then the children in order.
    loop {
        let (e, name): (Entry, &[u8]) = match *pos {
            0 => (dir, b"."),
            1 => (img.entry(dir.parent), b".."),
            p => match img.nth_child(&dir, p - 2) {
                Some(e) => (e, img.name(&e)),
                None => break,
            },
        };
        // d_ino, d_off, d_reclen, d_type, name, NUL, padded to 8 bytes.
        let reclen = (19 + name.len() + 1).next_multiple_of(8);
        if used + reclen > out.len() {
            if used == 0 {
                return Err(EINVAL);
            }
            break;
        }
        let rec = &mut out[used..used + reclen];
        rec.fill(0);
        rec[0..8].copy_from_slice(&(e.index as u64 + 1).to_le_bytes());
        rec[8..16].copy_from_slice(&(*pos + 1).to_le_bytes());
        rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
        rec[18] = (e.mode >> 12) as u8; // DT_* is the S_IF* type, shifted
        rec[19..19 + name.len()].copy_from_slice(name);
        used += reclen;
        *pos += 1;
    }
    Ok(used as u64)
}

pub fn readlinkat(dirfd: u64, path: u64, buf: u64, len: u64) -> Result<u64> {
    let e = lookup(dirfd, user_cstr(path)?, false)?;
    if !e.is_symlink() {
        return Err(EINVAL);
    }
    let target = image().data(&e);
    let n = target.len().min(len as usize);
    user_bytes_mut(buf, n).copy_from_slice(&target[..n]);
    Ok(n as u64)
}

pub fn faccessat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let e = lookup(dirfd, user_cstr(path)?, true)?;
    let mode = mode as u32;
    if mode & W_OK != 0 {
        return Err(EROFS);
    }
    // We run as root: only execute permission can be missing.
    if mode & X_OK != 0 && !e.is_dir() && e.mode & 0o111 == 0 {
        return Err(EACCES);
    }
    Ok(0)
}

/// Copy from a file to any fd, as read + write. `offset`, if not NULL,
/// replaces the file position.
pub fn sendfile(out: u64, input: u64, offset: u64, count: u64) -> Result<u64> {
    let mut buf = [0u8; 4096];
    let ptr = buf.as_mut_ptr() as u64;
    let len = count.min(buf.len() as u64);
    let n = if offset == 0 {
        read(input, ptr, len)?
    } else {
        let off = user_bytes_mut(offset, 8);
        let pos = u64::from_le_bytes(off[..].try_into().unwrap());
        let n = pread64(input, ptr, len, pos)?;
        off.copy_from_slice(&(pos + n).to_le_bytes());
        n
    };
    write(out, ptr, n)
}

/// Nothing is a terminal; close-on-exec is moot without execve.
pub fn ioctl(n: u64, req: u64) -> Result<u64> {
    fd(n)?;
    match req as u32 {
        FIOCLEX | FIONCLEX => Ok(0),
        _ => Err(ENOTTY),
    }
}

pub fn fcntl(n: u64, cmd: u64, arg: u64) -> Result<u64> {
    let f = *fd(n)?;
    match cmd as u32 {
        F_DUPFD | F_DUPFD_CLOEXEC => dup(n, arg),
        F_GETFD | F_SETFD | F_SETFL => Ok(0),
        F_GETFL => Ok(if matches!(f, Fd::Console) {
            O_WRONLY
        } else {
            O_RDONLY
        } as u64),
        _ => Err(EINVAL),
    }
}

/// Duplicate `n` into the lowest free fd >= `min`.
pub fn dup(n: u64, min: u64) -> Result<u64> {
    let f = *fd(n)?;
    let free = fds()
        .iter()
        .skip(min as usize)
        .position(|f| matches!(f, Fd::Closed));
    let new = min as usize + free.ok_or(EMFILE)?;
    fds()[new] = f;
    Ok(new as u64)
}

pub fn dup2(n: u64, new: u64) -> Result<u64> {
    let f = *fd(n)?;
    *fds().get_mut(new as usize).ok_or(EBADF)? = f;
    Ok(new)
}
