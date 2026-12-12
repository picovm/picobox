//! The file system: one in-memory tree that starts as the image (the
//! image's index, which merges its layers, after them past RAM's end)
//! and is filled in lazily. A directory is its names in the index, read
//! in place, under the program's changes to them (`Dir`); a lookup makes
//! only the inode it finds (`child`); a file's data is its pages, a
//! layer's until its first change copies it into RAM's frames (`Pages`). Deleting just removes the name, so
//! the guest writes no whiteouts, and since the tree lives in guest
//! memory, a fork of the VM copies it too.

use crate::frame::{self, PAGE};
use crate::pseudo::{self, Dev, ProcFile};
use crate::{Global, Result, fd};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ops::{Bound, Range};
use kernook_abi::Log;
use kernook_image::index::{Dinode, Index, key};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub type InodeRef = Rc<RefCell<Inode>>;

/// Symlinks one path may pass through, as Linux.
pub const MAX_SYMLINKS: u32 = 40;

pub struct Inode {
    pub ino: u64,
    /// The index's form of it (its `Dinode`), an image inode's copied whole from there:
    /// its mode, ids, and count of names (a directory's: its name, its
    /// ".", and each subdirectory's ".."); its last change (written, truncated, or,
    /// for a directory, a name added or removed; atime and ctime say the
    /// same); a file's first page in the image (`off`, none for a new
    /// file) and its length; a symlink's target's length; a directory's
    /// children in the index (none for a new one), which stay as they are.
    pub dinode: Dinode,
    /// A directory's one parent (exact); a file's, one directory that
    /// names it, for printing its path. Dangling for the
    /// root, whose parent is itself.
    parent: Weak<RefCell<Inode>>,
    /// The index's dentry it was first found by (0, the root's, which no
    /// directory holds: none), its name while that is one of its parent's
    /// and not gone: its path (`path_of`) needs no walk of the parent's
    /// names then.
    dentry: u32,
    pub kind: Kind,
}

// An inode's `Rc` block (its two counts, then the inode) stays in the
// heap's 128-byte class: an inode is made per file looked up.
const _: () = assert!(2 * size_of::<usize>() + size_of::<RefCell<Inode>>() <= 128);

/// A tag of its own: in the niche of `Pages`'s Vec, each match on a kind
/// compared that Vec's capacity (an `rm -rf` of conda's packages +0.43%).
#[repr(u8)]
pub enum Kind {
    File(Pages),
    /// Its target: an image symlink's borrowed from the index, not copied.
    Symlink(Cow<'static, [u8]>),
    Dir(Dir),
    Dev(Dev),
    /// A VMM channel's end (STDIN, STDOUT, or STDERR): fd 0's to 2's (`fd::init`).
    Channel(u32),
    /// A pipe's end.
    Pipe(crate::pipe::Ends),
    /// A socket: an internet one, or a Unix one (a socketpair's end too).
    Socket(crate::socket::SocketRef),
    /// A file of /proc the kernel answers when it is used (/proc/self's for
    /// the process using it).
    Proc(ProcFile),
    /// eventfd: a counter (poll.rs).
    EventFd(crate::poll::EventFd),
    Epoll(crate::poll::Epoll),
    /// A named pipe (mknod, mkfifo): opening it gives an end of its pipe.
    Fifo(crate::pipe::PipeRef),
}

/// A directory: its children in the index (its inode's dinode's, sorted by
/// name, read in place; their inodes, once made, are `INODES`'), and the
/// program's changes, made when first needed, so that an inode stays in a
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
    /// The names it added, each with its key (`index::key`), ordered as
    /// the index's dentries are: an image name here is gone from the
    /// image's, and names another inode.
    added: BTreeMap<(u64, Box<[u8]>), InodeRef>,
}

/// A name and its key, owned or borrowed: what the added names are
/// ordered and looked up by, so a lookup copies no name. The key is
/// compared first, so names of up to eight bytes never compare their
/// bytes (a memcmp call per compare had been most of the cost of looking
/// up or adding a name: the measurements).
trait Named {
    fn parts(&self) -> (u64, &[u8]);
}

