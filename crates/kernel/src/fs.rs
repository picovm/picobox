//! The file system: one in-memory tree that starts as the image (the
//! image's index, which merges its layers, after them past RAM's end)
//! and is filled in lazily. A directory is its names in the index, read
//! in place, under the program's changes to them (`Dir`); a lookup makes
//! only the node it finds (`child`); a file's data is its pages, a
//! layer's written in place (`Data`). Deleting just removes the name, so
//! the guest writes no whiteouts, and since the tree lives in guest
//! memory, a fork of the VM copies it too.

use crate::file::FileRef;
use crate::frame::{self, PAGE};
use crate::time::SEC;
use crate::{Global, Result, fd};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::{RefCell, RefMut};
use core::ops::{Bound, Range};
use kernook_abi::{STDERR, STDOUT};
use kernook_image::index::{Entry, Index};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub type NodeRef = Rc<RefCell<Node>>;

/// Symlinks one path may pass through, as Linux.
pub const MAX_SYMLINKS: u32 = 40;

pub struct Node {
    pub ino: u64,
    /// Names of a file or symlink (hard links); a directory's: its name,
    /// its ".", and each subdirectory's "..".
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
    Dir(Dir),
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

/// A directory: its children in the index (`image`'s, sorted by name,
/// read in place), the nodes made of them, by position (a lookup's, or
/// another moved to the name), and the program's changes. Each part is
/// made when first needed, so that a node stays in a 128-byte block.
pub struct Dir {
    /// Its entry in the index; None for one the program made.
    image: Option<u32>,
    /// The image name last looked up, by position: looked up again first.
    hint: u32,
    nodes: Box<[Option<NodeRef>]>,
    changes: Option<Box<Changes>>,
}

#[derive(Default)]
struct Changes {
    /// The image's names removed, by position.
    gone: Vec<bool>,
    /// The names it added, none of them the image's.
    added: BTreeMap<Box<[u8]>, NodeRef>,
}

impl Dir {
    fn new(image: Option<u32>) -> Dir {
        Dir { image, hint: 0, nodes: Box::new([]), changes: None }
    }

    fn changes(&mut self) -> &mut Changes {
        self.changes.get_or_insert_default()
    }

    fn added(&self, name: &[u8]) -> Option<&NodeRef> {
        self.changes.as_ref()?.added.get(name)
    }

    /// Its entry in the index, if it has one.
    fn entry(&self) -> Option<&'static Entry> {
        let index: &'static Index = INDEX.get();
        self.image.map(|at| &index.entries[at as usize])
    }

    /// Where `name` is among the image's names, by binary search.
    fn search(&self, name: &[u8]) -> core::result::Result<usize, usize> {
        self.entry().map_or(Err(0), |dir| INDEX.get().search(dir, name))
    }

    /// The node of the image's name `at`, if one is made (`nodes` made
    /// now if it isn't).
    fn node(&mut self, at: usize) -> &mut Option<NodeRef> {
        if self.nodes.is_empty() {
            self.nodes = alloc::vec![None; self.entry().unwrap().children()].into();
        }
        &mut self.nodes[at]
    }

    fn is_gone(&self, at: usize) -> bool {
        self.changes.as_ref().is_some_and(|c| c.gone.get(at).copied().unwrap_or(false))
    }

    /// Mark the image's name `at` removed, or there again.
    fn set_gone(&mut self, at: usize, gone: bool) {
        let children = self.entry().unwrap().children();
        let changes = self.changes();
        if changes.gone.is_empty() {
            changes.gone = alloc::vec![false; children];
        }
        changes.gone[at] = gone;
    }

    /// Its names in order, after `after`: each one's name, inode, and
    /// mode (an image name's from the index, making no node).
    pub fn list<'a>(
        &'a self,
        after: Option<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a> {
        let index: &'static Index = INDEX.get();
        let (first, image) = self.entry().map_or((0, &[][..]), |d| (d.off, index.children(d)));
        let skip = after.map_or(0, |name| self.search(name).map_or_else(|at| at, |at| at + 1));
        let mut image = (skip..image.len())
            .filter(move |&i| !self.is_gone(i))
            .map(move |i| (i, &image[i]))
            .peekable();
        let after = after.map_or(Bound::Unbounded, Bound::Excluded);
        let added =
            self.changes.as_ref().map(|c| c.added.range::<[u8], _>((after, Bound::Unbounded)));
        let mut added = added.into_iter().flatten().peekable();
        core::iter::from_fn(move || {
            let from_image = match (image.peek(), added.peek()) {
                (None, None) => return None,
                (Some((_, e)), Some((name, _))) => index.name(e) < &name[..],
                (from_image, _) => from_image.is_some(),
            };
            if !from_image {
                let (name, node) = added.next().unwrap();
                return Some((&name[..], node.borrow().ino, node.borrow().mode));
            }
            let (i, e) = image.next().unwrap();
            if let Some(Some(node)) = self.nodes.get(i) {
                return Some((index.name(e), node.borrow().ino, node.borrow().mode));
            }
            let at = first + i as u32;
            let ino = if index.meta(e).mode & S_IFMT == S_IFDIR { at } else { index.link(at).0 };
            Some((index.name(e), ino as u64 + 1, index.meta(e).mode))
        })
    }
}

