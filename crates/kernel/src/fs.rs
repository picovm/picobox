//! The file system: one in-memory tree that starts as the image (at the
//! start of the disk, DISK) and is filled in lazily. A directory's entries
//! are read from the image on first use; a file's data is its pages on the
//! disk, the image's written in place (`Data`). Deleting just removes the node, so
//! there are no whiteouts, and since the tree lives in guest memory, a
//! fork of the VM copies it too.

pub mod fd;
pub mod file;
pub mod pipe;
pub mod poll;

use crate::frame::{self, PAGE};
use crate::time::SEC;
use crate::{Global, Result};
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::{RefCell, RefMut};
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use proc::SelfFile;
use worldline_abi::{STDERR, STDOUT, WRITE};
use worldline_image::{Entry, Image};

pub type NodeRef = Rc<RefCell<Node>>;

/// Symlinks one path may pass through, as Linux.
const MAX_SYMLINKS: u32 = 40;

pub struct Node {
    pub ino: u64,
    /// Names of a file or symlink (hard links); directories count theirs.
    pub nlink: u32,
    /// File type and permissions, as in `st_mode`.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Its last change, in ns since 1970: written, truncated, or (for a
    /// directory) a name added or removed. Atime and ctime say the same.
    pub mtime: i64,
    /// Dangling for the root, whose parent is itself.
    parent: Weak<RefCell<Node>>,
    pub kind: Kind,
}

pub enum Kind {
    File(Data),
    Symlink(Vec<u8>),
    /// `unread`: the image entry whose children are not in `entries` yet.
    Dir {
        entries: BTreeMap<Vec<u8>, NodeRef>,
        unread: Option<u32>,
    },
    Dev(Dev),
    /// A pipe's end.
    Pipe(pipe::Stream),
    /// A socket: an internet one, or a Unix one (a socketpair's end too).
    Socket(crate::net::SocketRef),
    /// A file of /proc/self, made for the process using it.
    Proc(SelfFile),
    /// eventfd: a counter (poll.rs).
    EventFd(crate::poll::EventFd),
    Epoll(crate::poll::Epoll),
    /// A named pipe (mknod, mkfifo): opening it gives an end of its pipe.
    Fifo(pipe::PipeRef),
}

/// A regular file's contents, in pages on the disk, which mappings of the
/// file map too: a file from the image starts as its pages there (its
/// own, as the flattener page-aligns every file), written in place, and
/// pages past them are frames of its own, given back when it is deleted
/// (shared anonymous memory's, in RAM, when its last mapping goes).
/// A page's bytes past the end are zeros; a page it has none of reads as
/// zeros.
#[derive(Default)]
pub struct Data {
    /// The file's first page in the image, and how many of its pages there
    /// are its (none for a new file; truncation cuts them).
    image: u64,
    image_pages: u64,
    /// Page index to frame, for pages past the image's.
    frames: BTreeMap<u64, u64>,
    len: u64,
    /// Its frames are RAM's, not the disk's: shared anonymous memory's, so
    /// `-m` counts it, as Linux's memory cgroup counts shmem.
    ram: bool,
}

impl Data {
    pub fn in_ram() -> Data {
        Data { image: 0, image_pages: 0, frames: BTreeMap::new(), len: 0, ram: true }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// Copy what is at `off` into `out`, up to the end; how much.
    pub fn read(&self, off: u64, out: &mut [u8]) -> usize {
        let n = self.len.saturating_sub(off).min(out.len() as u64) as usize;
        for (index, in_page, part) in pieces(off, n) {
            let out = &mut out[part];
            match self.page(index) {
                Some(frame) => out.copy_from_slice(&frame::bytes(frame)[in_page..][..out.len()]),
                None => out.fill(0),
            }
        }
        n
    }

    /// Write `bytes` at `off`, growing the file: how much went in before
    /// the disk was full (ENOSPC if nothing did).
    pub fn write(&mut self, off: u64, bytes: &[u8]) -> Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let mut done = 0;
        for (index, in_page, part) in pieces(off, bytes.len()) {
            let Some(frame) = self.frame(index) else { break };
            frame::bytes(frame)[in_page..][..part.len()].copy_from_slice(&bytes[part.clone()]);
            done = part.end;
        }
        if done == 0 {
            return Err(ENOSPC);
        }
        self.len = self.len.max(off + done as u64);
        Ok(done)
    }