impl<B: AsRef<[u8]>> Named for (u64, B) {
    fn parts(&self) -> (u64, &[u8]) {
        (self.0, self.1.as_ref())
    }
}

/// The tuple's own order, as `Borrow` requires, and the names' (the
/// index's): names hold no zero byte, so two of up to eight bytes with
/// one key are the same.
impl Ord for dyn Named + '_ {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        let ((a, x), (b, y)) = (self.parts(), other.parts());
        let order = a.cmp(&b);
        if order.is_ne() || x.len().max(y.len()) <= 8 { order } else { x.cmp(y) }
    }
}

impl PartialOrd for dyn Named + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for dyn Named + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for dyn Named + '_ {}

impl<'a> core::borrow::Borrow<dyn Named + 'a> for (u64, Box<[u8]>) {
    fn borrow(&self) -> &(dyn Named + 'a) {
        self
    }
}

impl Dir {
    /// A directory whose added names are `names` (/proc/self/fd as it is
    /// read; boot's /dev and /proc, beside the image's).
    pub fn of(names: impl Iterator<Item = (Box<[u8]>, InodeRef)>) -> Dir {
        let added = names.map(|(name, inode)| ((key(&name), name), inode)).collect();
        Dir { changes: Some(Box::new(Changes { added, ..Changes::default() })), ..Dir::default() }
    }

    fn is_gone(&self, at: usize) -> bool {
        self.changes.as_ref().is_some_and(|c| c.gone.get(at).copied().unwrap_or(false))
    }

    /// Mark the image's name `at` among `dinode`'s children removed, or
    /// there again.
    fn set_gone(&mut self, dinode: &Dinode, at: usize, gone: bool) {
        let changes = self.changes.get_or_insert_default();
        changes.gone.resize(dinode.children(), false);
        changes.gone[at] = gone;
    }

    /// Its names in order, after `after` (`dinode` is its inode's): each
    /// one's name, inode, and type, mode's `S_IFMT` bits (an image name's
    /// from its dentry, making no inode).
    pub fn list<'a>(
        &'a self,
        dinode: &Dinode,
        after: Option<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a> {
        let index: &'static Index = INDEX.get();
        let image = index.children(dinode);
        let skip =
            after.map_or(0, |name| index.search(dinode, name).map_or_else(|at| at, |at| at + 1));
        let mut image = (skip..image.len())
            .filter(move |&i| !self.is_gone(i))
            .map(move |i| (i, &image[i]))
            .peekable();
        let after = after.map(|name| (key(name), name));
        let after = after.as_ref().map_or(Bound::Unbounded, |a| Bound::Excluded(a as &dyn Named));
        let added =
            self.changes.as_ref().map(|c| c.added.range::<dyn Named, _>((after, Bound::Unbounded)));
        let mut added = added.into_iter().flatten().peekable();
        core::iter::from_fn(move || {
            let from_image = match (image.peek(), added.peek()) {
                (None, None) => return None,
                (Some((_, e)), Some(((key, name), _))) => index.order(e, *key, name).is_lt(),
                (from_image, _) => from_image.is_some(),
            };
            if !from_image {
                let ((_, name), inode) = added.next().unwrap();
                let n = inode.borrow();
                return Some((&name[..], n.ino, n.dinode.mode & S_IFMT));
            }
            let (_, e) = image.next().unwrap();
            Some((index.name(e), e.ino as u64 + 1, e.ty))
        })
    }
}

/// A regular file's contents, in frames, which mappings of the file map
/// too: a file from the image is its pages there (its own, as conversion
/// page-aligns every file), never written (I1: `docs/files.md`), until its
/// first change copies it into frames from RAM, a new file's from the
/// start: one or the other, never both. Its frames are freed when it is
/// deleted (shared anonymous memory's when its last mapping goes), its
/// image pages never. A page's bytes past the end are zeros; a page it has
/// none of reads as zeros. Where its pages in the image start, and its
/// length, are its inode's dinode's (`off`, `size`): the inode's methods below
/// read and write it.
#[derive(Default)]
pub struct Pages {
    /// How many of its pages in the image are its: all a lower file's
    /// (then it has no frames), none once it is copied, or a new file's.
    image_pages: u64,
    /// Each page's frame, 0 for none (frame 0 is the boot page tables').
    frames: Vec<u64>,
}

