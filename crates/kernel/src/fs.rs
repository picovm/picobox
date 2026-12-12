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
use crate::{Global, Result, fd};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ops::{Bound, Range};
use kernook_image::index::{Index, Inode};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub type NodeRef = Rc<RefCell<Node>>;

/// Symlinks one path may pass through, as Linux.
pub const MAX_SYMLINKS: u32 = 40;

pub struct Node {
    pub ino: u64,
    /// The index's form of it, an image node's copied whole from there:
    /// its mode, ids, and count of names (a directory's: its name, its
    /// ".", and each subdirectory's ".."); its last change (written, truncated, or,
    /// for a directory, a name added or removed; atime and ctime say the
    /// same); a file's first page in the image (`off`, none for a new
    /// file) and its length; a symlink's target's length; a directory's
    /// children in the index (none for a new one), which stay as they are.
    pub inode: Inode,
    /// Dangling for the root, whose parent is itself.
    parent: Weak<RefCell<Node>>,
    pub kind: Kind,
}

// A node's `Rc` block (its two counts, then the node) stays in the
// heap's 128-byte class: a node is made per file looked up.
const _: () = assert!(2 * size_of::<usize>() + size_of::<RefCell<Node>>() <= 128);

pub enum Kind {
    File(Data),
    /// Its target: an image symlink's borrowed from the index, not copied.
    Symlink(Cow<'static, [u8]>),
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

/// A directory: its children in the index (its node's inode's, sorted by
/// name, read in place; their nodes, once made, are `NODES`'), and the
/// program's changes, made when first needed, so that a node stays in a
/// 128-byte block.
#[derive(Default)]
pub struct Dir {
    /// The image name last looked up, by position: looked up again first.
    hint: u32,
    changes: Option<Box<Changes>>,
}

#[derive(Default)]
struct Changes {
    /// The image's names removed, by position.
    gone: Vec<bool>,
    /// The names it added: an image name here is gone from the image's,
    /// and names another node.
    added: BTreeMap<Box<[u8]>, NodeRef>,
}

impl Dir {
    fn is_gone(&self, at: usize) -> bool {
        self.changes.as_ref().is_some_and(|c| c.gone.get(at).copied().unwrap_or(false))
    }

    /// Mark the image's name `at` among `inode`'s children removed, or
    /// there again.
    fn set_gone(&mut self, inode: &Inode, at: usize, gone: bool) {
        let children = inode.children();
        let changes = self.changes.get_or_insert_default();
        if changes.gone.is_empty() {
            changes.gone = alloc::vec![false; children];
        }
        changes.gone[at] = gone;
    }

    /// Its names in order, after `after` (`inode` is its node's): each
    /// one's name, inode, and type, mode's `S_IFMT` bits (an image name's
    /// from its entry, making no node).
    pub fn list<'a>(
        &'a self,
        inode: &Inode,
        after: Option<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a> {
        let index: &'static Index = INDEX.get();
        let image = index.children(inode);
        let skip =
            after.map_or(0, |name| index.search(inode, name).map_or_else(|at| at, |at| at + 1));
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
                let n = node.borrow();
                return Some((&name[..], n.ino, n.inode.mode & S_IFMT));
            }
            let (_, e) = image.next().unwrap();
            Some((index.name(e), e.ino as u64 + 1, e.ty))
        })
    }
}

/// A regular file's contents, in frames, which mappings of the file map
/// too: a file from the image starts as its pages there (its own, as
/// conversion page-aligns every file), written in place, and pages past
/// them are frames from RAM; all are freed when it is deleted (shared
/// anonymous memory's when its last mapping goes). A page's bytes past
/// the end are zeros; a page it has none of reads as zeros. Where its
/// pages in the image start, and its length, are its node's inode's
/// (`off`, `size`): the node's methods below read and write it.
#[derive(Default)]
pub struct Data {
    /// How many of its pages in the image are its (none for a new file;
    /// truncation cuts them).
    image_pages: u64,
    /// Page index to frame, for pages past the image's.
    frames: BTreeMap<u64, u64>,
}

/// A regular file's methods: each panics on any other node.
impl Node {
    fn data(&self) -> &Data {
        let Kind::File(data) = &self.kind else { unreachable!("not a file") };
        data
    }

    fn data_mut(&mut self) -> &mut Data {
        let Kind::File(data) = &mut self.kind else { unreachable!("not a file") };
        data
    }

    /// Its page `index` in the image, which it has.
    fn image_page(&self, index: u64) -> u64 {
        frame::ram() + (self.inode.off as u64 + index) * PAGE
    }

