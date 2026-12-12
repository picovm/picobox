//! The kernel's own answers, with no storage behind them: /dev, /proc,
//! and the system as `uname` and `sysinfo` give it. /dev's urandom shares
//! the random generator with getrandom and a new program's random bytes,
//! and a write to it or to /dev/random mixes into that.
//! /dev and /proc are Linux's pseudo file systems.

use crate::file::{Backing, OpenFileRef, as_vnode, is_borrowable};
use crate::fs::{self, Body, Dir, Vnode, VnodeRef, new_vnode};
use crate::mm::{self, Map};
use crate::time::{GOLDEN, xorshift};
use crate::{OneCpu, Result, fd, frame, task, time, user};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::{cell::Cell, mem::offset_of};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::system::{new_utsname, sysinfo};
use picobox_image::meta::Meta;
use picobox_image::{DEV_NULL, DEV_RANDOM, DEV_URANDOM, DEV_ZERO};

// ## Devices

/// A read of device `number` (`Body::Dev`'s), one of /dev's devices,
/// which our layer over every image names (`import::ours`; an image's own
/// devices aren't imported). It gives zeros, random bytes, or the end.
pub fn dev_read(number: u32, out: &mut [u8]) -> usize {
    match number {
        DEV_NULL => return 0,
        DEV_ZERO => pages(out).for_each(|page| page.fill(0)),
        DEV_RANDOM | DEV_URANDOM => random(out),
        _ => unreachable!("device {number:#x}"),
    }
    out.len()
}

/// A write to device `number`; returns the bytes it takes (all of them; an
/// absorbed fault fails the write as it returns). Writes to /dev/random
/// and /dev/urandom are mixed into the generator, as on Linux (so a
/// harness can give a copy a stream of its own); the rest are dropped.
pub fn dev_write(number: u32, bytes: &[u8]) -> u64 {
    if !matches!(number, DEV_RANDOM | DEV_URANDOM) {
        return bytes.len() as u64;
    }
    // A page at a time, stopping at a fault absorbed, as `pages`.
    let chunks = bytes.chunks(frame::PAGE as usize);
    for &b in chunks.take_while(|_| !user::absorbed()).flatten() {
        RANDOM.update(|s| (s ^ b as u64).wrapping_mul(GOLDEN));
    }
    // Not xorshift's fixed point, 0, which a mix can land on.
    RANDOM.update(|s| s.max(1));
    bytes.len() as u64
}

// ## The random generator

/// The generator's state (rdtsc's noise has its own: `time::Clock`).
static RANDOM: OneCpu<Cell<u64>> = OneCpu(Cell::new(0x2545_f491_4f6c_dd1d));

/// getrandom: its flags change nothing here (the stream never blocks).
pub fn getrandom(buf: u64, len: u64) -> Result<u64> {
    random(user::bytes_mut(buf, len as usize)?);
    Ok(len)
}

/// The same bytes every run (except after writes: `dev_write`), for
/// getrandom, /dev/urandom, and AT_RANDOM, filled a page at a time
/// (`pages`). Each step gives eight bytes, and the leftover of a call's
/// last step is dropped.
pub fn random(out: &mut [u8]) {
    for page in pages(out) {
        for bytes in page.chunks_mut(8) {
            let step = xorshift(&RANDOM).to_le_bytes();
            bytes.copy_from_slice(&step[..bytes.len()]);
        }
    }
}

/// A program's buffer a page at a time, stopping at the first absorbed
/// fault, so a buffer running into a gap stops there rather than after a
/// length the program may make huge.
fn pages(out: &mut [u8]) -> impl Iterator<Item = &mut [u8]> {
    out.chunks_mut(frame::PAGE as usize).take_while(|_| !user::absorbed())
}

// ## /proc
//
// /proc's files, which the kernel makes rather than the image holding
// them. Our layer names /proc and /proc/self and the constant files in
// them (`import::ours`'s), and each other name in them is made as it is
// looked up, /proc/self's as the running process's /proc/<pid>. So a fork
// or exit pays nothing and nothing goes stale (procps's ps, pgrep, and
// pkill read /proc/<pid>: TUA-Bench's 034, 107, 109). Only what programs
// read is here.