/// A regular file's methods: each panics on any other inode.
impl Inode {
    fn data(&self) -> &Pages {
        let Kind::File(data) = &self.kind else { unreachable!("not a file") };
        data
    }

    fn data_mut(&mut self) -> &mut Pages {
        let Kind::File(data) = &mut self.kind else { unreachable!("not a file") };
        data
    }

    /// Its page `index` in the image, which it has.
    fn image_page(&self, index: u64) -> u64 {
        frame::ram() + (self.dinode.off as u64 + index) * PAGE
    }

    /// Copy what is at `off` into `out`, up to the end; how much.
    pub fn read(&self, off: u64, out: &mut [u8]) -> usize {
        read_pages(self.dinode.size, off, out, |index| self.page(index))
    }

    /// Its frames, a lower file's first made: its first `len` bytes (all,
    /// if it is shorter) copied from the image whole, on its first change
    /// (a write, a truncate, a write to a shared mapping). None, still
    /// lower, if RAM can't hold them.
    fn copy_up(&mut self, len: u64) -> Option<&mut Vec<u64>> {
        let image_pages = self.data().image_pages;
        if image_pages > 0 {
            let pages = image_pages.min(len.div_ceil(PAGE));
            if frame::free_bytes() < pages * PAGE {
                return None;
            }
            let copy = |index| {
                let frame = frame::alloc_to_overwrite();
                frame::bytes(frame).copy_from_slice(frame::bytes(self.image_page(index)));
                frame
            };
            *self.data_mut() = Pages { image_pages: 0, frames: (0..pages).map(copy).collect() };
        }
        Some(&mut self.data_mut().frames)
    }

    /// Cut or grow it to `len` (ENOSPC if what a lower file keeps doesn't
    /// fit in RAM).
    pub fn truncate(&mut self, len: u64) -> Result<()> {
        let frames = self.copy_up(len).ok_or(ENOSPC)?;
        if let Some(&frame) = frames.get((len / PAGE) as usize).filter(|&&f| f != 0) {
            frame::bytes(frame)[(len % PAGE) as usize..].fill(0);
        }
        // A frame past the end that a mapping still maps stays, zeroed, so
        // that the mapping goes on seeing the file if it grows again.
        for frame in frames.iter_mut().skip(len.div_ceil(PAGE) as usize).filter(|f| **f != 0) {
            if frame::held_elsewhere(*frame) {
                frame::bytes(*frame).fill(0);
            } else {
                frame::put(core::mem::take(frame));
            }
        }
        self.dinode.size = len;
        self.dinode.mtime = crate::time::realtime_ns();
        Ok(())
    }

    /// Page `index`, made (zeroed) if the file has none, a lower file
    /// copied up first; None if RAM is all used, so that a write is ENOSPC
    /// where a program's page ends the run (no RAM is kept back for the
    /// steps after it: no task has needed one).
    pub fn page_for_write(&mut self, index: u64) -> Option<u64> {
        let frames = self.copy_up(self.dinode.size)?;
        let index = index as usize;
        // The map's slots up to the page are heap, whose growth past RAM
        // ends the run: a write far past the data (a sparse file) is ENOSPC
        // instead, as a full tmpfs's, if growing them (old and new at once,
        // at most three times the slots) could take what is free.
        if index >= frames.capacity() && (index as u64 + 1) * 24 > frame::free_bytes() {
            crate::missing!("a sparse file's page map past free RAM (ENOSPC)");
            return None;
        }
        frames.resize(frames.len().max(index + 1), 0);
        if frames[index] == 0 {
            frames[index] = (frame::free_bytes() > 0).then(frame::alloc)?;
        }
        Some(frames[index])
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
            false => data.frames.get(index as usize).copied().filter(|&f| f != 0),
        }
    }
}

/// `Inode::read` into the program's memory: the inode is borrowed to find
/// each page, not while copying it, as `out` may be a page of a mapping of
/// this same file not touched yet, whose fault borrows it (`mm::page_fault`;
/// in the closure, the borrow ends before the copy).
pub fn read(inode: &InodeRef, off: u64, out: &mut [u8]) -> usize {
    let size = inode.borrow().dinode.size;
    read_pages(size, off, out, |index| inode.borrow().page(index))
}