    pub fn truncate(&mut self, len: u64) {
        // The image's pages past the end are no longer the file's (a
        // mapping of one keeps it as it was: a known difference from Linux).
        self.image_pages = self.image_pages.min(len.div_ceil(PAGE));
        if let Some(frame) = self.page(len / PAGE) {
            frame::bytes(frame)[(len % PAGE) as usize..].fill(0);
        }
        // A frame past the end that a mapping still maps stays, zeroed, so
        // that the mapping goes on seeing the file if it grows again.
        self.frames.retain(|&index, &mut frame| {
            let keep = index * PAGE < len || frame::needs_copy(frame);
            if !keep {
                frame::release(frame);
            } else if index * PAGE >= len {
                frame::bytes(frame).fill(0);
            }
            keep
        });
        self.len = len;
    }

    /// Page `index`, made (zeroed) if the file has none; None if the disk
    /// (or RAM, for one `in_ram`) is full.
    pub fn frame(&mut self, index: u64) -> Option<u64> {
        self.page(index).or_else(|| {
            let frame = if self.ram { frame::alloc() } else { frame::alloc_disk()? };
            self.frames.insert(index, frame);
            Some(frame)
        })
    }

    /// Page `index`, if the file has it: in the image, or a frame.
    pub fn page(&self, index: u64) -> Option<u64> {
        if index < self.image_pages {
            return Some(self.image + index * PAGE);
        }
        self.frames.get(&index).copied()
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        self.frames.values().for_each(|&frame| frame::release(frame));
    }
}

/// [off, off + len) in pieces that don't cross a page: each one's page
/// index, where in its page it starts, and where in the range it is.
fn pieces(off: u64, len: usize) -> impl Iterator<Item = (u64, usize, Range<usize>)> {
    let mut done = 0;
    core::iter::from_fn(move || {
        let at = off + done as u64;
        let in_page = (at % PAGE) as usize;
        let n = (PAGE as usize - in_page).min(len - done);
        let piece = (at / PAGE, in_page, done..done + n);
        done += n;
        (n > 0).then_some(piece)
    })
}

#[derive(Clone, Copy)]
pub enum Dev {
    Null,
    /// Reads zeros; writes go nowhere, as /dev/null's.
    Zero,
    /// /dev/random and /dev/urandom: getrandom's bytes.
    Random,
    /// fd 0 with `wl run -i`: the VMM's stdin.
    Stdin,
    /// fd 1 and 2: the VMM's STDOUT and STDERR; pipes, as under `docker
    /// run` without `-t`.
    Stdout,
    Stderr,
}

impl Dev {
    /// A read: zeros, random bytes, stdin's next bytes, or the end.
    pub fn read(self, out: &mut [u8]) -> usize {
        match self {
            Dev::Zero => {
                out.fill(0);
                out.len()
            }
            Dev::Random => {
                crate::time::random(out);
                out.len()
            }
            Dev::Stdin => crate::host::stdin_read(out),
            Dev::Null | Dev::Stdout | Dev::Stderr => 0,
        }
    }

    /// A write: stdout's and stderr's to the VMM's output, the rest
    /// dropped; all of it is taken.
    pub fn write(self, bytes: &[u8]) -> usize {
        match self {
            Dev::Stdout => crate::host::out(WRITE, STDOUT, bytes),
            Dev::Stderr => crate::host::out(WRITE, STDERR, bytes),
            Dev::Null | Dev::Zero | Dev::Random | Dev::Stdin => {}
        }
        bytes.len()
    }
}

pub fn image() -> Image<'static> {
    let len = crate::boot().image_len as usize;
    let bytes = unsafe { core::slice::from_raw_parts(crate::phys(worldline_abi::DISK), len) };
    Image::new(bytes)
}

static ROOT: Global<Option<NodeRef>> = Global::new(None);
static NEXT_INO: Global<u64> = Global::new(0);
/// Image files with hard links, by inode: their names share one node.
static LINKED: Global<BTreeMap<u32, Weak<RefCell<Node>>>> = Global::new(BTreeMap::new());

pub fn root() -> NodeRef {
    ROOT.get().clone().unwrap()
}