/// A regular file's contents, in frames, which mappings of the file map
/// too: a file from the image starts as its pages there (its own, as
/// conversion page-aligns every file), written in place, and pages past
/// them are frames from RAM; all are freed when it is deleted (shared
/// anonymous memory's when its last mapping goes). A page's bytes past
/// the end are zeros; a page it has none of reads as zeros.
#[derive(Default)]
pub struct Data {
    /// The file's first page in the image, and how many of its pages there
    /// are its (none for a new file; truncation cuts them).
    image: u64,
    image_pages: u64,
    /// Page index to frame, for pages past the image's.
    frames: BTreeMap<u64, u64>,
    len: u64,
}

impl Data {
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
    /// RAM was full (ENOSPC if nothing did).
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
        let pages = self.image_pages.min(len.div_ceil(PAGE));
        (pages..self.image_pages).for_each(|i| frame::release(self.image + i * PAGE));
        self.image_pages = pages;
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

    /// Page `index`, made (zeroed) if the file has none; None if RAM is
    /// all used, so that a write is ENOSPC where a program's page ends the
    /// run (no RAM is kept back for the steps after it: no task has needed
    /// one).
    pub fn frame(&mut self, index: u64) -> Option<u64> {
        self.page(index).or_else(|| {
            let frame = (frame::free_bytes() > 0).then(frame::alloc)?;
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
        let image = (0..self.image_pages).map(|i| self.image + i * PAGE);
        image.chain(self.frames.values().copied()).for_each(frame::release);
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
            Dev::Stdout => crate::vmm::out(STDOUT, bytes),
            Dev::Stderr => crate::vmm::out(STDERR, bytes),
            Dev::Null | Dev::Zero | Dev::Random | Dev::Stdin => {}
        }
        bytes.len()
    }
}

/// The image's index, where the boot block says.
static INDEX: Global<Index<'static>> = Global::new(Index::EMPTY);
static ROOT: Global<Option<NodeRef>> = Global::new(None);
static NEXT_INO: Global<u64> = Global::new(0);
/// The image's files with hard links, by inode (their first entry): their
/// names share one node, kept for the run: one made again would claim its
/// pages again, freed with the first.
static LINKED: Global<BTreeMap<u32, NodeRef>> = Global::new(BTreeMap::new());

pub fn tree_root() -> NodeRef {
    ROOT.get().clone().unwrap()
}

/// The tree of the image's `index`, and the kernel's own files.
pub fn init(index: Index<'static>) {
    *INDEX.get() = index;
    // The index's entries are inodes 1 on (`from_image`); then the kernel's.
    *NEXT_INO.get() = index.entries.len() as u64;
    *ROOT.get() = Some(from_image(0, &index.entries[0], Weak::new()));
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

/// The node of the index's entry `e`, its `at`th.
fn from_image(at: u32, e: &Entry, parent: Weak<RefCell<Node>>) -> NodeRef {
    let index = *INDEX.get();
    let meta = index.meta(e);
    let dir = meta.mode & S_IFMT == S_IFDIR;
    let (ino, nlink) = if dir { (at, e.dir_nlink()) } else { index.link(at) };
    let linked = nlink > 1 && !dir;
    if linked && let Some(node) = LINKED.get().get(&ino) {
        return node.clone();
    }
    let kind = match meta.mode & S_IFMT {
        S_IFDIR => Kind::Dir(Dir::new(Some(at))),
        S_IFLNK => Kind::Symlink(index.target(e).to_vec()),
        // Its data is in its layer, from page `off`.
        _ => {
            let (image, image_pages) = (frame::ram() + e.off as u64 * PAGE, e.size.div_ceil(PAGE));
            frame::claim(image, image_pages);
            Kind::File(Data { image, image_pages, frames: BTreeMap::new(), len: e.size })
        }
    };
    let node = Rc::new(RefCell::new(Node {
        ino: ino as u64 + 1,
        nlink,
        mode: meta.mode,
        uid: meta.uid,
        gid: meta.gid,
        mtime: e.mtime * SEC as i64,
        parent,
        kind,
    }));
    if linked {
        LINKED.get().insert(ino, node.clone());
    }
    node
}

pub fn empty_dir() -> Kind {
    Kind::Dir(Dir::new(None))
}

/// A node not (yet) in the tree.
pub fn new_node(mode: u32, kind: Kind) -> NodeRef {
    *NEXT_INO.get() += 1;
    let ino = *NEXT_INO.get();
    Rc::new(RefCell::new(Node {
        ino,
        nlink: if matches!(kind, Kind::Dir(_)) { 2 } else { 1 },
        mode,
        uid: 0,
        gid: 0,
        mtime: crate::time::realtime_ns(),
        parent: Weak::new(),
        kind,
    }))
}

pub fn is_dir(node: &NodeRef) -> bool {
    matches!(node.borrow().kind, Kind::Dir(_) | Kind::Proc(ProcFile::Fd | ProcFile::Task))
}

/// A directory node's `Dir`.
pub fn dir_of(node: &NodeRef) -> Result<RefMut<'_, Dir>> {
    RefMut::filter_map(node.borrow_mut(), |n| match &mut n.kind {
        Kind::Dir(dir) => Some(dir),
        _ => None,
    })
    .map_err(|_| ENOTDIR)
}

/// `dir`'s entry `name`: the program's, else the index's, by binary
/// search there, its node made now and kept (none for the names beside
/// it).
pub fn child(dir: &NodeRef, name: &[u8]) -> Result<NodeRef> {
    let mut d = dir_of(dir)?;
    if let Some(node) = d.added(name) {
        return Ok(node.clone());
    }
    let index: &'static Index = INDEX.get();
    if let (Some(Some(node)), Some(dir_entry)) = (d.nodes.get(d.hint as usize), d.entry()) {
        let e = &index.children(dir_entry)[d.hint as usize];
        if index.order(e, kernook_image::index::key(name), name).is_eq() {
            return Ok(node.clone());
        }
    }
    let at = d.search(name).map_err(|_| ENOENT)?;
    if d.is_gone(at) {
        return Err(ENOENT);
    }
    d.hint = at as u32;
    let dir_entry = d.entry().unwrap();
    let node = d.node(at).get_or_insert_with(|| {
        let e = &INDEX.get().children(dir_entry)[at];
        from_image(dir_entry.off + at as u32, e, Rc::downgrade(dir))
    });
    Ok(node.clone())
}

/// Give `node` the name `name` in `dir`, where it is free.
fn name_it(dir: &NodeRef, name: &[u8], node: NodeRef) {
    if is_dir(&node) {
        dir.borrow_mut().nlink += 1;
    }
    let mut d = dir_of(dir).unwrap();
    match d.search(name) {
        Ok(at) => {
            d.set_gone(at, false);
            *d.node(at) = Some(node);
        }
        Err(_) => drop(d.changes().added.insert(name.into(), node)),
    }
}

/// Take away `dir`'s name `name`, whose node is made.
fn unname(dir: &NodeRef, name: &[u8]) {
    let mut d = dir_of(dir).unwrap();
    let node = match d.search(name) {
        Ok(at) => {
            d.set_gone(at, true);
            d.node(at).take().unwrap()
        }
        Err(_) => d.changes().added.remove(name).unwrap(),
    };
    drop(d);
    if is_dir(&node) {
        dir.borrow_mut().nlink -= 1;
    }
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
    match child(dir, name) {
        Ok(_) => return Err(EEXIST),
        Err(ENOENT) => {}
        Err(e) => return Err(e),
    }
    let node = node();
    name_it(dir, name, node.clone());
    touch(dir);
    Ok(node)
}

pub fn touch(node: &NodeRef) {
    node.borrow_mut().mtime = crate::time::realtime_ns();
}

/// Remove `name` from `dir`: a directory (which must be empty) if
/// `want_dir`, anything else otherwise.
pub fn remove(dir: &NodeRef, name: &[u8], want_dir: bool) -> Result<()> {
    let node = child(dir, name)?;
    match (is_dir(&node), want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        (true, true) if dir_of(&node)?.list(None).next().is_some() => return Err(ENOTEMPTY),
        _ => {}
    }
    unname(dir, name);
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
    let node = child(from, old)?;
    if is_dir(&node) && under(to, &node) {
        return Err(EINVAL);
    }
    match child(to, new) {
        Ok(existing) if Rc::ptr_eq(&existing, &node) => return Ok(()),
        Ok(_) => remove(to, new, is_dir(&node))?,
        Err(ENOENT) => {}
        Err(e) => return Err(e),
    }
    unname(from, old);
    node.borrow_mut().parent = Rc::downgrade(to);
    name_it(to, new, node);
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
    let d = dir_of(&parent).unwrap();
    let name = d.list(None).find(|&(_, ino, _)| ino == dir.borrow().ino);
    path.extend_from_slice(name.map_or(&b"(deleted)"[..], |(name, _, _)| name));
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
    let version =
        [b"Linux version ", crate::RELEASE.as_bytes(), b" ", crate::VERSION.as_bytes(), b"\n"];
    insert(&proc, b"version", S_IFREG | 0o444, text(&version.concat()).unwrap()).unwrap();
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
pub fn proc_fd_entries() -> Dir {
    let link = |f: &FileRef| new_node(S_IFLNK | 0o777, Kind::Symlink(fd_link(&f.borrow().node)));
    let fds = fd::open_fds().map(|(n, f)| (alloc::format!("{n}").into_bytes().into(), link(f)));
    let added = fds.collect();
    Dir { changes: Some(Box::new(Changes { added, ..Changes::default() })), ..Dir::new(None) }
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