    /// Copy what is at `off` into `out`, up to the end; how much.
    pub fn read(&self, off: u64, out: &mut [u8]) -> usize {
        let n = self.inode.size.saturating_sub(off).min(out.len() as u64) as usize;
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
        self.inode.size = self.inode.size.max(off + done as u64);
        Ok(done)
    }

    pub fn truncate(&mut self, len: u64) {
        // The image's pages past the end are no longer the file's (a
        // mapping of one keeps it as it was: a known difference from Linux).
        let image_pages = self.data().image_pages;
        let pages = image_pages.min(len.div_ceil(PAGE));
        (pages..image_pages).for_each(|i| frame::release(self.image_page(i)));
        self.data_mut().image_pages = pages;
        if let Some(frame) = self.page(len / PAGE) {
            frame::bytes(frame)[(len % PAGE) as usize..].fill(0);
        }
        // A frame past the end that a mapping still maps stays, zeroed, so
        // that the mapping goes on seeing the file if it grows again.
        self.data_mut().frames.retain(|&index, &mut frame| {
            let keep = index * PAGE < len || frame::needs_copy(frame);
            if !keep {
                frame::release(frame);
            } else if index * PAGE >= len {
                frame::bytes(frame).fill(0);
            }
            keep
        });
        self.inode.size = len;
    }

    /// Page `index`, made (zeroed) if the file has none; None if RAM is
    /// all used, so that a write is ENOSPC where a program's page ends the
    /// run (no RAM is kept back for the steps after it: no task has needed
    /// one).
    pub fn frame(&mut self, index: u64) -> Option<u64> {
        self.page(index).or_else(|| {
            let frame = (frame::free_bytes() > 0).then(frame::alloc)?;
            self.data_mut().frames.insert(index, frame);
            Some(frame)
        })
    }

    /// Page `index`, if the file has it: in the image, or a frame.
    pub fn page(&self, index: u64) -> Option<u64> {
        self.pages()(index)
    }

    /// `page`, its kind checked once for many pages (a fault's around).
    pub fn pages(&self) -> impl Fn(u64) -> Option<u64> + '_ {
        let (data, image) = (self.data(), self.image_page(0));
        move |index| match index < data.image_pages {
            true => Some(image + index * PAGE),
            false => data.frames.get(&index).copied(),
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Kind::File(data) = &self.kind {
            let image = (0..data.image_pages).map(|i| self.image_page(i));
            image.chain(data.frames.values().copied()).for_each(frame::release);
        }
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
    /// fd 1 and 2: the VMM's channel, STDOUT or STDERR; pipes, as under
    /// `docker run` without `-t`.
    Out(u32),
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
            Dev::Null | Dev::Out(_) => 0,
        }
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

/// The image's index, where the boot block says.
static INDEX: Global<Index<'static>> = Global::new(Index::EMPTY);
static ROOT: Global<Option<NodeRef>> = Global::new(None);
static NEXT_INO: Global<u64> = Global::new(0);
/// The nodes made of the image's inodes, by their place in the index, each
/// kept while it has a name: a name not looked up yet holds no node, and a
/// node made again would have its pages, and free them, twice. A hard
/// link's names are one inode, so they find one node.
static NODES: Global<Vec<Option<NodeRef>>> = Global::new(Vec::new());

pub fn tree_root() -> NodeRef {
    ROOT.get().clone().unwrap()
}

/// The tree of the image's `index`, and the kernel's own files.
pub fn init(index: Index<'static>) {
    *INDEX.get() = index;
    // The index's inodes are inodes 1 on (`from_image`); then the kernel's.
    *NEXT_INO.get() = index.inodes.len() as u64;
    *NODES.get() = alloc::vec![None; index.inodes.len()];
    *ROOT.get() = Some(from_image(index.entries[0].ino, Weak::new()));
    let dev_dir = mkdir_p(b"/dev", 0o755);
    mkdir_p(b"/dev/shm", 0o1777); // POSIX shared memory and semaphores (multiprocessing)
    let chr = |dev| (S_IFCHR | 0o666, Kind::Dev(dev));
    let symlink = |to: &'static [u8]| (S_IFLNK | 0o777, Kind::Symlink(to.into()));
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
        // An image may ship /dev links or files of its own: they stay.
        let _ = insert(&dev_dir, name, mode, kind);
    }
    make_proc();
}