/// A node of /proc (a file or a directory) the kernel answers when used.
#[derive(Clone, Copy)]
pub enum ProcNode {
    /// /proc/self/maps: looked up, a file of the address space as it is at
    /// an open's first read (`make_maps`).
    Maps,
    /// fd: each name N is fd N's file (bash's <(...) hands a pipe on as
    /// /dev/fd/N, a link here).
    Fd,
    /// task: its link count, 2 plus one per thread, which Chrome's sandbox
    /// reads to check that a process is single-threaded, and an empty
    /// directory for each live thread, which the sandbox waits on to go.
    Task,
    /// /proc/<pid>: its exe, cmdline, comm, stat, and status, and the
    /// running process's maps, fd, and task.
    Pid(u32),
}

/// The names /proc/self lists: those `pid_file` answers (`boot_files`
/// checks them).
const SELF_NAMES: [&[u8]; 8] =
    [b"cmdline", b"comm", b"exe", b"fd", b"maps", b"stat", b"status", b"task"];

/// The inode numbers of /proc and /proc/self, which are our layer's; a
/// getdents or a name not found compares against them.
static PROC_INOS: OneCpu<Cell<[u64; 2]>> = OneCpu(Cell::new([0, 0]));

/// Find /proc's and /proc/self's numbers in the image's `meta` (an inode's
/// number is its place there); boot makes nothing for /proc.
pub fn init_proc(meta: &Meta) {
    let child = |dir: u32, name: &[u8]| {
        let children = meta.children(&meta.inodes[dir as usize]);
        children[meta.search(children, name).unwrap()].ino()
    };
    let proc = child(picobox_image::meta::ROOT, b"proc");
    PROC_INOS.set([proc as u64, child(proc, b"self") as u64]);
}

/// Whether inode number `ino` is /proc (0) or /proc/self (1).
pub fn proc_which(ino: u64) -> Option<usize> {
    PROC_INOS.get().iter().position(|&proc| proc == ino)
}

/// What the listing of /proc (`which` 0) or /proc/self (1) adds to its
/// names in the metadata: in /proc, each process's directory; in
/// /proc/self, its files, each looked up to be listed (so its stat's text
/// is made too; with RAM full, a file whose text can't be made isn't
/// listed). It returns a `Dir`, not a `Result`, because getdents64's `?`
/// on it cost every directory's listing (rm conda +0.20%).
fn proc_entries(which: usize) -> Dir {
    if which == 0 {
        let pid_name = |pid| alloc::format!("{pid}").into_bytes().into();
        let pids = task::processes().map(|p| (pid_name(p.pid), pid_dir(p.pid)));
        // Their texts made only when looked up: ps lists /proc often.
        let unmade = |name: &[u8]| (name.into(), new_vnode(S_IFREG | 0o444, Body::EMPTY_FILE));
        return Dir::of(pids.chain([unmade(b"meminfo"), unmade(b"uptime")]));
    }
    let file = |&name: &&[u8]| Some((name.into(), lookup_proc(which, name).ok()?));
    Dir::of(SELF_NAMES.iter().filter_map(file))
}

/// A name not in the metadata: in /proc (`which` 0), meminfo, uptime, or
/// the directory of the process it numbers; in /proc/self (1), the running
/// process's file.
pub fn lookup_proc(which: usize, name: &[u8]) -> Result<VnodeRef> {
    match (which, name) {
        (1, _) => pid_file(task::process().pid, name),
        (_, b"meminfo") => meminfo(),
        (_, b"uptime") => uptime(),
        _ => {
            let pid = core::str::from_utf8(name).ok().and_then(|n| n.parse().ok());
            // A process's number as Linux writes it: "+1" and "01" aren't.
            let named = |&pid: &u32| name == alloc::format!("{pid}").as_bytes();
            let pid = pid.filter(named).filter(|&pid| task::find(pid).is_some());
            Ok(pid_dir(pid.ok_or(ENOENT)?))
        }
    }
}