pub fn init() {
    let img = image();
    *NEXT_INO.get() = img.entries() as u64; // image entries use 1..=entries
    *ROOT.get() = Some(from_image(&img, img.root(), Weak::new()));
    let dev_dir = mkdir_p(b"/dev", 0o755);
    mkdir_p(b"/dev/shm", 0o1777); // POSIX shared memory and semaphores (multiprocessing)
    for (name, dev) in [
        (&b"null"[..], Dev::Null),
        (b"zero", Dev::Zero),
        (b"random", Dev::Random),
        (b"urandom", Dev::Random),
    ] {
        let _ = insert(&dev_dir, name, S_IFCHR | 0o666, Kind::Dev(dev));
    }
    proc::init();
}

/// Where a symlink points.
pub fn link_target(node: &NodeRef) -> Option<Vec<u8>> {
    match &node.borrow().kind {
        Kind::Symlink(t) => Some(t.clone()),
        Kind::Proc(file) => proc::link_target(*file),
        _ => None,
    }
}

fn from_image(img: &Image<'static>, e: Entry, parent: Weak<RefCell<Node>>) -> NodeRef {
    let linked = e.nlink > 1 && !e.is_dir();
    if linked && let Some(node) = LINKED.get().get(&e.ino).and_then(Weak::upgrade) {
        return node;
    }
    let kind = match e.mode & S_IFMT {
        S_IFDIR => Kind::Dir { entries: BTreeMap::new(), unread: Some(e.index) },
        S_IFLNK => Kind::Symlink(img.data(&e).to_vec()),
        _ => {
            let data = img.data(&e);
            let len = data.len() as u64;
            Kind::File(Data {
                image: data.as_ptr() as u64 - worldline_abi::DIRECT_MAP,
                image_pages: len.div_ceil(PAGE),
                frames: BTreeMap::new(),
                len,
                ram: false,
            })
        }
    };
    let node = Rc::new(RefCell::new(Node {
        ino: e.ino as u64 + 1,
        nlink: e.nlink,
        mode: e.mode,
        uid: e.uid,
        gid: e.gid,
        mtime: e.mtime * SEC as i64,
        parent,
        kind,
    }));
    if linked {
        LINKED.get().insert(e.ino, Rc::downgrade(&node));
    }
    node
}

pub fn empty_dir() -> Kind {
    Kind::Dir { entries: BTreeMap::new(), unread: None }
}

/// A node not (yet) in the tree.
pub fn new_node(mode: u32, kind: Kind) -> NodeRef {
    *NEXT_INO.get() += 1;
    let ino = *NEXT_INO.get();
    Rc::new(RefCell::new(Node {
        ino,
        nlink: 1,
        mode,
        uid: 0,
        gid: 0,
        mtime: crate::time::realtime_ns(),
        parent: Weak::new(),
        kind,
    }))
}

pub fn is_dir(node: &NodeRef) -> bool {
    matches!(node.borrow().kind, Kind::Dir { .. }) || proc::is_dir(node)
}

/// A directory's entries, read from the image on first use.
pub fn entries(dir: &NodeRef) -> Result<RefMut<'_, BTreeMap<Vec<u8>, NodeRef>>> {
    let mut node = dir.borrow_mut();
    let Kind::Dir { entries, unread } = &mut node.kind else { return Err(ENOTDIR) };
    if let Some(index) = unread.take() {
        let img = image();
        for e in img.children(&img.entry(index)) {
            let child = from_image(&img, e, Rc::downgrade(dir));
            entries.insert(img.name(&e).to_vec(), child);
        }
    }
    Ok(RefMut::map(node, |n| match &mut n.kind {
        Kind::Dir { entries, .. } => entries,
        _ => unreachable!(),
    }))
}

pub fn parent(node: &NodeRef) -> NodeRef {
    let parent = node.borrow().parent.upgrade();
    parent.unwrap_or_else(|| node.clone())
}

/// Resolve a path argument relative to `dirfd`.
pub fn lookup(dirfd: u64, path: &[u8], follow: bool) -> Result<NodeRef> {
    if path.is_empty() {
        return Err(ENOENT);
    }
    let found = resolve(&start(dirfd)?, path, follow);
    let logged = [&b"/proc/"[..], b"/sys/", b"/dev/"].iter().any(|dir| path.starts_with(dir));
    if matches!(found, Err(ENOENT)) && logged {
        crate::host::missing(format_args!("{}", alloc::string::String::from_utf8_lossy(path)));
    }
    found
}