/// Where a symlink points.
pub fn link_target(node: &NodeRef) -> Option<Vec<u8>> {
    match &node.borrow().kind {
        Kind::Symlink(t) => Some(t.to_vec()),
        Kind::Proc(ProcFile::Exe) => Some(crate::mm::exe()),
        _ => None,
    }
}

/// A node made of the index's inode `ino`, kept in `NODES`.
fn from_image(ino: u32, parent: Weak<RefCell<Node>>) -> NodeRef {
    let index = *INDEX.get();
    let inode = index.inodes[ino as usize];
    let kind = match inode.mode & S_IFMT {
        S_IFDIR => Kind::Dir(Dir::default()),
        S_IFLNK => Kind::Symlink(index.target(&inode).into()),
        // Its data is in its layer, from page `off`.
        _ => Kind::File(Data { image_pages: inode.size.div_ceil(PAGE), frames: BTreeMap::new() }),
    };
    let node = Rc::new(RefCell::new(Node { ino: ino as u64 + 1, inode, parent, kind }));
    NODES.get()[ino as usize] = Some(node.clone());
    node
}

/// A node not (yet) in the tree.
pub fn new_node(mode: u32, kind: Kind) -> NodeRef {
    *NEXT_INO.get() += 1;
    let nlink = if matches!(kind, Kind::Dir(_)) { 2 } else { 1 };
    let size = if let Kind::Symlink(target) = &kind { target.len() as u64 } else { 0 };
    let inode = Inode { mode, nlink, mtime: crate::time::realtime_ns(), size, ..Inode::default() };
    Rc::new(RefCell::new(Node { ino: *NEXT_INO.get(), inode, parent: Weak::new(), kind }))
}

pub fn is_dir(node: &NodeRef) -> bool {
    matches!(node.borrow().kind, Kind::Dir(_) | Kind::Proc(ProcFile::Fd | ProcFile::Task))
}

impl Node {
    /// A directory's inode and `Dir`.
    fn dir(&mut self) -> Result<(&Inode, &mut Dir)> {
        match self {
            Node { inode, kind: Kind::Dir(dir), .. } => Ok((inode, dir)),
            _ => Err(ENOTDIR),
        }
    }

    /// A directory's names in order, after `after` (`Dir::list`).
    pub fn names<'a>(
        &'a self,
        after: Option<&[u8]>,
    ) -> Result<impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a>> {
        let Kind::Dir(dir) = &self.kind else { return Err(ENOTDIR) };
        Ok(dir.list(&self.inode, after))
    }
}

/// `dir`'s entry `name`: the program's, else the index's, by binary
/// search there, its node made now and kept (none for the names beside
/// it).
pub fn child(dir: &NodeRef, name: &[u8]) -> Result<NodeRef> {
    let mut n = dir.borrow_mut();
    let (inode, d) = n.dir()?;
    if let Some(node) = d.changes.as_ref().and_then(|c| c.added.get(name)) {
        return Ok(node.clone());
    }
    let index: &'static Index = INDEX.get();
    let children = index.children(inode);
    let hinted = children.get(d.hint as usize);
    let at = match hinted.filter(|e| index.order(e, kernook_image::index::key(name), name).is_eq())
    {
        Some(_) => d.hint as usize,
        None => index.search(inode, name).map_err(|_| ENOENT)?,
    };
    if d.is_gone(at) {
        return Err(ENOENT);
    }
    d.hint = at as u32;
    let ino = children[at].ino;
    match &NODES.get()[ino as usize] {
        Some(node) => Ok(node.clone()),
        None => Ok(from_image(ino, Rc::downgrade(dir))),
    }
}

/// Give `node` the name `name` in `dir`, where it is free.
fn name_it(dir: &NodeRef, name: &[u8], node: NodeRef) {
    if is_dir(&node) {
        dir.borrow_mut().inode.nlink += 1;
    }
    let mut n = dir.borrow_mut();
    let (inode, d) = n.dir().unwrap();
    let ino = node.borrow().ino;
    let index = INDEX.get();
    match index.search(inode, name) {
        Ok(at) if index.children(inode)[at].ino as u64 + 1 == ino => {
            // A file unlinked but open, linked again, is in `NODES` again.
            d.set_gone(inode, at, false);
            NODES.get()[ino as usize - 1] = Some(node);
        }
        _ => drop(d.changes.get_or_insert_default().added.insert(name.into(), node)),
    }
}