/// `name` in /proc/<pid>, /proc/self/fd, or /proc/self/task (`dir`); in
/// fd, a `link` unless the walk follows it on.
pub fn proc_child(dir: &VnodeRef, name: &[u8], link: bool) -> Result<VnodeRef> {
    let text = core::str::from_utf8(name).ok();
    let Body::Proc(file) = dir.borrow().body else { unreachable!() };
    match file {
        ProcNode::Pid(pid) => pid_file(pid, name),
        ProcNode::Fd => {
            let fd = text.and_then(|n| n.parse().ok());
            let file = fd.and_then(|fd| fd::hold(fd).ok()).ok_or(ENOENT)?;
            // Held by the call that walked here: a loop (a known difference from Linux).
            if !is_borrowable(&file) {
                return Err(ELOOP);
            }
            Ok(if link { fd_link(&file) } else { as_vnode(&file) })
        }
        _ => {
            let tid = text.and_then(|n| n.parse().ok());
            if !task::threads_of(task::process().pid).any(|t| Some(t.tid) == tid) {
                return Err(ENOENT);
            }
            Ok(new_vnode(S_IFDIR | 0o555, Body::Dir(Dir::default())))
        }
    }
}

/// What /proc's directory `n` lists as it is read, beside its names
/// (getdents64): /proc/self/fd's fds, /proc's and /proc/self's added
/// names; None for any other vnode.
pub fn listing(n: &Vnode) -> Option<Dir> {
    match n.body {
        Body::Proc(ProcNode::Fd) => Some(fd_entries()),
        Body::Dir(_) => Some(proc_entries(proc_which(n.ino)?)),
        _ => None,
    }
}

/// A /proc file's stat, where `st` is its vnode's: no size, and
/// /proc/self/task's link count is its threads plus two.
pub fn proc_stat(file: ProcNode, st: &mut stat) {
    (st.st_size, st.st_blocks) = (0, 0);
    if let ProcNode::Task = file {
        st.st_nlink = 2 + task::threads_of(task::process().pid).count() as u64;
    }
}

/// /proc/self/fd's entries: each open fd, as it is read, a link to its
/// file (Chromium's crash reporter lists them).
fn fd_entries() -> Dir {
    let fds = fd::open_fds().map(|(n, f)| (alloc::format!("{n}").into_bytes().into(), fd_link(f)));
    Dir::of(fds)
}

/// Make /proc/self/maps' text at the first read of its open, turning the
/// vnode into a file of it. Made lazily as Linux makes it as it is read, so
/// an open that is never read costs nothing (chromedriver's thread that
/// forks Chrome opens it and closes it unread).
pub fn make_maps(file: &VnodeRef) -> Result<()> {
    let Body::Proc(ProcNode::Maps) = file.borrow().body else { return Ok(()) };
    file.borrow_mut().body = Body::EMPTY_FILE;
    // RAM full (no frame allocated): the next read tries again, not an EOF.
    let undo = |_: &_| file.borrow_mut().body = Body::Proc(ProcNode::Maps);
    fs::write(file, 0, &maps()).map(drop).inspect_err(undo)
}

/// /proc/self/maps's lines: each mapping, its permissions, and its file.
fn maps() -> Vec<u8> {
    let mut out = Vec::new();
    // The last file's path: a library's segments are mappings of one file
    // in a row, so its path is found once.
    let mut last: Option<(&VnodeRef, Vec<u8>)> = None;
    for v in &mm::mm().vmas {
        let bit = |b: u32, c: char| if v.prot & b != 0 { c } else { '-' };
        let (r, w, x) = (bit(PROT_READ, 'r'), bit(PROT_WRITE, 'w'), bit(PROT_EXEC, 'x'));
        let (off, ino, path): (u64, u64, &[u8]) = match &v.map {
            Map::Anon if v.end == mm::STACK_TOP => (0, 0, b"[stack]"),
            Map::Anon => (0, 0, b""),
            Map::Private { vnode, offset, .. } | Map::Shared { vnode, offset, .. } => {
                let path = match last.take() {
                    Some((file, path)) if Rc::ptr_eq(file, vnode) => path,
                    _ if fs::has_name(vnode) => fs::path_of(vnode),
                    // A file with no name in the tree is shared anonymous
                    // memory's (never named), and Linux names it so.
                    _ => b"/dev/zero (deleted)".to_vec(),
                };
                (*offset, vnode.borrow().ino, &last.insert((vnode, path)).1)
            }
        };
        let s = if v.map.is_shared() { 's' } else { 'p' };
        let (start, end) = (v.start, v.end);
        let line = alloc::format!("{start:x}-{end:x} {r}{w}{x}{s} {off:08x} 00:00 {ino} ");
        out.extend(line.bytes().chain(path.iter().copied()).chain(*b"\n"));
    }
    out
}

