//! The kernel's files with no storage behind them, Linux's pseudo file
//! systems: the devices, then /proc.

use crate::file::{FileRef, Target};
use crate::fs::{self, At, Dir, Found, InodeRef, Kind, Pages, new_inode};
use crate::{Global, Result, fd, mm, proc};
use kernook_image::meta::Meta;
use kernook_image::{DEV_NULL, DEV_RANDOM, DEV_URANDOM, DEV_ZERO};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// A read of device `number` (its record's `off`), one of /dev's, which our
/// layer over every image names (`import::ours`; an image's own devices
/// aren't imported): zeros, random bytes, or the end.
pub fn dev_read(number: u32, out: &mut [u8]) -> usize {
    match number {
        DEV_NULL => return 0,
        // A page at a time, as time::random: a buffer running into a gap
        // stops there, not after a length the program may make huge.
        DEV_ZERO => {
            for page in out.chunks_mut(4096).take_while(|_| !mm::absorbed()) {
                page.fill(0);
            }
        }
        DEV_RANDOM | DEV_URANDOM => crate::time::random(out),
        _ => unreachable!("device {number:#x}"),
    }
    out.len()
}

// /proc's files, which the kernel makes rather than the image holds: our
// layer names /proc and /proc/self, and /proc's two constant files
// (cpuinfo, version), and each other name in them is made as it is looked
// up, /proc/self's as /proc/<pid>'s of the running process.
// So a fork or exit pays nothing and none goes stale (procps's ps, pgrep,
// and pkill read /proc/<pid>: TUA-Bench's 034, 107, 109). Only what
// programs read is here.

/// A file of /proc that the kernel answers when it is used.
#[derive(Clone, Copy)]
pub enum ProcFile {
    /// /proc/self/maps: looked up, a file of the address space as it is at
    /// an open's first read (`OpenFile::make_maps`).
    Maps,
    /// fd: each name N is fd N's file (bash's <(...) hands a pipe on as
    /// /dev/fd/N, a link here).
    Fd,
    /// task: its link count, 2 and one per thread, which Chrome's sandbox
    /// reads to check a process is single-threaded, and each live thread's
    /// directory, empty, which it waits on to go.
    Task,
    /// /proc/<pid>: its exe, cmdline, stat, and status, and the running
    /// process's maps, fd, and task.
    Pid(u32),
}

/// The names /proc/self lists: those `pid_file` answers (`boot_files`
/// checks them).
const SELF_NAMES: [&[u8]; 7] = [b"cmdline", b"exe", b"fd", b"maps", b"stat", b"status", b"task"];

/// A task's name's room in Linux, its NUL included (comm).
const TASK_COMM_LEN: usize = 16;

/// The inode numbers of /proc and /proc/self, our layer's
/// (compared, as a getdents or a missed name asks).
static PROC: Global<[u64; 2]> = Global::new([0; 2]);

/// /proc's and /proc/self's numbers, found in the image's `meta` (an
/// inode's is its place there, plus one): boot makes nothing for /proc.
pub fn init_proc(meta: &Meta) {
    let child = |dir: u32, name: &[u8]| {
        let dir = &meta.inodes[dir as usize];
        meta.children(dir)[meta.search(dir, name).unwrap()].ino
    };
    let proc = child(meta.dentries[0].ino, b"proc");
    *PROC.get() = [proc as u64 + 1, child(proc, b"self") as u64 + 1];
}

/// Whether inode `ino` is /proc (0) or /proc/self (1).
pub fn proc_which(ino: u64) -> Option<usize> {
    PROC.get().iter().position(|&proc| proc == ino)
}

