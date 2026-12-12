//! /proc's files, which the kernel makes rather than the image holds,
//! named at boot, each answering when it is used: those of /proc/self for
//! the running process, and /proc's fixed ones. Only what programs read is
//! here.

use crate::file::FileRef;
use crate::fixed::{RELEASE, VERSION};
use crate::fs::{self, Dir, Kind, NodeRef, mkdir_p, new_node};
use crate::{Result, fd, mm, proc};
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// A file of /proc that the kernel answers when it is used (/proc/self's
/// for the running process).
#[derive(Clone, Copy)]
pub enum ProcFile {
    /// exe: a symlink to the running program's file.
    Exe,
    /// Opened, a file made then of what this gives: /proc/self/maps the
    /// address space as it is now, /proc/cpuinfo and /proc/version their
    /// text (so a boot makes no frames for them).
    Text(fn() -> Vec<u8>),
    /// fd: each name N is fd N's file (bash's <(...) hands a pipe on as
    /// /dev/fd/N, a link here).
    Fd,
    /// task: its link count, 2 and one per thread, which Chrome's sandbox
    /// reads to check a process is single-threaded, and each live thread's
    /// directory, empty, which it waits on to go.
    Task,
}

/// /proc's files, in the tree.
pub fn init() {
    let me = new_node(S_IFDIR | 0o555, Kind::Dir(Dir::default()));
    let file = |mode, file| new_node(mode, Kind::Proc(file));
    let text = |text: fn() -> Vec<u8>| file(S_IFREG | 0o444, ProcFile::Text(text));
    // CPU 0, and of its flags only SSE3's ("pni"), without which Debian's
    // chromium launcher won't start.
    let cpuinfo = || b"processor\t: 0\nflags\t\t: pni\n\n".to_vec();
    // As uname says; LibreOffice's launcher takes /proc for not mounted
    // without it.
    let version = || alloc::format!("Linux version {RELEASE} {VERSION}\n").into_bytes();
    let in_self = [
        (&b"exe"[..], file(S_IFLNK | 0o777, ProcFile::Exe)),
        (b"maps", text(mm::maps)),
        (b"fd", file(S_IFDIR | 0o500, ProcFile::Fd)),
        (b"task", file(S_IFDIR | 0o555, ProcFile::Task)),
    ];
    fs::name_all(&me, in_self);
    let in_proc = [(&b"cpuinfo"[..], text(cpuinfo)), (b"self", me), (b"version", text(version))];
    fs::name_all(&mkdir_p(b"/proc", 0o555), in_proc);
}

/// `name` in /proc/self/fd or /proc/self/task (`dir`).
pub fn child(dir: &NodeRef, name: &[u8]) -> Result<NodeRef> {
    let name = core::str::from_utf8(name).ok();
    let Kind::Proc(file) = dir.borrow().kind else { unreachable!() };
    match file {
        ProcFile::Fd => {
            let fd = name.and_then(|n| n.parse().ok());
            let file = fd.and_then(|fd| fd::get(fd).ok()).ok_or(ENOENT)?;
            Ok(file.borrow().node.clone())
        }
        _ => {
            let tid = name.and_then(|n| n.parse().ok());
            tid.filter(|&tid| proc::is_thread(tid)).ok_or(ENOENT)?;
            Ok(new_node(S_IFDIR | 0o555, Kind::Dir(Dir::default())))
        }
    }
}

/// /proc/self/fd's entries: each open fd, as it is read, a link to its
/// file (Chromium's crash reporter lists them).
pub fn fd_entries() -> Dir {
    let link =
        |f: &FileRef| new_node(S_IFLNK | 0o777, Kind::Symlink(fd_link(&f.borrow().node).into()));
    let fds = fd::open_fds().map(|(n, f)| (alloc::format!("{n}").into_bytes().into(), link(f)));
    Dir::of(fds)
}

/// What /proc/self/fd/N links to: its file's path, or Linux's
/// "kind:[inode]" for a nameless file.
pub fn fd_link(node: &NodeRef) -> Vec<u8> {
    let named = fs::has_name(node);
    let n = node.borrow();
    match n.kind {
        _ if named => fs::path_of(node),
        Kind::Pipe(_) => alloc::format!("pipe:[{}]", n.ino).into_bytes(),
        Kind::Socket(_) => alloc::format!("socket:[{}]", n.ino).into_bytes(),
        _ => alloc::format!("anon_inode:[{}]", n.ino).into_bytes(),
    }
}

/// Whether `path` from `dirfd` names an entry of /proc/self/fd, whose
/// readlink is `fd_link`'s. Only a path through an fd directory takes the
/// second lookup.
pub fn in_fd_dir(dirfd: u64, path: &[u8]) -> Result<bool> {
    if !path.windows(3).any(|w| w == b"fd/") {
        return Ok(false);
    }
    let (dir, _) = fs::resolve_parent(&fs::start(dirfd)?, path)?;
    Ok(matches!(dir.borrow().kind, Kind::Proc(ProcFile::Fd)))
}
