//! The kernel's own answers, with no storage behind them: the devices;
//! the random generator, which /dev/urandom, getrandom and a new program's
//! random bytes share; /proc; the system, as `uname` and `sysinfo` give
//! it; and route netlink's answers (a container's, canned). The devices
//! and /proc are Linux's pseudo file systems.

use crate::file::{OpenFileRef, Target, as_inode};
use crate::fs::{self, Body, Dir, Inode, InodeRef, new_inode};
use crate::{GOLDEN, Global, Late, Result, fd, frame, mm, process, time, user, xorshift};
use alloc::vec::Vec;
use core::mem::offset_of;
use core::ops::Range;
use kernook_image::tree::Tree;
use kernook_image::{DEV_NULL, DEV_RANDOM, DEV_URANDOM, DEV_ZERO};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::AF_INET6;
use linux_raw_sys::netlink::*;
use linux_raw_sys::system::{new_utsname, sysinfo};

// ## Devices

/// A read of device `number` (`Body::Dev`'s), one of /dev's, which our
/// layer over every image names (`import::ours`; an image's own devices
/// aren't imported): zeros, random bytes, or the end.
pub fn dev_read(number: u32, out: &mut [u8]) -> usize {
    match number {
        DEV_NULL => return 0,
        DEV_ZERO => pages(out).for_each(|page| page.fill(0)),
        DEV_RANDOM | DEV_URANDOM => random(out),
        _ => unreachable!("device {number:#x}"),
    }
    out.len()
}

// ## The random generator

/// The generator's state (rdtsc's noise has its own: `time::Clock`).
static RANDOM: Global<u64> = Global::new(0x2545_f491_4f6c_dd1d);

/// The boot block's seed, `random`'s start.
pub fn seed(seed: u32) {
    // Nearby seeds spread over every bit; no u32 makes the state 0, where
    // xorshift would stay.
    *RANDOM.get() ^= (seed as u64).wrapping_mul(GOLDEN);
}

pub fn getrandom(buf: u64, len: u64, flags: u64) -> Result<u64> {
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) as u64 != 0 {
        return Err(EINVAL);
    }
    random(user::bytes_mut(buf, len as usize)?);
    Ok(len)
}

/// The same bytes every run of one seed (`seed`), for getrandom,
/// /dev/urandom, and AT_RANDOM, a page at a time (`pages`).
pub fn random(out: &mut [u8]) {
    for page in pages(out) {
        for b in page {
            *b = xorshift(RANDOM.get()) as u8;
        }
    }
}

/// A program's buffer a page at a time, stopping at the first fault
/// absorbed: one running into a gap stops there, not after a length the
/// program may make huge.
fn pages(out: &mut [u8]) -> impl Iterator<Item = &mut [u8]> {
    out.chunks_mut(frame::PAGE as usize).take_while(|_| !user::absorbed())
}

// ## /proc
//
// /proc's files, which the kernel makes rather than the image holds: our
// layer names /proc and /proc/self, and the constant files in them
// (`import::ours`'s), and each other name in them is made as it is looked
// up, /proc/self's as /proc/<pid>'s of the running process.
// So a fork or exit pays nothing and none goes stale (procps's ps, pgrep,
// and pkill read /proc/<pid>: TUA-Bench's 034, 107, 109). Only what
// programs read is here.

/// A node of /proc (a file or a directory) the kernel answers when used.
#[derive(Clone, Copy)]
pub enum ProcNode {
    /// /proc/self/maps: looked up, a file of the address space as it is at
    /// an open's first read (`make_maps`).
    Maps,
    /// fd: each name N is fd N's file (bash's <(...) hands a pipe on as
    /// /dev/fd/N, a link here).
    Fd,
    /// task: its link count, 2 and one per thread, which Chrome's sandbox
    /// reads to check a process is single-threaded, and each live thread's
    /// directory, empty, which it waits on to go.
    Task,
    /// /proc/<pid>: its exe, cmdline, comm, stat, and status, and the
    /// running process's maps, fd, and task.
    Pid(u32),
}