/// A process's directory, as it is listed or looked up.
fn pid_dir(pid: u32) -> VnodeRef {
    new_vnode(S_IFDIR | 0o555, Body::Proc(ProcNode::Pid(pid)))
}

/// /proc/<pid>'s `name`, made from the process as it is now: maps, fd,
/// and task only the running process's.
fn pid_file(pid: u32, name: &[u8]) -> Result<VnodeRef> {
    let p = task::find(pid).ok_or(ENOENT)?;
    let space = match &p.state {
        task::State::Live { mm: Some(mm), .. } => Some(&*mm.get()),
        _ => None, // a zombie's
    };
    let mine = pid == task::process().pid;
    let (mode, body) = match name {
        b"exe" => {
            let exe = space.map(|s| fs::program_path(&s.exe)).unwrap_or_default();
            (S_IFLNK | 0o777, Body::Symlink(exe.into()))
        }
        b"maps" if mine => (S_IFREG | 0o444, Body::Proc(ProcNode::Maps)),
        b"fd" if mine => (S_IFDIR | 0o500, Body::Proc(ProcNode::Fd)),
        b"task" if mine => (S_IFDIR | 0o555, Body::Proc(ProcNode::Task)),
        _ => return pid_text(p, space, name),
    };
    Ok(new_vnode(mode, body))
}

/// /proc/<pid>'s cmdline, comm, stat, or status (`name`), of process `p`,
/// whose space is `space` (none for a zombie), as a file of its text.
fn pid_text(p: &task::Process, space: Option<&mm::Mm>, name: &[u8]) -> Result<VnodeRef> {
    let pid = p.pid;
    // Its first thread's name (once that has exited, another's, where
    // Linux keeps the first's; none once all have).
    let first = task::threads_of(pid).find(|t| t.tid == pid);
    let thread = first.or_else(|| task::threads_of(pid).next());
    let comm = thread.map(|t| t.comm).unwrap_or_default();
    let comm = comm.split(|&b| b == 0).next().unwrap();
    let comm = core::str::from_utf8(comm).unwrap_or("?");
    // A zombie, or else sleeping (ps's own too: no task asks).
    let state = if matches!(p.state, task::State::Zombie(_)) { 'Z' } else { 'S' };
    let (ppid, pgid, threads) = (p.ppid, p.pgid, task::threads_of(pid).count());
    let argv = space.map_or(&[][..], |s| &s.argv[..]);
    let text = match name {
        // Each argument ended by a NUL.
        b"cmdline" => argv.iter().flat_map(|a| a.iter().chain(&[0])).copied().collect(),
        b"comm" => alloc::format!("{comm}\n").into_bytes(),
        // Linux's 52 fields, with those it counts given as 0 here.
        b"stat" => alloc::format!(
            "{pid} ({comm}) {state} {ppid} {pgid} {pgid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 {threads} {}\n",
            ["0"; 32].join(" ")
        )
        .into_bytes(),
        b"status" => alloc::format!(
            "Name:\t{comm}\nState:\t{state}\nTgid:\t{pid}\nPid:\t{pid}\nPPid:\t{ppid}\n\
             Uid:\t{0}\t{0}\t{0}\t{0}\nGid:\t{1}\t{1}\t{1}\t{1}\nThreads:\t{threads}\n\
             CapBnd:\t{2:016x}\n",
            p.cred.euid, p.cred.egid, task::CAPABILITIES
        )
        .into_bytes(),
        _ => return Err(ENOENT),
    };
    text_file(&text)
}