/// The directory a path argument starts from: `dirfd`'s, or the cwd.
pub fn start(dirfd: u64) -> Result<NodeRef> {
    if dirfd as i32 == AT_FDCWD { Ok(fd::cwd()) } else { Ok(fd::get(dirfd)?.borrow().node.clone()) }
}

/// Resolve `path` from `start`, following symlinks, and the last component
/// too if `follow`.
pub fn resolve(start: &NodeRef, path: &[u8], follow: bool) -> Result<NodeRef> {
    resolve_depth(start, path, follow, 0)
}

fn resolve_depth(start: &NodeRef, path: &[u8], follow: bool, depth: u32) -> Result<NodeRef> {
    let mut cur = if path.starts_with(b"/") { crate::fd::root() } else { start.clone() };
    let mut parts = path.split(|&b| b == b'/').filter(|c| !c.is_empty()).peekable();
    while let Some(name) = parts.next() {
        let last = parts.peek().is_none();
        if !is_dir(&cur) {
            return Err(ENOTDIR);
        }
        cur = match name {
            b"." => cur,
            b".." if Rc::ptr_eq(&cur, &crate::fd::root()) => cur,
            b".." => parent(&cur),
            _ if proc::is_dir(&cur) => proc::lookup(&cur, name)?,
            _ => {
                let next = entries(&cur)?.get(name).cloned().ok_or(ENOENT)?;
                // A last component that is a symlink is itself the answer,
                // unless asked to follow or a trailing slash wants a directory.
                let follow_link = !last || follow || path.ends_with(b"/");
                let target = if follow_link { link_target(&next) } else { None };
                match target {
                    Some(_) if depth == MAX_SYMLINKS => return Err(ELOOP),
                    Some(t) => resolve_depth(&cur, &t, true, depth + 1)?,
                    None => next,
                }
            }
        };
    }
    if path.ends_with(b"/") && !is_dir(&cur) {
        return Err(ENOTDIR);
    }
    Ok(cur)
}

/// The directory that would hold `path`, and the last component's name.
pub fn resolve_parent<'a>(start: &NodeRef, path: &'a [u8]) -> Result<(NodeRef, &'a [u8])> {
    let mut path = path;
    while path.len() > 1 && path.ends_with(b"/") {
        path = &path[..path.len() - 1];
    }
    let (dir, name) = match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (resolve(start, &path[..i.max(1)], true)?, &path[i + 1..]),
        None => (start.clone(), path),
    };
    match name {
        b"" | b"." | b".." => Err(EINVAL),
        _ => Ok((dir, name)),
    }
}

/// The directory at `path`, made with `mode` where missing, as `mkdir -p`.
pub fn mkdir_p(path: &[u8], mode: u32) -> NodeRef {
    let mut dir = root();
    for name in path.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
        dir = resolve(&dir, name, true)
            .or_else(|_| insert(&dir, name, S_IFDIR | mode, empty_dir()))
            .unwrap();
    }
    dir
}

/// Add a new node named `name` to `dir`.
pub fn insert(dir: &NodeRef, name: &[u8], mode: u32, kind: Kind) -> Result<NodeRef> {
    let mut entries = entries(dir)?;
    if entries.contains_key(name) {
        return Err(EEXIST);
    }
    let node = new_node(mode, kind);
    node.borrow_mut().parent = Rc::downgrade(dir);
    entries.insert(name.to_vec(), node.clone());
    drop(entries);
    touch(dir);
    Ok(node)
}

pub fn touch(node: &NodeRef) {
    node.borrow_mut().mtime = crate::time::realtime_ns();
}

/// Remove `name` from `dir`: a directory (which must be empty) if
/// `want_dir`, anything else otherwise.
pub fn remove(dir: &NodeRef, name: &[u8], want_dir: bool) -> Result<()> {
    let node = entries(dir)?.get(name).cloned().ok_or(ENOENT)?;
    match (is_dir(&node), want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        (true, true) if !entries(&node)?.is_empty() => return Err(ENOTEMPTY),
        _ => {}
    }
    entries(dir)?.remove(name);
    touch(dir);
    let mut n = node.borrow_mut();
    n.nlink = n.nlink.saturating_sub(1);
    Ok(())
}