/// The names /proc/self lists: those `pid_file` answers (`boot_files`
/// checks them).
const SELF_NAMES: [&[u8]; 8] =
    [b"cmdline", b"comm", b"exe", b"fd", b"maps", b"stat", b"status", b"task"];

/// The inode numbers of /proc and /proc/self, our layer's
/// (compared, as a getdents or a missed name asks).
static PROC: Late<[u64; 2]> = Late::new();

/// /proc's and /proc/self's numbers, found in the image's `meta` (an
/// inode's is its place there): boot makes nothing for /proc.
pub fn init_proc(meta: &Tree) {
    let child = |dir: u32, name: &[u8]| {
        let children = meta.children(&meta.dinodes[dir as usize]);
        children[meta.search(children, name).unwrap()].ino()
    };
    let proc = child(kernook_image::tree::ROOT, b"proc");
    PROC.set([proc as u64, child(proc, b"self") as u64]);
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
fn proc_entries(which: usize) -> Dir {
    if which == 0 {
        let pid_name = |pid| alloc::format!("{pid}").into_bytes().into();
        let pids = process::processes().map(|p| (pid_name(p.pid), pid_dir(p.pid)));
        // Its text made only when looked up: ps lists /proc often.
        let meminfo = (b"meminfo"[..].into(), new_inode(S_IFREG | 0o444, Body::EMPTY_FILE));
        return Dir::of(pids.chain([meminfo]));
    }
    let file = |&name: &&[u8]| Some((name.into(), lookup_proc(which, name).ok()?));
    Dir::of(SELF_NAMES.iter().filter_map(file))
}

/// A name not in the metadata: in /proc (`which` 0), meminfo or the
/// directory of the process it numbers; in /proc/self (1), the running
/// process's file.
pub fn lookup_proc(which: usize, name: &[u8]) -> Result<InodeRef> {
    if which == 1 {
        return pid_file(process::process().pid, name);
    }
    if name == b"meminfo" {
        return meminfo();
    }
    let pid = core::str::from_utf8(name).ok().and_then(|n| n.parse().ok());
    // A process's number as Linux writes it: "+1" and "01" aren't.
    let named = |&pid: &u32| name == alloc::format!("{pid}").as_bytes();
    let pid = pid.filter(named).filter(|&pid| process::find(pid).is_some());
    Ok(pid_dir(pid.ok_or(ENOENT)?))
}

/// `name` in /proc/<pid>, /proc/self/fd, or /proc/self/task (`dir`); in
/// fd, a `link` unless the walk follows it on.
pub fn proc_child(dir: &InodeRef, name: &[u8], link: bool) -> Result<InodeRef> {
    let text = core::str::from_utf8(name).ok();
    let Body::Proc(file) = dir.borrow().body else { unreachable!() };
    match file {
        ProcNode::Pid(pid) => pid_file(pid, name),
        ProcNode::Fd => {
            let fd = text.and_then(|n| n.parse().ok());
            let file = fd.and_then(|fd| fd::get(fd).ok()).ok_or(ENOENT)?;
            Ok(if link { fd_link(&file) } else { as_inode(&file) })
        }
        _ => {
            let tid = text.and_then(|n| n.parse().ok());
            if !process::threads_of(process::process().pid).any(|t| Some(t.tid) == tid) {
                return Err(ENOENT);
            }
            Ok(new_inode(S_IFDIR | 0o555, Body::Dir(Dir::default())))
        }
    }
}

/// What /proc's directory `n` lists as it is read, beside its names
/// (getdents64): /proc/self/fd's fds, /proc's and /proc/self's added
/// names; None for any other inode.
pub fn listing(n: &Inode) -> Option<Dir> {
    match n.body {
        Body::Proc(ProcNode::Fd) => Some(fd_entries()),
        Body::Dir(_) => Some(proc_entries(proc_which(n.ino)?)),
        _ => None,
    }
}

/// A /proc file's stat, `st` its inode's: no size, and /proc/self/task's
/// links its threads' and two.
pub fn proc_stat(file: ProcNode, st: &mut stat) {
    (st.st_size, st.st_blocks) = (0, 0);
    if let ProcNode::Task = file {
        st.st_nlink = 2 + process::threads_of(process::process().pid).count() as u64;
    }
}

/// /proc/self/fd's entries: each open fd, as it is read, a link to its
/// file (Chromium's crash reporter lists them).
fn fd_entries() -> Dir {
    let fds = fd::open_fds().map(|(n, f)| (alloc::format!("{n}").into_bytes().into(), fd_link(f)));
    Dir::of(fds)
}

/// /proc/self/maps' text, made at the first read of its open, the inode
/// then a file of it: as Linux makes it as it is read, so an open never
/// read costs nothing (chromedriver's thread that forks Chrome opens it and
/// closes it unread).
pub fn make_maps(file: &InodeRef) -> Result<()> {
    let Body::Proc(ProcNode::Maps) = file.borrow().body else { return Ok(()) };
    file.borrow_mut().body = Body::EMPTY_FILE;
    // RAM full (no frame taken): the next read tries again, not an EOF.
    let undo = |_: &_| file.borrow_mut().body = Body::Proc(ProcNode::Maps);
    fs::write(file, 0, &mm::maps()).map(drop).inspect_err(undo)
}

/// A process's directory, as it is listed or looked up.
fn pid_dir(pid: u32) -> InodeRef {
    new_inode(S_IFDIR | 0o555, Body::Proc(ProcNode::Pid(pid)))
}

/// /proc/<pid>'s `name`, made from the process as it is now: maps, fd,
/// and task only the running process's.
fn pid_file(pid: u32, name: &[u8]) -> Result<InodeRef> {
    let p = process::find(pid).ok_or(ENOENT)?;
    let space = match &p.state {
        process::State::Live { mm: Some(mm), .. } => Some(&*mm.get()),
        _ => None, // a zombie's
    };
    let mine = pid == process::process().pid;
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
    Ok(new_inode(mode, body))
}

/// /proc/<pid>'s cmdline, comm, stat, or status (`name`), of process `p`,
/// whose space is `space` (none for a zombie), as a file of its text.
fn pid_text(p: &process::Process, space: Option<&mm::Mm>, name: &[u8]) -> Result<InodeRef> {
    let pid = p.pid;
    // Its first thread's name (once that has exited, another's, where
    // Linux keeps the first's; none once all have).
    let first = process::threads_of(pid).find(|t| t.tid == pid);
    let thread = first.or_else(|| process::threads_of(pid).next());
    let comm = thread.map(|t| t.comm).unwrap_or_default();
    let comm = comm.split(|&b| b == 0).next().unwrap();
    let comm = core::str::from_utf8(comm).unwrap_or("?");
    // A zombie, or else sleeping (ps's own too: no task asks).
    let state = if matches!(p.state, process::State::Zombie(_)) { 'Z' } else { 'S' };
    let (ppid, pgid, threads) = (p.ppid, p.pgid, process::threads_of(pid).count());
    let argv = space.map_or(&[][..], |s| &s.argv[..]);
    let text = match name {
        // Each argument ended by a NUL.
        b"cmdline" => argv.iter().flat_map(|a| a.iter().chain(&[0])).copied().collect(),
        b"comm" => alloc::format!("{comm}\n").into_bytes(),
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
    text_file(&text)
}

/// /proc/meminfo, as Linux writes it (fs/proc/meminfo.c: each name and
/// its colon padded to 16 columns, kB to 8): RAM as sysinfo gives it, all
/// of the free available, and 0 for what programs only show (libgtop
/// warns without Shmem and Slab).
fn meminfo() -> Result<InodeRef> {
    let [total, free] = ram().map(|bytes| bytes / 1024);
    let shown = [("MemTotal:", total), ("MemFree:", free), ("MemAvailable:", free)];
    let zeros =
        ["Buffers:", "Cached:", "SwapCached:", "SwapTotal:", "SwapFree:", "Shmem:", "Slab:"];
    let lines = shown.into_iter().chain(zeros.map(|name| (name, 0)));
    let line = |(name, kb)| alloc::format!("{name:<16}{kb:>8} kB\n");
    text_file(lines.map(line).collect::<alloc::string::String>().as_bytes())
}

/// A /proc file of `text`, made now.
fn text_file(text: &[u8]) -> Result<InodeRef> {
    let inode = new_inode(S_IFREG | 0o444, Body::EMPTY_FILE);
    fs::write(&inode, 0, text)?;
    Ok(inode)
}

/// /proc/self/fd/N where a walk ends without following it (lstat,
/// readlink, a listing), as Linux's: a link to its file's path, or to
/// "kind:[inode]" for a nameless file (an object's number its fstat's).
/// Followed, it is the file itself (a pipe's end the same end), not its
/// path walked.
fn fd_link(file: &OpenFileRef) -> InodeRef {
    let f = file.borrow();
    let nameless = |kind| alloc::format!("{kind}:[{}]", f.stat().st_ino).into_bytes();
    let target = match &f.target {
        Target::File { inode, .. } | Target::Dir { inode, .. } if fs::has_name(inode) => {
            fs::path_of(inode)
        }
        // A terminal's is its /dev/pts/N (ttyname reads it).
        Target::Pty(end) if let Some(path) = end.path() => path,
        Target::Pipe(_) => nameless("pipe"),
        Target::Socket(_) => nameless("socket"),
        _ => nameless("anon_inode"),
    };
    new_inode(S_IFLNK | 0o777, Body::Symlink(target.into()))
}

// ## The system

/// The system, as uname gives it (x86-64's struct new_utsname): Linux,
/// host name kernook, a release and version (which /proc/version repeats,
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
    user::write_struct(at(offset_of!(sysinfo, uptime)), &(time::read_clock() / time::SEC))?;
    let [total, free] = ram();
    user::write_struct(at(offset_of!(sysinfo, totalram)), &total)?;
    user::write_struct(at(offset_of!(sysinfo, freeram)), &free)?;
    user::write_struct(at(offset_of!(sysinfo, procs)), &1u16)?;
    user::write_struct(at(offset_of!(sysinfo, mem_unit)), &1u32)?;
    Ok(0)
}

/// Total and free RAM, in bytes: sysinfo's and /proc/meminfo's.
fn ram() -> [u64; 2] {
    [frame::ram(), frame::free_bytes()]
}

// ## Route netlink

/// A route netlink socket's dumps, as a container on Docker's network has
/// them (Docker 29, Linux 7.0, on 2026-11-12): lo (127.0.0.1/8, index 1) and
/// eth0 (172.17.0.2/16, index 2), each dump's messages then NLMSG_DONE:
/// RTM_GETLINK's, and RTM_GETADDR's and RTM_GETROUTE's of IPv4 alone (the
/// guest has no IPv6). Made by data/make.sh.
const LINKS: &[u8] = include_bytes!("../data/rtm_getlink.bin");
/// The dump's two links, lo's and eth0's, each alone: NLM_F_MULTI cleared,
/// as `link` answers. Made by data/make.sh, from the dump.
const LINK_1: &[u8] = include_bytes!("../data/rtm_getlink_1.bin");
const LINK_2: &[u8] = include_bytes!("../data/rtm_getlink_2.bin");
const ADDRS: &[u8] = include_bytes!("../data/rtm_getaddr.bin");
const ROUTES: &[u8] = include_bytes!("../data/rtm_getroute.bin");

/// struct nlmsghdr's size.
const NLMSG_HDRLEN: usize = 16;
/// struct nlmsghdr's length, type, flags, sequence number, and port id.
const NLMSG_LEN: Range<usize> = 0..4;
const NLMSG_TYPE: Range<usize> = 4..6;
const NLMSG_FLAGS: Range<usize> = 6..8;
const NLMSG_SEQ: Range<usize> = 8..12;
const NLMSG_PORT: Range<usize> = 12..16;
/// NLMSG_DONE's message: a header and an error code, 0.
const DONE_LEN: usize = NLMSG_HDRLEN + 4;

/// A route netlink socket's answer to the request sent (a struct
/// nlmsghdr, then its body): a dump of the interfaces (RTM_GETLINK), or of
/// their IPv4 addresses (RTM_GETADDR) or routes (RTM_GETROUTE; none for
/// IPv6), or one interface by its index (`link`); any other an error,
/// EOPNOTSUPP, logged as missing. As Linux's,
/// nothing for a message whose length is wrong or without NLM_F_REQUEST,
/// and each message carries the request's sequence number and the
/// socket's own port id, 0, whatever port id the request put. glibc sends
/// one message at a time: those after it are logged and dropped.
pub fn route(sent: &[u8]) -> Vec<u8> {
    let len = sent.get(NLMSG_LEN).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if len < NLMSG_HDRLEN || len > sent.len() {
        return Vec::new();
    }
    if sent.len() > len.next_multiple_of(4) {
        missing!("netlink messages after a send's first");
    }
    let request = &sent[..len];
    let ty = u16::from_le_bytes(request[NLMSG_TYPE].try_into().unwrap()) as u32;
    let flags = u16::from_le_bytes(request[NLMSG_FLAGS].try_into().unwrap()) as u32;
    if flags & NLM_F_REQUEST == 0 {
        return Vec::new();
    }
    let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
    // rtgenmsg's family (rtmsg's too): IPv6 has no addresses or routes
    // here, so NLMSG_DONE alone.
    let ipv6 = request.get(NLMSG_HDRLEN) == Some(&(AF_INET6 as u8));
    let of_family = |dump: &[u8]| {
        let done = &dump[dump.len() - DONE_LEN..];
        if ipv6 { done.to_vec() } else { dump.to_vec() }
    };
    let mut answer = if dump && ty == RTM_GETLINK as u32 {
        LINKS.to_vec()
    } else if dump && ty == RTM_GETADDR as u32 {
        of_family(ADDRS)
    } else if dump && ty == RTM_GETROUTE as u32 {
        of_family(ROUTES)
    } else if let Some(one) = link(request).filter(|_| !dump && ty == RTM_GETLINK as u32) {
        one.to_vec()
    } else {
        missing!("netlink route request {ty}, flags {flags:#x}");
        // struct nlmsghdr (no flags; the sequence and port set below), then
        // struct nlmsgerr: the error and the request echoed.
        let error = (-(EOPNOTSUPP as i32)).to_le_bytes();
        let len = (NLMSG_HDRLEN + error.len() + len) as u32;
        let ty = (NLMSG_ERROR as u16).to_le_bytes();
        [&len.to_le_bytes()[..], &ty, &[0; 10], &error, request].concat()
    };
    let mut at = 0;
    while at < answer.len() {
        let message = &mut answer[at..];
        message[NLMSG_SEQ].copy_from_slice(&request[NLMSG_SEQ]);
        message[NLMSG_PORT].fill(0);
        at += u32::from_le_bytes(message[NLMSG_LEN].try_into().unwrap()) as usize;
    }
    answer
}

/// struct ifinfomsg's index, after its family, padding, and type.
const IFI_INDEX: Range<usize> = NLMSG_HDRLEN + 4..NLMSG_HDRLEN + 8;

/// The interface a request's struct ifinfomsg names by its index, lo's
/// 1 or eth0's 2: its message, or None if there is none.
fn link(request: &[u8]) -> Option<&'static [u8]> {
    match request.get(IFI_INDEX)? {
        [1, 0, 0, 0] => Some(LINK_1),
        [2, 0, 0, 0] => Some(LINK_2),
        _ => None,
    }
}
