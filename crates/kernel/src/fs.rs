//! The file system: one in-memory tree that starts as the image (mapped
//! read-only at IMAGE) and is filled in lazily. A directory's entries are
//! read from the image on first use; a file's data points into the image
//! until its first write copies it. Deleting just removes the node, so
//! there are no whiteouts, and since the tree lives in guest memory, a
//! fork of the VM copies it too.

pub mod fd;
pub mod file;
pub mod pipe;
pub mod poll;

use crate::time::SEC;
use crate::{Global, Result};
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::{RefCell, RefMut};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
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
    /// The frames shared mappings of the file map, by offset: one copy of
    /// each page, which all of them see (see mm.rs).
    pub shared_frames: BTreeMap<u64, u64>,
}

pub enum Kind {
    File(Data),
    Symlink(Data),
    /// `unread`: the image entry whose children are not in `entries` yet.
    Dir {
        entries: BTreeMap<Vec<u8>, NodeRef>,
        unread: Option<u32>,
    },
    Dev(Dev),
    /// A pipe's end, or a socketpair's.
    Pipe(pipe::Stream),
    /// A socket: an internet one, or a Unix one not of a socketpair.
    Socket(crate::net::SocketRef),
    /// /proc/self/exe: a symlink to the running program's file.
    SelfExe,
    /// /proc/self/maps: opened, a file made then from the address space.
    SelfMaps,
    /// /proc/self/fd: each name N is fd N's file (bash's <(...) hands a
    /// pipe on as /dev/fd/N, a link here).
    SelfFd,
    /// /proc/self/task: only its link count, 2 and one per thread, which
    /// Chrome's sandbox reads to check a process is single-threaded.
    SelfTask,
    /// eventfd: a counter, which a read takes whole.
    EventFd(u64),
    Epoll(crate::poll::Epoll),
    /// A named pipe (mknod, mkfifo): opening it gives an end of its pipe.
    Fifo(pipe::PipeRef),
}

pub enum Data {
    Image(&'static [u8]),
    Owned(Vec<u8>),
}

impl Data {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Data::Image(b) => b,
            Data::Owned(v) => v,
        }
    }

    /// Its bytes, owned (an image file's copied), with room for `len`:
    /// ENOSPC if the kernel heap can't take them and keep the kernel's
    /// reserve, as a full tmpfs answers. It doubles while RAM allows, then
    /// grows by what is asked.
    pub fn grow(&mut self, len: usize) -> Result<&mut Vec<u8>> {
        crate::frame::for_files(|| -> Result<()> {
            if let Data::Image(b) = *self {
                let mut v = Vec::new();
                v.try_reserve_exact(len.max(b.len())).map_err(|_| ENOSPC)?;
                v.extend_from_slice(b);
                *self = Data::Owned(v);
            }
            let Data::Owned(v) = self else { unreachable!() };
            if len > v.capacity() {
                let ok =
                    v.try_reserve(len - v.len()).or_else(|_| v.try_reserve_exact(len - v.len()));
                ok.map_err(|_| ENOSPC)?;
            }
            Ok(())
        })?;
        Ok(self.make_owned())
    }

    /// For writing: copies image data on first use.
    pub fn make_owned(&mut self) -> &mut Vec<u8> {
        if let Data::Image(b) = self {
            *self = Data::Owned(b.to_vec());
        }
        match self {
            Data::Owned(v) => v,
            Data::Image(_) => unreachable!(),
        }
    }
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

pub fn image() -> Image<'static> {
    let len = crate::boot().image_len as usize;
    let bytes = unsafe { core::slice::from_raw_parts(crate::phys(worldline_abi::IMAGE), len) };
    Image::new(bytes).expect("bad image")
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
    let me = mkdir_p(b"/proc/self", 0o555);
    insert(&me, b"exe", S_IFLNK | 0o777, Kind::SelfExe).unwrap();
    insert(&me, b"maps", S_IFREG | 0o444, Kind::SelfMaps).unwrap();
    insert(&me, b"fd", S_IFDIR | 0o500, Kind::SelfFd).unwrap();
    insert(&me, b"task", S_IFDIR | 0o555, Kind::SelfTask).unwrap();
    for (name, to) in [
        (&b"fd"[..], &b"/proc/self/fd"[..]),
        (b"stdin", b"/proc/self/fd/0"),
        (b"stdout", b"/proc/self/fd/1"),
        (b"stderr", b"/proc/self/fd/2"),
    ] {
        let _ = insert(&dev_dir, name, S_IFLNK | 0o777, Kind::Symlink(Data::Owned(to.to_vec())));
    }
}