/// A new name for `node`.
pub fn link(node: &NodeRef, dir: &NodeRef, name: &[u8]) -> Result<()> {
    if is_dir(node) {
        return Err(EPERM);
    }
    let mut entries = entries(dir)?;
    if entries.contains_key(name) {
        return Err(EEXIST);
    }
    entries.insert(name.to_vec(), node.clone());
    drop(entries);
    touch(dir);
    node.borrow_mut().nlink += 1;
    Ok(())
}

/// Whether `node` is `dir` or one of its parents: a directory can't move
/// there, under itself (EINVAL, as on Linux; the tree would get a cycle).
fn under(dir: &NodeRef, node: &NodeRef) -> bool {
    let mut d = dir.clone();
    while !Rc::ptr_eq(&d, node) {
        let p = parent(&d);
        if Rc::ptr_eq(&p, &d) {
            return false; // the root
        }
        d = p;
    }
    true
}

pub fn rename(from: &NodeRef, old: &[u8], to: &NodeRef, new: &[u8]) -> Result<()> {
    let node = entries(from)?.get(old).cloned().ok_or(ENOENT)?;
    if is_dir(&node) && under(to, &node) {
        return Err(EINVAL);
    }
    let existing = entries(to)?.get(new).cloned(); // not in the `if let`: that would keep `to` borrowed
    if let Some(existing) = existing {
        if Rc::ptr_eq(&existing, &node) {
            return Ok(());
        }
        remove(to, new, is_dir(&node))?;
    }
    entries(from)?.remove(old);
    node.borrow_mut().parent = Rc::downgrade(to);
    entries(to)?.insert(new.to_vec(), node);
    touch(from);
    touch(to);
    Ok(())
}

/// The absolute path of a directory, from its parents.
pub fn path_of(dir: &NodeRef) -> Vec<u8> {
    let parent = parent(dir);
    if Rc::ptr_eq(&parent, dir) || Rc::ptr_eq(dir, &crate::fd::root()) {
        return b"/".to_vec();
    }
    let mut path = path_of(&parent);
    if path.len() > 1 {
        path.push(b'/');
    }
    // Its parent is where it was made or last moved to; its name there may
    // be gone (removed, though open or still linked elsewhere).
    let entries = entries(&parent).unwrap();
    let name = entries.iter().find(|(_, n)| Rc::ptr_eq(n, dir));
    path.extend_from_slice(name.map_or(&b"(deleted)"[..], |(name, _)| name));
    path
}

pub mod proc {
    //! /proc's files, which the kernel makes rather than the image holds: those
    //! of /proc/self, each answering for the running process when it is used,
    //! and /proc's fixed ones, made at boot. Only what programs read is here.

    use super::{Data, Kind, NodeRef, empty_dir, insert, mkdir_p, new_node};
    use crate::file::FileRef;
    use crate::{Result, fd};
    use alloc::collections::BTreeMap;
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use linux_raw_sys::errno::*;
    use linux_raw_sys::general::*;

    /// A file of /proc/self.
    #[derive(Clone, Copy)]
    pub enum SelfFile {
        /// exe: a symlink to the running program's file.
        Exe,
        /// maps: opened, a file made then from the address space.
        Maps,
        /// fd: each name N is fd N's file (bash's <(...) hands a pipe on as
        /// /dev/fd/N, a link here).
        Fd,
        /// task: its link count, 2 and one per thread, which Chrome's sandbox
        /// reads to check a process is single-threaded, and each live thread's
        /// directory, empty, which it waits on to go.
        Task,
    }

