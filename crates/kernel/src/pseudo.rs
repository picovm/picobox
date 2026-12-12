//! The kernel's files with no storage behind them, Linux's pseudo file
//! systems: the devices, then /proc.

use crate::file::FileRef;
use crate::fs::{self, Dir, InodeRef, Kind, Pages, mkdir_p, new_inode};
use crate::{Global, RELEASE, Result, VERSION, fd, mm, proc};
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// The devices: /dev's files, which the kernel makes at boot, and the
// program's stdin, stdout, and stderr, the VMM's channels.

#[derive(Clone, Copy)]
pub enum Dev {
    Null,
    /// Reads zeros; writes go nowhere, as /dev/null's.
    Zero,
    /// /dev/random and /dev/urandom: getrandom's bytes.
    Random,
    /// fd 0 with `nook run -i`: the VMM's stdin.
    Stdin,
    /// fd 1 and 2: the VMM's channel, STDOUT or STDERR; pipes, as under
    /// `docker run` without `-t`.
    Out(u32),
}

impl Dev {
    /// A read: zeros, random bytes, stdin's next bytes, or the end.
    pub fn read(self, out: &mut [u8]) -> usize {
        match self {
            Dev::Zero => out.fill(0),
            Dev::Random => crate::time::random(out),
            Dev::Stdin => return crate::vmm::stdin_read(out),
            Dev::Null | Dev::Out(_) => return 0,
        }
        out.len()
    }

    /// A write: stdout's and stderr's to the VMM's output, the rest
    /// dropped; all of it is taken.
    pub fn write(self, bytes: &[u8]) -> usize {
        match self {
            Dev::Out(channel) => crate::vmm::out(channel, bytes),
            Dev::Null | Dev::Zero | Dev::Random | Dev::Stdin => {}
        }
        bytes.len()
    }
}

/// /dev's files, in the tree.
pub fn init_dev() {
    let chr = |dev| new_inode(S_IFCHR | 0o666, Kind::Dev(dev));
    let symlink = |to: &'static [u8]| new_inode(S_IFLNK | 0o777, Kind::Symlink(to.into()));
    let files = [
        // POSIX shared memory and semaphores (multiprocessing)
        (&b"shm"[..], new_inode(S_IFDIR | 0o1777, Kind::Dir(Dir::default()))),
        (b"null", chr(Dev::Null)),
        (b"zero", chr(Dev::Zero)),
        (b"random", chr(Dev::Random)),
        (b"urandom", chr(Dev::Random)),
        (b"fd", symlink(b"/proc/self/fd")),
        (b"stdin", symlink(b"/proc/self/fd/0")),
        (b"stdout", symlink(b"/proc/self/fd/1")),
        (b"stderr", symlink(b"/proc/self/fd/2")),
    ];
    // An image may ship /dev links or files of its own: they stay.
    fs::name_all(&fs::mkdir_p(b"/dev", 0o755), files);
}

// /proc's files, which the kernel makes rather than the image holds,
// named at boot, each answering when it is used: those of /proc/self for
// the running process, and /proc's fixed ones; and each process's
// directory, /proc/<pid>, made as it is looked up or listed, its files as
// they are looked up, so a fork or exit pays nothing and none goes stale
// (procps's ps, pgrep, and pkill read them: TUA-Bench's 034, 107, 109).
// Only what programs read is here.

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
    /// /proc/<pid>: its exe, cmdline, stat, and status.
    Pid(u32),
}