/// Take away `dir`'s name `name`, which names `node`.
fn unname(dir: &NodeRef, name: &[u8], node: &NodeRef) {
    let mut n = dir.borrow_mut();
    let (inode, d) = n.dir().unwrap();
    if d.changes.get_or_insert_default().added.remove(name).is_none() {
        let at = INDEX.get().search(inode, name).unwrap();
        d.set_gone(inode, at, true);
    }
    drop(n);
    if is_dir(node) {
        dir.borrow_mut().inode.nlink -= 1;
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
        crate::missing!("{}", alloc::string::String::from_utf8_lossy(path));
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
            .or_else(|_| insert(&dir, name, S_IFDIR | mode, Kind::Dir(Dir::default())))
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
    node.borrow_mut().inode.mtime = crate::time::realtime_ns();
}

/// Remove `name` from `dir`: a directory (which must be empty) if
/// `want_dir`, anything else otherwise.
pub fn remove(dir: &NodeRef, name: &[u8], want_dir: bool) -> Result<()> {
    let node = child(dir, name)?;
    match (is_dir(&node), want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        (true, true) if node.borrow().names(None)?.next().is_some() => return Err(ENOTEMPTY),
        _ => {}
    }
    unname(dir, name, &node);
    touch(dir);
    let mut n = node.borrow_mut();
    n.inode.nlink -= 1;
    // A directory has one name, whatever its count says.
    if n.inode.nlink == 0 || matches!(n.kind, Kind::Dir(_)) {
        // The kernel's own nodes, past the image's, aren't there.
        if let Some(slot) = NODES.get().get_mut(n.ino as usize - 1) {
            *slot = None;
        }
    }
    Ok(())
}

/// A new name for `node`.
pub fn link(node: &NodeRef, dir: &NodeRef, name: &[u8]) -> Result<()> {
    if is_dir(node) {
        return Err(EPERM);
    }
    add(dir, name, || node.clone())?;
    node.borrow_mut().inode.nlink += 1;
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
    unname(from, old, &node);
    node.borrow_mut().parent = Rc::downgrade(to);
    name_it(to, new, node);
    touch(from);
    touch(to);
    Ok(())
}

/// The absolute path of a node, from its parents.
pub fn path_of(node: &NodeRef) -> Vec<u8> {
    let parent = parent(node);
    if Rc::ptr_eq(&parent, node) || Rc::ptr_eq(node, &crate::fd::root_dir()) {
        return b"/".to_vec();
    }
    let mut path = path_of(&parent);
    if path.len() > 1 {
        path.push(b'/');
    }
    // Its parent is where it was made or last moved to; its name there may
    // be gone (removed, though open or still linked elsewhere).
    let p = parent.borrow();
    let name = p.names(None).unwrap().find(|&(_, ino, _)| ino == node.borrow().ino);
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
    let text = |name, bytes: &[u8]| {
        let file = insert(&proc, name, S_IFREG | 0o444, Kind::File(Data::default())).unwrap();
        file.borrow_mut().write(0, bytes).unwrap();
    };
    // CPU 0, and of its flags only SSE3's ("pni"), without which Debian's
    // chromium launcher won't start.
    text(b"cpuinfo", b"processor\t: 0\nflags\t\t: pni\n\n");
    // As uname says; LibreOffice's launcher takes /proc for not mounted
    // without it.
    let version =
        [b"Linux version ", crate::RELEASE.as_bytes(), b" ", crate::VERSION.as_bytes(), b"\n"];
    text(b"version", &version.concat());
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
        _ => {
            let tid = name.and_then(|n| n.parse().ok());
            tid.filter(|&tid| crate::proc::is_thread(tid)).ok_or(ENOENT)?;
            Ok(new_node(S_IFDIR | 0o555, Kind::Dir(Dir::default())))
        }
    }
}

/// /proc/self/maps, opened: a file of the address space as it is now.
pub fn proc_maps() -> Result<NodeRef> {
    let maps = crate::mm::maps();
    let node = new_node(S_IFREG | 0o444, Kind::File(Data::default()));
    node.borrow_mut().write(0, &maps)?;
    Ok(node)
}

/// /proc/self/fd's entries: each open fd, as it is read, a link to its
/// file (Chromium's crash reporter lists them).
pub fn proc_fd_entries() -> Dir {
    let link =
        |f: &FileRef| new_node(S_IFLNK | 0o777, Kind::Symlink(fd_link(&f.borrow().node).into()));
    let fds = fd::open_fds().map(|(n, f)| (alloc::format!("{n}").into_bytes().into(), link(f)));
    let added = fds.collect();
    Dir { changes: Some(Box::new(Changes { added, ..Changes::default() })), ..Dir::default() }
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