    pub fn init() {
        let proc = mkdir_p(b"/proc", 0o555);
        let me = mkdir_p(b"/proc/self", 0o555);
        insert(&me, b"exe", S_IFLNK | 0o777, Kind::Proc(SelfFile::Exe)).unwrap();
        insert(&me, b"maps", S_IFREG | 0o444, Kind::Proc(SelfFile::Maps)).unwrap();
        insert(&me, b"fd", S_IFDIR | 0o500, Kind::Proc(SelfFile::Fd)).unwrap();
        insert(&me, b"task", S_IFDIR | 0o555, Kind::Proc(SelfFile::Task)).unwrap();
        // CPU 0, and of its flags only SSE3's ("pni"), without which Debian's
        // chromium launcher won't start.
        fixed(&proc, b"cpuinfo", b"processor\t: 0\nflags\t\t: pni\n\n");
        // As uname says; LibreOffice's launcher takes /proc for not mounted
        // without it.
        fixed(&proc, b"version", b"Linux version 6.8.0 #1 SMP\n");
        let dev = mkdir_p(b"/dev", 0o755);
        for (name, to) in [
            (&b"fd"[..], &b"/proc/self/fd"[..]),
            (b"stdin", b"/proc/self/fd/0"),
            (b"stdout", b"/proc/self/fd/1"),
            (b"stderr", b"/proc/self/fd/2"),
        ] {
            let _ = insert(&dev, name, S_IFLNK | 0o777, Kind::Symlink(to.to_vec()));
        }
    }

    /// A read-only file in `dir` holding `text`.
    fn fixed(dir: &NodeRef, name: &[u8], text: &[u8]) {
        let mut data = Data::default();
        data.write(0, text).unwrap();
        insert(dir, name, S_IFREG | 0o444, Kind::File(data)).unwrap();
    }

    /// Whether `node` is /proc/self/fd or /proc/self/task, whose entries are
    /// found by `lookup`.
    pub fn is_dir(node: &NodeRef) -> bool {
        matches!(node.borrow().kind, Kind::Proc(SelfFile::Fd | SelfFile::Task))
    }

    /// `name` in /proc/self/fd or /proc/self/task (`dir`, which `is_dir`).
    pub fn lookup(dir: &NodeRef, name: &[u8]) -> Result<NodeRef> {
        let name = core::str::from_utf8(name).ok();
        let Kind::Proc(file) = dir.borrow().kind else { unreachable!() };
        match file {
            SelfFile::Fd => {
                let fd = name.and_then(|n| n.parse().ok());
                let file = fd.and_then(|fd| fd::get(fd).ok()).ok_or(ENOENT)?;
                Ok(file.borrow().node.clone())
            }
            // A live thread's directory, empty: Chrome's sandbox waits for a
            // stopped thread's to go.
            _ => {
                let tid = name.and_then(|n| n.parse().ok());
                tid.filter(|&tid| crate::proc::is_thread(tid)).ok_or(ENOENT)?;
                Ok(new_node(S_IFDIR | 0o555, empty_dir()))
            }
        }
    }

    /// Where /proc/self/exe points: the running program's file.
    pub fn link_target(file: SelfFile) -> Option<Vec<u8>> {
        match file {
            SelfFile::Exe => Some(crate::mm::exe()),
            _ => None,
        }
    }

    /// /proc/self/maps, opened: a file of the address space as it is now.
    pub fn open_maps() -> Result<NodeRef> {
        let mut maps = Data::default();
        maps.write(0, &crate::mm::maps())?;
        Ok(new_node(S_IFREG | 0o444, Kind::File(maps)))
    }

    /// /proc/self/task's link count: 2 and one per thread, as Linux's.
    pub fn task_nlink() -> u64 {
        2 + crate::proc::threads() as u64
    }

    /// /proc/self/fd's entries: each open fd, as it is read, a link to its
    /// file (Chromium's crash reporter lists them).
    pub fn fd_entries() -> BTreeMap<Vec<u8>, NodeRef> {
        let link =
            |f: &FileRef| new_node(S_IFLNK | 0o777, Kind::Symlink(fd_link(&f.borrow().node)));
        fd::open_fds().map(|(n, file)| (alloc::format!("{n}").into_bytes(), link(file))).collect()
    }

    /// What /proc/self/fd/N links to: its file's path, or Linux's
    /// "kind:[inode]" for a nameless file.
    pub fn fd_link(node: &NodeRef) -> Vec<u8> {
        let named = node.borrow().parent.upgrade().is_some() || Rc::ptr_eq(node, &super::root());
        let n = node.borrow();
        match n.kind {
            _ if named => super::path_of(node),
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
        let (dir, _) = super::resolve_parent(&super::start(dirfd)?, path)?;
        Ok(matches!(dir.borrow().kind, Kind::Proc(SelfFile::Fd)))
    }
}