/// The inode numbers of /proc and /proc/self (compared, as a getdents or a
/// missed name asks), and /proc's own names (`init`'s): its listing adds
/// each process's.
static PROC: Global<[u64; 2]> = Global::new([0; 2]);
static OWN: Global<Vec<(&'static [u8], InodeRef)>> = Global::new(Vec::new());

/// /proc's files, in the tree.
pub fn init_proc() {
    let me = new_inode(S_IFDIR | 0o555, Kind::Dir(Dir::default()));
    let file = |mode, file| new_inode(mode, Kind::Proc(file));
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
    let proc = mkdir_p(b"/proc", 0o555);
    *PROC.get() = [proc.borrow().ino, me.borrow().ino];
    let in_proc = [(&b"cpuinfo"[..], text(cpuinfo)), (b"self", me), (b"version", text(version))];
    *OWN.get() = in_proc.to_vec();
    fs::name_all(&proc, in_proc);
}

/// Whether inode `ino` is /proc (0) or /proc/self (1), which also has the
/// running process's files of /proc/<pid> (ps checks /proc/self/stat).
pub fn proc_which(ino: u64) -> Option<usize> {
    PROC.get().iter().position(|&proc| proc == ino)
}

/// /proc's names as it is listed: its own, and each process's directory.
pub fn proc_entries() -> Dir {
    let own = OWN.get().iter().map(|(name, inode)| (name.to_vec(), inode.clone()));
    let pids =
        proc::processes().map(|p| (alloc::format!("{}", p.pid).into_bytes(), pid_dir(p.pid)));
    Dir::of(own.chain(pids).map(|(name, inode)| (name.into(), inode)))
}

/// A name not their own in /proc (`proc_which` 0), the directory of the
/// process it numbers, or in /proc/self, the running one's file.
pub fn pid(which: usize, name: &[u8]) -> Result<InodeRef> {
    if which == 1 {
        return pid_file(proc::getpid()? as u32, name);
    }
    let pid = core::str::from_utf8(name).ok().and_then(|n| n.parse().ok());
    // A process's number as Linux writes it: "+1" and "01" aren't.
    let named = |&pid: &u32| name == alloc::format!("{pid}").as_bytes();
    Ok(pid_dir(pid.filter(named).filter(|&pid| proc::find(pid).is_some()).ok_or(ENOENT)?))
}

/// A process's directory, as it is listed or looked up.
fn pid_dir(pid: u32) -> InodeRef {
    new_inode(S_IFDIR | 0o555, Kind::Proc(ProcFile::Pid(pid)))
}

/// /proc/<pid>'s `name`, made from the process as it is now.
fn pid_file(pid: u32, name: &[u8]) -> Result<InodeRef> {
    let p = proc::find(pid).ok_or(ENOENT)?;
    let mm = match &p.state {
        proc::State::Live { mm: Some(mm), .. } => Some(mm.get()),
        _ => None, // a zombie's
    };
    let (exe, argv) = mm.map_or_else(Default::default, |s| (s.exe.clone(), s.argv.clone()));
    // Its program's file's name, at most 15 bytes (none once it exits).
    let comm = exe.rsplit(|&b| b == b'/').next().unwrap();
    let comm = core::str::from_utf8(&comm[..comm.len().min(15)]).unwrap_or("?");
    // A zombie, or else sleeping (ps's own too: no task asks).
    let state = if matches!(p.state, proc::State::Zombie(_)) { 'Z' } else { 'S' };
    let (ppid, pgid, threads) = (p.ppid, p.pgid, proc::threads_of(pid).count());
    let text = match name {
        b"exe" => return Ok(new_inode(S_IFLNK | 0o777, Kind::Symlink(exe.into()))),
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
    let inode = new_inode(S_IFREG | 0o444, Kind::File(Pages::default()));
    fs::write(&inode, 0, &text)?;
    Ok(inode)
}

/// `name` in /proc/self/fd or /proc/self/task (`dir`).
pub fn proc_child(dir: &InodeRef, name: &[u8]) -> Result<InodeRef> {
    let name = core::str::from_utf8(name).ok();
    let Kind::Proc(file) = dir.borrow().kind else { unreachable!() };
    match file {
        ProcFile::Pid(pid) => pid_file(pid, name.unwrap_or_default().as_bytes()),
        ProcFile::Fd => {
            let fd = name.and_then(|n| n.parse().ok());
            let file = fd.and_then(|fd| fd::get(fd).ok()).ok_or(ENOENT)?;
            Ok(file.borrow().inode.clone())
        }
        _ => {
            let tid = name.and_then(|n| n.parse().ok());
            tid.filter(|&tid| proc::is_thread(tid)).ok_or(ENOENT)?;
            Ok(new_inode(S_IFDIR | 0o555, Kind::Dir(Dir::default())))
        }
    }
}

/// /proc/self/fd's entries: each open fd, as it is read, a link to its
/// file (Chromium's crash reporter lists them).
pub fn fd_entries() -> Dir {
    let link =
        |f: &FileRef| new_inode(S_IFLNK | 0o777, Kind::Symlink(fd_link(&f.borrow().inode).into()));
    let fds = fd::open_fds().map(|(n, f)| (alloc::format!("{n}").into_bytes().into(), link(f)));
    Dir::of(fds)
}

/// What /proc/self/fd/N links to: its file's path, or Linux's
/// "kind:[inode]" for a nameless file.
pub fn fd_link(inode: &InodeRef) -> Vec<u8> {
    let named = fs::has_name(inode);
    let n = inode.borrow();
    match n.kind {
        _ if named => fs::path_of(inode),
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