/// What is at `off` in a file of `size` bytes into `out`, from its pages as
/// `page` finds them: how much.
fn read_pages(size: u64, off: u64, out: &mut [u8], page: impl Fn(u64) -> Option<u64>) -> usize {
    let n = size.saturating_sub(off).min(out.len() as u64) as usize;
    for (index, in_page, part) in pieces(off, n) {
        let out = &mut out[part];
        match page(index) {
            Some(frame) => out.copy_from_slice(&frame::bytes(frame)[in_page..][..out.len()]),
            None => out.fill(0),
        }
    }
    n
}

/// Write `bytes` at `off` in `inode`, growing it: how much went in before
/// RAM was full (ENOSPC if nothing did). The inode is borrowed to find (or
/// make) each page, not while copying, as `read`'s: the bytes may be the
/// program's, in a mapping of this same file.
pub fn write(inode: &InodeRef, off: u64, bytes: &[u8]) -> Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let mut done = 0;
    for (index, in_page, part) in pieces(off, bytes.len()) {
        let Some(frame) = inode.borrow_mut().page_for_write(index) else { break };
        frame::bytes(frame)[in_page..][..part.len()].copy_from_slice(&bytes[part.clone()]);
        done = part.end;
    }
    if done == 0 {
        return Err(ENOSPC);
    }
    let dinode = &mut inode.borrow_mut().dinode;
    dinode.size = dinode.size.max(off + done as u64);
    dinode.mtime = crate::time::realtime_ns();
    Ok(done)
}

