//! The file system: one in-memory tree that starts as the image (its
//! layers, one after another from the start of the disk, DISK) and is
//! filled in lazily. A directory's entries are read the first time it is
//! listed or changed, merged across the layers that have it
//! (`kernook_image::merge`), and a lookup before then makes only the node
//! it finds (`child`); a file's data is
//! its pages on the disk, a layer's written in place (`Data`). Deleting just
//! removes the node, so the guest writes no whiteouts, and since the tree
//! lives in guest memory, a fork of the VM copies it too.

use crate::file::FileRef;
use crate::frame::{self, PAGE};
use crate::time::SEC;
use crate::{Global, Result, fd};
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::{RefCell, RefMut};
use core::hash::BuildHasherDefault;
use core::ops::Range;
use kernook_abi::{STDERR, STDOUT, WRITE};
use kernook_image::{At, Image, Merged};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub type NodeRef = Rc<RefCell<Node>>;

/// Symlinks one path may pass through, as Linux.
pub const MAX_SYMLINKS: u32 = 40;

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
    /// `unread`: the directory's entry in each layer whose entries under
    /// it aren't in `entries` yet (`Merged::sources`), none once read.
    Dir {
        entries: Entries,
        unread: Vec<At>,
    },
    Dev(Dev),
    /// A pipe's end.
    Pipe(crate::pipe::Stream),
    /// A socket: an internet one, or a Unix one (a socketpair's end too).
    Socket(crate::net::SocketRef),
    /// A file of /proc/self, answering for the process using it.
    Proc(ProcFile),
    /// eventfd: a counter (poll.rs).
    EventFd(crate::poll::EventFd),
    Epoll(crate::poll::Epoll),
    /// A named pipe (mknod, mkfifo): opening it gives an end of its pipe.
    Fifo(crate::pipe::PipeRef),
}

/// A directory's entries, by hash: lookups are most of a directory's use
/// (the measurements). `getdents` lists a copy of the names, sorted. The
/// hasher is fixed, so runs repeat.
pub type Entries = hashbrown::HashMap<Rc<[u8]>, NodeRef, BuildHasherDefault<rustc_hash::FxHasher>>;

/// A regular file's contents, in pages on the disk, which mappings of the
/// file map too: a file from the image starts as its pages there (its
/// own, as conversion page-aligns every file), written in place, and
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
    /// fd 0 with `nook run -i`: the VMM's stdin.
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
            Dev::Stdin => crate::vmm::stdin_read(out),
            Dev::Null | Dev::Stdout | Dev::Stderr => 0,
        }
    }

    /// A write: stdout's and stderr's to the VMM's output, the rest
    /// dropped; all of it is taken.
    pub fn write(self, bytes: &[u8]) -> usize {
        match self {
            Dev::Stdout => crate::vmm::out(WRITE, STDOUT, bytes),
            Dev::Stderr => crate::vmm::out(WRITE, STDERR, bytes),
            Dev::Null | Dev::Zero | Dev::Random | Dev::Stdin => {}
        }
        bytes.len()
    }
}

/// The image's layers, oldest first, as the boot block gives them.
pub fn layers() -> &'static [Image<'static>] {
    LAYERS.get()
}

static LAYERS: Global<Vec<Image<'static>>> = Global::new(Vec::new());
static ROOT: Global<Option<NodeRef>> = Global::new(None);
static NEXT_INO: Global<u64> = Global::new(0);
/// Layers' files with hard links, by layer and inode (its first entry):
/// their names share one node.
static LINKED: Global<BTreeMap<At, Weak<RefCell<Node>>>> = Global::new(BTreeMap::new());

pub fn tree_root() -> NodeRef {
    ROOT.get().clone().unwrap()
}