/// What the listing of /proc (`which` 0) or /proc/self (1) adds to its
/// names in the metadata: in /proc each process's directory, in /proc/self
/// its files, each looked up to be listed (so its stat's text is made too;
/// with RAM full, a file whose text can't be made isn't listed). A `Dir`,
/// not a `Result`: getdents64's `?` on it cost every directory's listing
/// (rm conda +0.20%).
pub fn proc_entries(which: usize) -> Dir {
    if which == 0 {
        let pid_name = |pid| alloc::format!("{pid}").into_bytes().into();
        return Dir::of(proc::processes().map(|p| (pid_name(p.pid), pid_dir(p.pid))));
    }
    let file = |&name: &&[u8]| Some((name.into(), lookup_proc(which, name).ok()?));
    Dir::of(SELF_NAMES.iter().filter_map(file))
}

/// A name not in the metadata: in /proc (`which` 0), the directory of the
/// process it numbers; in /proc/self (1), the running process's file.
pub fn lookup_proc(which: usize, name: &[u8]) -> Result<InodeRef> {
    if which == 1 {
        return pid_file(proc::getpid()? as u32, name);
    }
    let pid = core::str::from_utf8(name).ok().and_then(|n| n.parse().ok());
    // A process's number as Linux writes it: "+1" and "01" aren't.
    let named = |&pid: &u32| name == alloc::format!("{pid}").as_bytes();
    let pid = pid.filter(named).filter(|&pid| proc::find(pid).is_some());
    Ok(pid_dir(pid.ok_or(ENOENT)?))
}

/// A process's directory, as it is listed or looked up.
fn pid_dir(pid: u32) -> InodeRef {
    new_inode(S_IFDIR | 0o555, Kind::Proc(ProcFile::Pid(pid)))
}

/// /proc/<pid>'s `name`, made from the process as it is now: maps, fd,
/// and task only the running process's.
fn pid_file(pid: u32, name: &[u8]) -> Result<InodeRef> {
    let p = proc::find(pid).ok_or(ENOENT)?;
    let space = match &p.state {
        proc::State::Live { mm: Some(mm), .. } => Some(&*mm.get()),
        _ => None, // a zombie's
    };
    let mine = pid == proc::getpid()? as u32;
    let (mode, kind) = match name {
        b"exe" => {
            let exe = space.and_then(|s| s.exe.borrow().path()).unwrap_or_default();
            (S_IFLNK | 0o777, Kind::Symlink(exe.into()))
        }
        b"maps" if mine => (S_IFREG | 0o444, Kind::Proc(ProcFile::Maps)),
        b"fd" if mine => (S_IFDIR | 0o500, Kind::Proc(ProcFile::Fd)),
        b"task" if mine => (S_IFDIR | 0o555, Kind::Proc(ProcFile::Task)),
        _ => return pid_text(p, space, name),
    };
    Ok(new_inode(mode, kind))
}

/// /proc/<pid>'s cmdline, stat, or status (`name`), of process `p`, whose
/// space is `space` (none for a zombie), as a file of its text.
fn pid_text(p: &proc::Process, space: Option<&mm::Mm>, name: &[u8]) -> Result<InodeRef> {
    let pid = p.pid;
    // Its program's file's name, at most 15 bytes (none once it exits).
    let comm = space.map(|s| s.exe.borrow().name()).unwrap_or_default();
    let comm = core::str::from_utf8(&comm[..comm.len().min(TASK_COMM_LEN - 1)]).unwrap_or("?");
    // A zombie, or else sleeping (ps's own too: no task asks).
    let state = if matches!(p.state, proc::State::Zombie(_)) { 'Z' } else { 'S' };
    let (ppid, pgid, threads) = (p.ppid, p.pgid, proc::threads_of(pid).count());
    let argv = space.map_or(&[][..], |s| &s.argv[..]);
    let text = match name {
        // Each argument ended by a NUL.
        b"cmdline" => argv.iter().flat_map(|a| a.iter().chain(&[0])).copied().collect(),
        // Linux's 52 fields, those it counts here 0.
        b"stat" => alloc::format!(
            "{pid} ({comm}) {state} {ppid} {pgid} {pgid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 {threads} {}\n",
            ["0"; 32].join(" ")
        )
        .into_bytes(),
        b"status" => alloc::format!(
            "Name:\t{comm}\nState:\t{state}\nTgid:\t{pid}\nPid:\t{pid}\nPPid:\t{ppid}\n\
             Uid:\t{0}\t{0}\t{0}\t{0}\nGid:\t{1}\t{1}\t{1}\t{1}\nThreads:\t{threads}\n",
            p.cred.euid, p.cred.egid
        )
        .into_bytes(),
        _ => return Err(ENOENT),
    };
    let inode = new_inode(S_IFREG | 0o444, Kind::File(Pages::Frames(alloc::vec::Vec::new())));
    fs::write(&inode, 0, &text)?;
    Ok(inode)
}