/// /proc/meminfo, as Linux writes it (fs/proc/meminfo.c: each name and
/// its colon padded to 16 columns, kB to 8): RAM as sysinfo gives it, all
/// of the free RAM as available, the kernel heap as Slab, and 0 for what
/// programs only show (libgtop warns without Shmem).
fn meminfo() -> Result<VnodeRef> {
    let total = frame::ram() / 1024;
    let free = frame::free_bytes() / 1024;
    let slab = crate::heap::used() / 1024;
    let shown =
        [("MemTotal:", total), ("MemFree:", free), ("MemAvailable:", free), ("Slab:", slab)];
    let zeros = ["Buffers:", "Cached:", "SwapCached:", "SwapTotal:", "SwapFree:", "Shmem:"];
    let lines = shown.into_iter().chain(zeros.map(|name| (name, 0)));
    let line = |(name, kb)| alloc::format!("{name:<16}{kb:>8} kB\n");
    text_file(lines.map(line).collect::<alloc::string::String>().as_bytes())
}

/// /proc/uptime, as Linux writes it (seconds to the hundredth): the time
/// since boot, the clock sysinfo's uptime reads; its idle time 0, as
/// /proc/stat's (a known difference from Linux). procps' ps exits without it ("/proc must be
/// mounted"), and takes processes' ages from it.
fn uptime() -> Result<VnodeRef> {
    let hundredths = time::monotonic() / (time::SEC / 100);
    text_file(alloc::format!("{}.{:02} 0.00\n", hundredths / 100, hundredths % 100).as_bytes())
}

/// A /proc file of `text`, made now.
fn text_file(text: &[u8]) -> Result<VnodeRef> {
    let vnode = new_vnode(S_IFREG | 0o444, Body::EMPTY_FILE);
    fs::write(&vnode, 0, text)?;
    Ok(vnode)
}

/// /proc/self/fd/N where a walk ends without following it (lstat,
/// readlink, a listing), as on Linux: a link to its file's path, or to
/// "kind:[ino]" for a nameless file (an anon file's number is its fstat's).
/// Followed, it is the file itself (a pipe's end is the same end), not its
/// path walked.
fn fd_link(file: &OpenFileRef) -> VnodeRef {
    let f = file.borrow();
    let nameless = |kind| alloc::format!("{kind}:[{}]", f.stat().st_ino).into_bytes();
    let target = match &f.backing {
        Backing::File { vnode, .. } | Backing::Dir { vnode, .. } if fs::has_name(vnode) => {
            fs::path_of(vnode)
        }
        // A terminal's is its /dev/pts/N (ttyname reads it).
        Backing::Pty(end) if let Some(path) = end.path() => path,
        Backing::Pipe(_) => nameless("pipe"),
        Backing::Socket(_) => nameless("socket"),
        _ => nameless("anon_inode"),
    };
    new_vnode(S_IFLNK | 0o777, Body::Symlink(target.into()))
}

// ## The system

/// The system, as uname gives it (x86-64's struct new_utsname): Linux,
/// host name picobox, a release and version (which /proc/version repeats,
/// as import.rs's test checks), x86_64. Made by data/make.sh.
const UNAME: &[u8; size_of::<new_utsname>()] = include_bytes!("../data/uname.bin");

pub fn uname(buf: u64) -> Result<u64> {
    user::write_struct(buf, UNAME)?;
    Ok(0)
}

/// Uptime, total and free RAM (bytes), and one process: what programs size
/// caches and worker pools by.
pub fn sysinfo(info: u64) -> Result<u64> {
    // Zeros, then the fields, as Linux's memset: a struct's own padding is
    // unspecified, so none is copied out.
    user::bytes_mut(info, size_of::<sysinfo>())?.fill(0);
    let at = |offset: usize| info + offset as u64;
    user::write_struct(at(offset_of!(sysinfo, uptime)), &(time::monotonic() / time::SEC))?;
    user::write_struct(at(offset_of!(sysinfo, totalram)), &frame::ram())?;
    user::write_struct(at(offset_of!(sysinfo, freeram)), &frame::free_bytes())?;
    user::write_struct(at(offset_of!(sysinfo, procs)), &1u16)?;
    user::write_struct(at(offset_of!(sysinfo, mem_unit)), &1u32)?;
    Ok(0)
}