pub fn init() {
    let mut at = kernook_abi::DISK;
    while at < kernook_abi::DISK + crate::boot().image_len {
        let img = unsafe { Image::at(crate::phys(at)) };
        at += img.span() as u64;
        LAYERS.get().push(img);
    }
    // A layer's entries are inodes layer << 32 + 1 on (`from_image`); then
    // the kernel's own.
    *NEXT_INO.get() = (layers().len() as u64) << 32;
    *ROOT.get() = Some(from_image(kernook_image::root(layers()), Weak::new()));
    let dev_dir = mkdir_p(b"/dev", 0o755);
    mkdir_p(b"/dev/shm", 0o1777); // POSIX shared memory and semaphores (multiprocessing)
    let chr = |dev| (S_IFCHR | 0o666, Kind::Dev(dev));
    let symlink = |to: &[u8]| (S_IFLNK | 0o777, Kind::Symlink(to.to_vec()));
    for (name, (mode, kind)) in [
        (&b"null"[..], chr(Dev::Null)),
        (b"zero", chr(Dev::Zero)),
        (b"random", chr(Dev::Random)),
        (b"urandom", chr(Dev::Random)),
        (b"fd", symlink(b"/proc/self/fd")),
        (b"stdin", symlink(b"/proc/self/fd/0")),
        (b"stdout", symlink(b"/proc/self/fd/1")),
        (b"stderr", symlink(b"/proc/self/fd/2")),
    ] {
        let _ = insert(&dev_dir, name, mode, kind);
    }
    make_proc();
}

/// Where a symlink points.
pub fn link_target(node: &NodeRef) -> Option<Vec<u8>> {
    match &node.borrow().kind {
        Kind::Symlink(t) => Some(t.clone()),
        Kind::Proc(ProcFile::Exe) => Some(crate::mm::exe()),
        _ => None,
    }
}

/// The node of a name in the layers, `merged` (`kernook_image::merge`'s).
fn from_image(merged: Merged, parent: Weak<RefCell<Node>>) -> NodeRef {
    let Merged { layer, entry: e, sources, .. } = merged;
    let img = layers()[layer];
    let linked = e.nlink > 1 && !e.is_dir();
    if linked && let Some(node) = LINKED.get().get(&(layer, e.ino)).and_then(Weak::upgrade) {
        return node;
    }
    let kind = match e.mode & S_IFMT {
        S_IFDIR => Kind::Dir { entries: Entries::default(), unread: sources },
        S_IFLNK => Kind::Symlink(img.data(&e).to_vec()),
        _ => {
            let data = img.data(&e);
            let len = data.len() as u64;
            Kind::File(Data {
                image: data.as_ptr() as u64 - kernook_abi::DIRECT_MAP,
                image_pages: len.div_ceil(PAGE),
                frames: BTreeMap::new(),
                len,
                ram: false,
            })
        }
    };
    let node = Rc::new(RefCell::new(Node {
        ino: ((layer as u64) << 32) + e.ino as u64 + 1,
        nlink: e.nlink,
        mode: e.mode,
        uid: e.uid,
        gid: e.gid,
        mtime: e.mtime * SEC as i64,
        parent,
        kind,
    }));
    if linked {
        LINKED.get().insert((layer, e.ino), Rc::downgrade(&node));
    }
    node
}

pub fn empty_dir() -> Kind {
    Kind::Dir { entries: Entries::default(), unread: Vec::new() }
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
    matches!(node.borrow().kind, Kind::Dir { .. } | Kind::Proc(ProcFile::Fd | ProcFile::Task))
}

/// A directory's entries, merged from the layers the first time it is
/// listed or changed (a lookup alone uses `child`), the nodes lookups made
/// kept.
pub fn entries(dir: &NodeRef) -> Result<RefMut<'_, Entries>> {
    listing(dir, &mut Vec::new())
}