/// `name` in /proc/<pid>, /proc/self/fd, or /proc/self/task (`dir`); in
/// fd, a `link` unless the walk follows it on.
pub fn proc_child(dir: &InodeRef, name: &[u8], link: bool) -> Result<InodeRef> {
    let name = core::str::from_utf8(name).ok();
    let Kind::Proc(file) = dir.borrow().kind else { unreachable!() };
    match file {
        ProcFile::Pid(pid) => pid_file(pid, name.unwrap_or_default().as_bytes()),
        ProcFile::Fd => {
            let fd = name.and_then(|n| n.parse().ok());
            let file = fd.and_then(|fd| fd::get(fd).ok()).ok_or(ENOENT)?;
            Ok(if link { fd_link(&file) } else { as_inode(&file) })
        }
        _ => {
            let tid = name.and_then(|n| n.parse().ok());
            tid.filter(|&tid| proc::is_thread(tid)).ok_or(ENOENT)?;
            Ok(new_inode(S_IFDIR | 0o555, Kind::Dir(Dir::default())))
        }
    }
}

/// The inode a walk ends at for `file`: its file of the tree, or for an
/// object one made for the walk (`fs::object_inode`), whose stat is its
/// fstat.
pub fn as_inode(file: &FileRef) -> InodeRef {
    let f = file.borrow();
    if let Some(inode) = f.inode() {
        return inode.clone();
    }
    let (ino, record) = f.object_record();
    fs::object_inode(ino, record, file.clone())
}

/// /proc/self/fd's entries: each open fd, as it is read, a link to its
/// file (Chromium's crash reporter lists them).
pub fn fd_entries() -> Dir {
    let fds = fd::open_fds().map(|(n, f)| (alloc::format!("{n}").into_bytes().into(), fd_link(f)));
    Dir::of(fds)
}

/// /proc/self/fd/N where a walk ends without following it (lstat,
/// readlink, a listing), as Linux's: a link to its file's path, or to
/// "kind:[inode]" for a nameless file (an object's number its fstat's).
/// Followed, it is the file itself (a pipe's end the same end), not its
/// path walked.
fn fd_link(file: &FileRef) -> InodeRef {
    let f = file.borrow();
    if let Some(path) = f.path() {
        return new_inode(S_IFLNK | 0o777, Kind::Symlink(path.into()));
    }
    let kind = match &f.target {
        // A terminal's is its /dev/pts/N (ttyname reads it).
        Target::Pty(end) if let Some(path) = end.path() => {
            return new_inode(S_IFLNK | 0o777, Kind::Symlink(path.into()));
        }
        Target::Channel(_) | Target::Pipe(_) => "pipe",
        Target::Socket(_) => "socket",
        _ => "anon_inode",
    };
    let target = alloc::format!("{kind}:[{}]", f.stat().st_ino).into_bytes();
    new_inode(S_IFLNK | 0o777, Kind::Symlink(target.into()))
}

/// Where fd N's file was opened, for a walk that ends at /proc/self/fd/N
/// (`dir`, `name`): opened again through it, it keeps that path.
pub fn fd_at(dir: &Found, name: &[u8]) -> Option<At> {
    let Found::Inode(dir) = dir else { return None };
    let Kind::Proc(ProcFile::Fd) = dir.borrow().kind else { return None };
    let fd = core::str::from_utf8(name).ok()?.parse().ok()?;
    match &fd::get(fd).ok()?.borrow().target {
        Target::File { at, .. } => at.clone(),
        _ => None,
    }
}