/// Where a symlink points.
pub fn link_target(node: &NodeRef) -> Option<Vec<u8>> {
    match &node.borrow().kind {
        Kind::Symlink(t) => Some(t.bytes().to_vec()),
        Kind::SelfExe => Some(crate::mm::exe()),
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
        S_IFLNK => Kind::Symlink(Data::Image(img.data(&e))),
        _ => Kind::File(Data::Image(img.data(&e))),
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
        shared_frames: BTreeMap::new(),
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
        mtime: crate::time::wall_ns(),
        parent: Weak::new(),
        kind,
        shared_frames: BTreeMap::new(),
    }))
}

pub fn is_dir(node: &NodeRef) -> bool {
    matches!(node.borrow().kind, Kind::Dir { .. } | Kind::SelfFd | Kind::SelfTask)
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
    if matches!(found, Err(ENOENT)) && (path.starts_with(b"/proc/") || path.starts_with(b"/sys/")) {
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
    let mut cur = if path.starts_with(b"/") { root() } else { start.clone() };
    let mut parts = path.split(|&b| b == b'/').filter(|c| !c.is_empty()).peekable();
    while let Some(name) = parts.next() {
        let last = parts.peek().is_none();
        if !is_dir(&cur) {
            return Err(ENOTDIR);
        }
        cur = match name {
            b"." => cur,
            b".." if Rc::ptr_eq(&cur, &root()) => cur,
            b".." => parent(&cur),
            _ if matches!(cur.borrow().kind, Kind::SelfFd) => {
                let fd = core::str::from_utf8(name).ok().and_then(|n| n.parse().ok());
                let file = fd.and_then(|fd| fd::get(fd).ok()).ok_or(ENOENT)?;
                file.borrow().node.clone()
            }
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

/// Put a file with `data` at `dir`/`name`, in place of what was there, as
/// Docker does with /etc/resolv.conf; `dir` is created if missing.
pub fn replace_file(dir: &[u8], name: &[u8], data: &[u8]) {
    let d = mkdir_p(dir, 0o755);
    entries(&d).unwrap().remove(name);
    let file = Kind::File(Data::Owned(data.to_vec()));
    insert(&d, name, S_IFREG | 0o644, file).unwrap();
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
    node.borrow_mut().mtime = crate::time::wall_ns();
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
    loop {
        if Rc::ptr_eq(&d, node) {
            return true;
        }
        let p = parent(&d);
        if Rc::ptr_eq(&p, &d) {
            return false; // the root
        }
        d = p;
    }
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
    if Rc::ptr_eq(&parent, dir) || Rc::ptr_eq(dir, &root()) {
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

/// Counted from the image while the directory is unread, so that stat
/// doesn't create nodes for its entries.
fn subdirs(dir: &NodeRef) -> usize {
    match &dir.borrow().kind {
        Kind::Dir { unread: Some(i), .. } => {
            let img = image();
            img.children(&img.entry(*i)).filter(Entry::is_dir).count()
        }
        Kind::Dir { entries, .. } => entries.values().filter(|c| is_dir(c)).count(),
        _ => 0,
    }
}

pub fn stat(node: &NodeRef) -> stat {
    let mut st: stat = unsafe { core::mem::zeroed() };
    let n = node.borrow();
    st.st_dev = 1;
    st.st_ino = n.ino;
    st.st_nlink = n.nlink as _;
    st.st_mode = n.mode as _;
    st.st_uid = n.uid as _;
    st.st_gid = n.gid as _;
    st.st_blksize = 4096;
    let secs = n.mtime.div_euclid(SEC as i64);
    let nsec = n.mtime.rem_euclid(SEC as i64);
    (st.st_atime, st.st_mtime, st.st_ctime) = (secs as _, secs as _, secs as _);
    (st.st_atime_nsec, st.st_mtime_nsec, st.st_ctime_nsec) = (nsec as _, nsec as _, nsec as _);
    match &n.kind {
        Kind::File(d) | Kind::Symlink(d) => st.st_size = d.bytes().len() as _,
        Kind::Dir { .. } => {
            st.st_size = 4096;
            // Not `n.nlink`: its name, its ".", and each subdirectory's "..".
            st.st_nlink = 2 + subdirs(node) as u64;
        }
        Kind::SelfTask => st.st_nlink = 2 + crate::proc::threads() as u64,
        _ => {}
    }
    // Blocks of 512 bytes, as allocated in 4 KiB ones (a short symlink's
    // target is kept in its inode): ls -l's total counts them.
    if st.st_mode & S_IFMT != S_IFLNK {
        st.st_blocks = (st.st_size + 4095) / 4096 * 8;
    }
    st
}