/// The same, and if they are merged now, their names in `sorted`, in the
/// order the merge gives them, so a listing needn't sort them.
pub fn listing<'a>(dir: &'a NodeRef, sorted: &mut Vec<Rc<[u8]>>) -> Result<RefMut<'a, Entries>> {
    let mut node = dir.borrow_mut();
    let Kind::Dir { entries, unread } = &mut node.kind else { return Err(ENOTDIR) };
    if !unread.is_empty() {
        // Names looked up already keep their nodes.
        kernook_image::merge(layers(), &core::mem::take(unread), |name, merged| {
            let name: Rc<[u8]> = name.into();
            entries.entry(name.clone()).or_insert_with(|| from_image(merged, Rc::downgrade(dir)));
            sorted.push(name);
        });
    }
    Ok(RefMut::map(node, |n| match &mut n.kind {
        Kind::Dir { entries, .. } => entries,
        _ => unreachable!(),
    }))
}

/// `dir`'s entry `name`. Unread, the directory gives that one alone, from
/// the layers (`kernook_image::find`): a lookup makes no nodes for the
/// names beside it. What changes a directory reads it all first
/// (`entries`), so its unread names are the layers' as they were.
pub fn child(dir: &NodeRef, name: &[u8]) -> Result<NodeRef> {
    let mut node = dir.borrow_mut();
    let Kind::Dir { entries, unread } = &mut node.kind else { return Err(ENOTDIR) };
    if let Some(child) = entries.get(name) {
        return Ok(child.clone());
    }
    let merged = kernook_image::find(layers(), unread, name).ok_or(ENOENT)?;
    let child = from_image(merged, Rc::downgrade(dir));
    entries.insert(name.into(), child.clone());
    Ok(child)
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
        crate::vmm::missing(format_args!("{}", alloc::string::String::from_utf8_lossy(path)));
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
    let mut cur = if path.starts_with(b"/") { crate::fd::root_dir() } else { start.clone() };
    let mut parts = path.split(|&b| b == b'/').filter(|c| !c.is_empty()).peekable();
    while let Some(name) = parts.next() {
        let last = parts.peek().is_none();
        if !is_dir(&cur) {
            return Err(ENOTDIR);
        }
        cur = match name {
            b"." => cur,
            b".." if Rc::ptr_eq(&cur, &crate::fd::root_dir()) => cur,
            b".." => parent(&cur),
            _ if matches!(cur.borrow().kind, Kind::Proc(_)) => proc_lookup(&cur, name)?,
            _ => {
                let next = child(&cur, name)?;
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
    let mut dir = tree_root();
    for name in path.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
        dir = resolve(&dir, name, true)
            .or_else(|_| insert(&dir, name, S_IFDIR | mode, empty_dir()))
            .unwrap();
    }
    dir
}

pub fn insert(dir: &NodeRef, name: &[u8], mode: u32, kind: Kind) -> Result<NodeRef> {
    add(dir, name, || {
        let node = new_node(mode, kind);
        node.borrow_mut().parent = Rc::downgrade(dir);
        node
    })
}

/// Name the node `node()` gives `name` in `dir`, unless the name is taken
/// (then `node` isn't called: a new node would take an inode number and
/// read the clock).
fn add(dir: &NodeRef, name: &[u8], node: impl FnOnce() -> NodeRef) -> Result<NodeRef> {
    let mut entries = entries(dir)?;
    if entries.contains_key(name) {
        return Err(EEXIST);
    }
    let node = node();
    entries.insert(name.into(), node.clone());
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
    add(dir, name, || node.clone())?;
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
    entries(to)?.insert(new.into(), node);
    touch(from);
    touch(to);
    Ok(())
}

/// The absolute path of a directory, from its parents.
pub fn path_of(dir: &NodeRef) -> Vec<u8> {
    let parent = parent(dir);
    if Rc::ptr_eq(&parent, dir) || Rc::ptr_eq(dir, &crate::fd::root_dir()) {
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

// /proc's files, which the kernel makes rather than the image holds: those
// of /proc/self, each answering for the running process when it is used,
// and /proc's fixed ones, made at boot. Only what programs read is here.

/// A file of /proc/self.
#[derive(Clone, Copy)]
pub enum ProcFile {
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

fn make_proc() {
    let proc = mkdir_p(b"/proc", 0o555);
    let me = mkdir_p(b"/proc/self", 0o555);
    insert(&me, b"exe", S_IFLNK | 0o777, Kind::Proc(ProcFile::Exe)).unwrap();
    insert(&me, b"maps", S_IFREG | 0o444, Kind::Proc(ProcFile::Maps)).unwrap();
    insert(&me, b"fd", S_IFDIR | 0o500, Kind::Proc(ProcFile::Fd)).unwrap();
    insert(&me, b"task", S_IFDIR | 0o555, Kind::Proc(ProcFile::Task)).unwrap();
    // CPU 0, and of its flags only SSE3's ("pni"), without which Debian's
    // chromium launcher won't start.
    let cpuinfo = b"processor\t: 0\nflags\t\t: pni\n\n";
    insert(&proc, b"cpuinfo", S_IFREG | 0o444, text(cpuinfo).unwrap()).unwrap();
    // As uname says; LibreOffice's launcher takes /proc for not mounted
    // without it.
    let version = b"Linux version 6.8.0 #1 SMP\n";
    insert(&proc, b"version", S_IFREG | 0o444, text(version).unwrap()).unwrap();
}

/// A file holding `text` (/proc's, read-only).
fn text(bytes: &[u8]) -> Result<Kind> {
    let mut data = Data::default();
    data.write(0, bytes)?;
    Ok(Kind::File(data))
}

/// `name` in /proc/self/fd or /proc/self/task (`dir`).
fn proc_lookup(dir: &NodeRef, name: &[u8]) -> Result<NodeRef> {
    let name = core::str::from_utf8(name).ok();
    let Kind::Proc(file) = dir.borrow().kind else { unreachable!() };
    match file {
        ProcFile::Fd => {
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

/// /proc/self/maps, opened: a file of the address space as it is now.
pub fn proc_maps() -> Result<NodeRef> {
    Ok(new_node(S_IFREG | 0o444, text(&crate::mm::maps())?))
}

/// /proc/self/fd's entries: each open fd, as it is read, a link to its
/// file (Chromium's crash reporter lists them).
pub fn proc_fd_entries() -> Entries {
    let link = |f: &FileRef| new_node(S_IFLNK | 0o777, Kind::Symlink(fd_link(&f.borrow().node)));
    fd::open_fds().map(|(n, file)| (alloc::format!("{n}").as_bytes().into(), link(file))).collect()
}

/// What /proc/self/fd/N links to: its file's path, or Linux's
/// "kind:[inode]" for a nameless file.
pub fn fd_link(node: &NodeRef) -> Vec<u8> {
    let named = node.borrow().parent.upgrade().is_some() || Rc::ptr_eq(node, &tree_root());
    let n = node.borrow();
    match n.kind {
        _ if named => path_of(node),
        Kind::Pipe(_) => alloc::format!("pipe:[{}]", n.ino).into_bytes(),
        Kind::Socket(_) => alloc::format!("socket:[{}]", n.ino).into_bytes(),
        _ => alloc::format!("anon_inode:[{}]", n.ino).into_bytes(),
    }
}

/// Whether `path` from `dirfd` names an entry of /proc/self/fd, whose
/// readlink is `fd_link`'s. Only a path through an fd directory takes the
/// second lookup.
pub fn in_proc_fd(dirfd: u64, path: &[u8]) -> Result<bool> {
    if !path.windows(3).any(|w| w == b"fd/") {
        return Ok(false);
    }
    let (dir, _) = resolve_parent(&start(dirfd)?, path)?;
    Ok(matches!(dir.borrow().kind, Kind::Proc(ProcFile::Fd)))
}