impl Drop for Inode {
    fn drop(&mut self) {
        // A lower file's pages stay the image's.
        if let Kind::File(data) = &self.kind {
            data.frames.iter().copied().filter(|&f| f != 0).for_each(frame::put);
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

/// The image's index, where the boot block says.
static INDEX: Global<Index<'static>> = Global::new(Index::EMPTY);
static ROOT: Global<Option<InodeRef>> = Global::new(None);
static NEXT_INO: Global<u64> = Global::new(0);
/// The inodes made of the image's dinodes, by their place in the index, each
/// kept while it has a name: a name not looked up yet holds no inode, and
/// an inode made again would be a second copy of the file. A hard link's
/// names are one dinode, so they find one inode. Off the heap, in memory
/// the host zeroed (`frame::init`): a slot reads `None` (zero) until
/// written, and a page of slots never written is never backed.
static INODES: Global<&mut [Option<InodeRef>]> = Global::new(&mut []);
const _: () = assert!(size_of::<Option<InodeRef>>() == kernook_abi::INODE_SLOT_BYTES as usize);

pub fn tree_root() -> InodeRef {
    ROOT.get().clone().unwrap()
}

/// The tree of the image's `index`, `inodes` its inodes' table, all `None`.
pub fn init(index: Index<'static>, inodes: &'static mut [Option<InodeRef>]) {
    *INDEX.get() = index;
    // The index's dinodes are inodes 1 on (`from_image`); then the kernel's.
    *NEXT_INO.get() = index.inodes.len() as u64;
    *INODES.get() = inodes;
    *ROOT.get() = Some(from_image(index.dentries[0].ino, 0, Weak::new()));
}

/// Where a symlink points.
#[inline]
pub fn link_target(inode: &InodeRef) -> Option<Vec<u8>> {
    match &inode.borrow().kind {
        Kind::Symlink(t) => Some(t.to_vec()),
        Kind::Proc(ProcFile::Exe) => Some(crate::mm::exe()),
        _ => None,
    }
}

/// An inode made of the index's dinode `ino`, found by `dentry`, kept in `INODES`.
fn from_image(ino: u32, dentry: u32, parent: Weak<RefCell<Inode>>) -> InodeRef {
    let index = *INDEX.get();
    let dinode = index.inodes[ino as usize];
    let kind = match dinode.mode & S_IFMT {
        S_IFDIR => Kind::Dir(Dir::default()),
        S_IFLNK => Kind::Symlink(index.target(&dinode).into()),
        S_IFCHR => Kind::Dev(Dev::numbered(dinode.off)),
        _ => Kind::File(Pages { image_pages: dinode.size.div_ceil(PAGE), frames: Vec::new() }),
    };
    let inode = Rc::new(RefCell::new(Inode { ino: ino as u64 + 1, dinode, parent, dentry, kind }));
    INODES.get()[ino as usize] = Some(inode.clone());
    inode
}

/// An inode not (yet) in the tree.
pub fn new_inode(mode: u32, kind: Kind) -> InodeRef {
    *NEXT_INO.get() += 1;
    let nlink = if matches!(kind, Kind::Dir(_)) { 2 } else { 1 };
    let size = if let Kind::Symlink(target) = &kind { target.len() as u64 } else { 0 };
    let dinode =
        Dinode { mode, nlink, mtime: crate::time::realtime_ns(), size, ..Dinode::default() };
    let ino = *NEXT_INO.get();
    Rc::new(RefCell::new(Inode { ino, dinode, parent: Weak::new(), dentry: 0, kind }))
}

pub fn is_dir(inode: &InodeRef) -> bool {
    matches!(
        inode.borrow().kind,
        Kind::Dir(_) | Kind::Proc(ProcFile::Fd | ProcFile::Task | ProcFile::Pid(_))
    )
}

impl Inode {
    /// A directory's inode and `Dir`.
    fn dir(&mut self) -> Result<(&Dinode, &mut Dir)> {
        match self {
            Inode { dinode, kind: Kind::Dir(dir), .. } => Ok((dinode, dir)),
            _ => Err(ENOTDIR),
        }
    }

    /// A directory's names in order, after `after` (`Dir::list`).
    pub fn names<'a>(
        &'a self,
        after: Option<&[u8]>,
    ) -> Result<impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a>> {
        let Kind::Dir(dir) = &self.kind else { return Err(ENOTDIR) };
        Ok(dir.list(&self.dinode, after))
    }
}

/// `dir`'s entry `name`: the program's, else the index's, by binary
/// search there, its inode made now and kept (none for the names beside
/// it).
pub fn child(dir: &InodeRef, name: &[u8]) -> Result<InodeRef> {
    let mut n = dir.borrow_mut();
    let (dinode, d) = n.dir()?;
    let key = key(name);
    if let Some(inode) = d.changes.as_ref().and_then(|c| c.added.get(&(key, name) as &dyn Named)) {
        return Ok(inode.clone());
    }
    let index: &'static Index = INDEX.get();
    let children = index.children(dinode);
    let hinted = children.get(d.hint as usize);
    let at = match hinted.filter(|e| index.order(e, key, name).is_eq()) {
        Some(_) => d.hint as usize,
        None => index.search(dinode, name).map_err(|_| ENOENT)?,
    };
    if d.is_gone(at) {
        return Err(ENOENT);
    }
    d.hint = at as u32;
    let ino = children[at].ino;
    match &INODES.get()[ino as usize] {
        Some(inode) => Ok(inode.clone()),
        None => Ok(from_image(ino, dinode.off + at as u32, Rc::downgrade(dir))),
    }
}

/// Give `inode` the name `name` in `dir`, where it is free: `dir` its
/// parent now (a file's: the directory that last named it), its count of
/// names one more for a directory's "..", its time now.
fn name_it(dir: &InodeRef, name: &[u8], inode: InodeRef) {
    inode.borrow_mut().parent = Rc::downgrade(dir);
    if is_dir(&inode) {
        dir.borrow_mut().dinode.nlink += 1;
    }
    touch(dir);
    let mut n = dir.borrow_mut();
    let (dinode, d) = n.dir().unwrap();
    let ino = inode.borrow().ino;
    let index = INDEX.get();
    match index.search(dinode, name) {
        // Its own image name (renamed away and back): there again, its
        // inode still in `INODES`, as an inode with no names left isn't linked.
        Ok(at) if index.children(dinode)[at].ino as u64 + 1 == ino => d.set_gone(dinode, at, false),
        _ => drop(d.changes.get_or_insert_default().added.insert((key(name), name.into()), inode)),
    }
}

/// Take away `dir`'s name `name`, which names `inode`: its time now.
fn unname(dir: &InodeRef, name: &[u8], inode: &InodeRef) {
    touch(dir);
    let mut n = dir.borrow_mut();
    let (dinode, d) = n.dir().unwrap();
    if d.changes.get_or_insert_default().added.remove(&(key(name), name) as &dyn Named).is_none() {
        let at = INDEX.get().search(dinode, name).unwrap();
        d.set_gone(dinode, at, true);
    }
    drop(n);
    if is_dir(inode) {
        dir.borrow_mut().dinode.nlink -= 1;
    }
}

/// Whether `inode` has a name in the tree: a parent, or it is the root.
pub fn has_name(inode: &InodeRef) -> bool {
    inode.borrow().parent.upgrade().is_some() || Rc::ptr_eq(inode, &tree_root())
}

pub fn parent(inode: &InodeRef) -> InodeRef {
    inode.borrow().parent.upgrade().unwrap_or_else(|| inode.clone())
}

/// Resolve a path argument relative to `dirfd`.
pub fn lookup(dirfd: u64, path: &[u8], follow: bool) -> Result<InodeRef> {
    if path.is_empty() {
        return Err(ENOENT);
    }
    let found = resolve(&start_dir(dirfd)?, path, follow);
    // The log asked first: ENOENT is the commonest answer (PATH, imports).
    let logged = || [&b"/proc/"[..], b"/sys/", b"/dev/"].iter().any(|dir| path.starts_with(dir));
    if *crate::vmm::LOG_LEVEL.get() != Log::Off && matches!(found, Err(ENOENT)) && logged() {
        crate::missing!("{}", alloc::string::String::from_utf8_lossy(path));
    }
    found
}

/// The directory a path argument starts from: `dirfd`'s, or the cwd.
pub fn start_dir(dirfd: u64) -> Result<InodeRef> {
    if dirfd as i32 == AT_FDCWD {
        Ok(fd::cwd())
    } else {
        Ok(fd::get(dirfd)?.borrow().inode.clone())
    }
}

/// Resolve `path` from `start`, following symlinks, and the last component
/// too if `follow`.
pub fn resolve(start: &InodeRef, path: &[u8], follow: bool) -> Result<InodeRef> {
    resolve_depth(start, path, follow, 0)
}

fn resolve_depth(start: &InodeRef, path: &[u8], follow: bool, depth: u32) -> Result<InodeRef> {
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
            _ if matches!(cur.borrow().kind, Kind::Proc(_)) => pseudo::proc_child(&cur, name)?,
            _ => {
                let next = match child(&cur, name) {
                    Err(ENOENT) if let Some(at) = pseudo::proc_which(cur.borrow().ino) => {
                        pseudo::lookup_proc(at, name)?
                    }
                    found => found?,
                };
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
pub fn resolve_parent<'a>(start: &InodeRef, path: &'a [u8]) -> Result<(InodeRef, &'a [u8])> {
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
pub fn mkdir_p(path: &[u8], mode: u32) -> InodeRef {
    let mut dir = tree_root();
    for name in path.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
        dir = resolve(&dir, name, true)
            .or_else(|_| create(&dir, name, S_IFDIR | mode, Kind::Dir(Dir::default())))
            .unwrap();
    }
    dir
}

pub fn create(dir: &InodeRef, name: &[u8], mode: u32, kind: Kind) -> Result<InodeRef> {
    // Checked first: a new inode takes an inode number and reads the clock.
    check_absent(dir, name)?;
    let inode = new_inode(mode, kind);
    name_it(dir, name, inode.clone());
    Ok(inode)
}

/// Name each of `inodes` in `dir`, a directory with no changes yet,
/// skipping a name the image has there (its file stays): boot's /proc's
/// (`pseudo::init_proc`), their map of added names built at once, where
/// `create` looked each name up before and after and read the clock twice.
pub fn name_all(dir: &InodeRef, inodes: impl IntoIterator<Item = (&'static [u8], InodeRef)>) {
    let (mut d, index, mut subdirs) = (dir.borrow_mut(), INDEX.get(), 0);
    let fresh = inodes.into_iter().filter(|(name, _)| index.search(&d.dinode, name).is_err());
    d.kind = Kind::Dir(Dir::of(fresh.map(|(name, inode)| {
        subdirs += is_dir(&inode) as u32;
        inode.borrow_mut().parent = Rc::downgrade(dir);
        (name.into(), inode)
    })));
    d.dinode.nlink += subdirs;
}

/// Whether `name` is free in `dir`.
fn check_absent(dir: &InodeRef, name: &[u8]) -> Result<()> {
    match child(dir, name) {
        Ok(_) => Err(EEXIST),
        Err(ENOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn touch(inode: &InodeRef) {
    inode.borrow_mut().dinode.mtime = crate::time::realtime_ns();
}

/// Remove `name` from `dir`: a directory (which must be empty) if
/// `want_dir`, anything else otherwise.
pub fn remove(dir: &InodeRef, name: &[u8], want_dir: bool) -> Result<()> {
    let inode = child(dir, name)?;
    match (is_dir(&inode), want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        (true, true) if inode.borrow().names(None)?.next().is_some() => return Err(ENOTEMPTY),
        _ => {}
    }
    unname(dir, name, &inode);
    let mut n = inode.borrow_mut();
    n.dinode.nlink -= 1;
    // A directory has one name, whatever its count says.
    if n.dinode.nlink == 0 || matches!(n.kind, Kind::Dir(_)) {
        // The kernel's own inodes, past the image's, aren't there.
        if let Some(slot) = INODES.get().get_mut(n.ino as usize - 1) {
            *slot = None;
        }
    }
    Ok(())
}

/// A new name for `inode`.
pub fn link(inode: &InodeRef, dir: &InodeRef, name: &[u8]) -> Result<()> {
    if is_dir(inode) {
        return Err(EPERM);
    }
    // One whose names are all gone, though open, stays gone, as on Linux
    // (no O_TMPFILE here).
    if inode.borrow().dinode.nlink == 0 {
        return Err(ENOENT);
    }
    check_absent(dir, name)?;
    name_it(dir, name, inode.clone());
    inode.borrow_mut().dinode.nlink += 1;
    Ok(())
}

/// Whether `inode` is `dir` or one of its parents: a directory can't move
/// there, under itself (EINVAL, as on Linux; the tree would get a cycle).
fn under(dir: &InodeRef, inode: &InodeRef) -> bool {
    let mut d = dir.clone();
    while !Rc::ptr_eq(&d, inode) {
        let p = parent(&d);
        if Rc::ptr_eq(&p, &d) {
            return false; // the root
        }
        d = p;
    }
    true
}

pub fn rename(from: &InodeRef, old: &[u8], to: &InodeRef, new: &[u8]) -> Result<()> {
    let inode = child(from, old)?;
    if is_dir(&inode) && under(to, &inode) {
        return Err(EINVAL);
    }
    match child(to, new) {
        Ok(existing) if Rc::ptr_eq(&existing, &inode) => return Ok(()),
        Ok(_) => remove(to, new, is_dir(&inode))?,
        Err(ENOENT) => {}
        Err(e) => return Err(e),
    }
    unname(from, old, &inode);
    name_it(to, new, inode);
    Ok(())
}

/// The absolute path of an inode, from its parents.
pub fn path_of(inode: &InodeRef) -> Vec<u8> {
    let parent = parent(inode);
    if Rc::ptr_eq(&parent, inode) || Rc::ptr_eq(inode, &crate::fd::root_dir()) {
        return b"/".to_vec();
    }
    let mut path = path_of(&parent);
    if path.len() > 1 {
        path.push(b'/');
    }
    // Its parent is where it was made or last moved to; its name there may
    // be gone (removed, though open or still linked elsewhere).
    let (p, n) = (parent.borrow(), inode.borrow());
    let Kind::Dir(d) = &p.kind else { unreachable!() };
    let (index, at) = (INDEX.get(), n.dentry.wrapping_sub(p.dinode.off) as usize);
    let found = index.children(&p.dinode).get(at).filter(|_| !d.is_gone(at));
    // Named here since, or that name gone: another name here for it.
    let walk = || p.names(None).unwrap().find(|&(_, ino, _)| ino == n.ino).map(|(name, ..)| name);
    path.extend_from_slice(found.map(|e| index.name(e)).or_else(walk).unwrap_or(b"(deleted)"));
    path
}
