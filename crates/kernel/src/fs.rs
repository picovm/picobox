//! The file system: one in-memory tree that starts as the image (the
//! image's metadata, which merges its layers, after them past RAM's end)
//! and is filled in lazily. A directory is its names in the metadata, read
//! in place, under the program's changes to them (`Dir`); a lookup finds
//! one name (`lookup_one`), and a call makes the inode only if it wants it
//! (`Found`); a file's data is its pages, a
//! layer's until its first change copies it into RAM's frames (`Pages`). Deleting just removes the name, so
//! the guest writes no whiteouts, and since the tree lives in guest
//! memory, a fork of the VM copies it too.

use crate::frame::{self, PAGE};
use crate::pseudo::{self, ProcFile};
use crate::{Global, Result, fd};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::{RefCell, RefMut};
use core::mem::ManuallyDrop;
use core::ops::{Bound, Range};
use kernook_image::meta::{Dinode, Meta, Perm, key};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub type InodeRef = Rc<RefCell<Inode>>;
/// An image inode's place in `INODES`: the inode made of it, if one lives.
pub type Slot = Option<core::ptr::NonNull<RefCell<Inode>>>;

/// Symlinks one path may pass through, as Linux.
const MAX_SYMLINKS: u32 = 40;

pub struct Inode {
    pub ino: u64,
    /// The metadata's form of it (its `Dinode`), an image inode's copied whole from there:
    /// its mode and ids (by their place in `PERMS`), its count of names (a directory's: its name, its
    /// ".", and each subdirectory's ".."); its last change (written, truncated, or,
    /// for a directory, a name added or removed; atime and ctime say the
    /// same); a file's first page in the image (`off`, none for a new
    /// file) and its length; a symlink's target's length; a directory's
    /// children in the metadata (none for a new one), which stay as they are.
    pub dinode: Dinode,
    /// Where its name is (`Place`).
    place: Place,
    /// Whether its slot in `INODES` holds a count of it too, so that it
    /// lives on: an image inode once changed (`keep`), a directory's names
    /// or time too, until its last name goes.
    kept: bool,
    pub kind: Kind,
}

// An inode's `Rc` block (its two counts, then the inode) stays in the
// heap's 128-byte class: an inode is made per file looked up.
const _: () = assert!(2 * size_of::<usize>() + size_of::<RefCell<Inode>>() <= 128);

pub enum Kind {
    File(Pages),
    /// Its target: an image symlink's borrowed from the metadata, not copied.
    Symlink(Cow<'static, [u8]>),
    Dir(Dir),
    /// A device: its number is its record's `off` (`pseudo::dev_read`).
    Dev,
    /// A file of /proc the kernel answers when it is used (/proc/self's for
    /// the process using it).
    Proc(ProcFile),
    /// A named pipe (mknod, mkfifo): opening it gives an end of its pipe.
    Fifo(crate::pipe::PipeRef),
    /// /dev/pts/N: opening it gives its terminal end.
    Terminal(alloc::rc::Weak<RefCell<crate::pty::Pty>>),
    /// A Unix socket's name (bind's): connects find the socket through it,
    /// wherever the name goes (renamed, linked); a closed one's is dead.
    Socket(alloc::rc::Weak<RefCell<crate::socket::Socket>>),
    /// /proc/self/fd/N followed, N's file an object (`file::Target`), which
    /// has no inode: one made for the walk, which ends at an inode
    /// (`object_inode`).
    Object(crate::file::FileRef),
}

/// A directory: its children in the metadata (its inode's dinode's, sorted by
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
    /// The names it added, each with its key (`meta::key`), ordered as
    /// the metadata's dentries are: an image name here is gone from the
    /// image's, and names another inode.
    added: BTreeMap<(u64, Box<[u8]>), InodeRef>,
}

impl Changes {
    fn is_gone(&self, at: usize) -> bool {
        self.gone.get(at).copied().unwrap_or(false)
    }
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
/// metadata's): names hold no zero byte, so two of up to eight bytes with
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
    /// A directory whose added names are `names` (/proc/self/fd's as it is
    /// read; /proc's processes, beside its names in the metadata).
    pub fn of(names: impl Iterator<Item = (Box<[u8]>, InodeRef)>) -> Dir {
        // Inserted one by one: `collect` sorts first, and its sort was 19 KB of text.
        let mut changes = Box::<Changes>::default();
        changes.added.extend(names.map(|(name, inode)| ((key(&name), name), inode)));
        Dir { changes: Some(changes), ..Dir::default() }
    }

    fn is_gone(&self, at: usize) -> bool {
        self.changes.as_ref().is_some_and(|c| c.is_gone(at))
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
        let meta: &'static Meta = META.get();
        let image = meta.children(dinode);
        // The image's names past `after`: from the one after it, or from
        // where it would be if it isn't one of them.
        let skip = match after.map(|name| meta.search(dinode, name)) {
            None => 0,
            Some(Ok(at)) => at + 1,
            Some(Err(at)) => at,
        };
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
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some((_, e)), Some(((key, name), _))) => meta.order(e, *key, name).is_lt(),
            };
            if !from_image {
                let ((_, name), inode) = added.next().unwrap();
                let n = inode.borrow();
                return Some((&name[..], n.ino, n.mode() & S_IFMT));
            }
            let (_, e) = image.next().unwrap();
            Some((meta.name(e), ino_of(e.ino()), e.ty()))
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
pub enum Pages {
    /// A lower file's: its pages in the image, as many as its size has.
    Image,
    /// Each page's frame, 0 for none (frame 0 is the boot page tables').
    Frames(Vec<u64>),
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
        self.keep();
        if let Pages::Image = self.data() {
            let pages = self.dinode.size.min(len).div_ceil(PAGE);
            if frame::free_bytes() < pages * PAGE {
                return None;
            }
            let copy = |index| {
                let frame = frame::alloc_to_overwrite();
                frame::bytes(frame).copy_from_slice(frame::bytes(self.image_page(index)));
                frame
            };
            *self.data_mut() = Pages::Frames((0..pages).map(copy).collect());
        }
        let Pages::Frames(frames) = self.data_mut() else { unreachable!("copied") };
        Some(frames)
    }

    /// Cut or grow it to `len` (ENOSPC if what a lower file keeps doesn't
    /// fit in RAM; EINVAL, as Linux's, for a length negative as a signed one).
    pub fn truncate(&mut self, len: u64) -> Result<()> {
        if (len as i64) < 0 {
            return Err(EINVAL);
        }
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
        let may_take = (index as u64 + 1) * 3 * size_of::<u64>() as u64;
        if index >= frames.capacity() && may_take > frame::free_bytes() {
            crate::missing!("a sparse file's page map past free RAM (ENOSPC)");
            return None;
        }
        frames.resize(frames.len().max(index + 1), 0);
        if frames[index] == 0 {
            if frame::free_bytes() == 0 {
                return None;
            }
            frames[index] = frame::alloc();
        }
        Some(frames[index])
    }

    /// Its first page in the image and how many of its pages are there: 0
    /// for a file changed or new.
    pub fn image_extent(&self) -> (u32, u32) {
        let n = if let Pages::Image = self.data() { self.dinode.size.div_ceil(PAGE) } else { 0 };
        (self.dinode.off, n as u32)
    }

    /// Page `index`, if the file has it: in the image, or a frame.
    pub fn page(&self, index: u64) -> Option<u64> {
        self.pages()(index)
    }

    /// `page`, its kind checked once for many pages (a fault's around).
    pub fn pages(&self) -> impl Fn(u64) -> Option<u64> + '_ {
        let (data, image, size) = (self.data(), self.image_page(0), self.dinode.size);
        move |index| match data {
            Pages::Image => (index * PAGE < size).then_some(image + index * PAGE),
            Pages::Frames(frames) => frames.get(index as usize).copied().filter(|&f| f != 0),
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
    // Stopped at a page that absorbed a fault: a huge buffer over a gap,
    // reading a huge hole, would absorb every page until RAM ran out.
    for (index, in_page, part) in pieces(off, n).take_while(|_| !crate::mm::absorbed()) {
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
        if crate::mm::absorbed() {
            break; // this page has zeros from a bad buffer: a huge one would fill RAM
        }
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
        if let Kind::File(Pages::Frames(frames)) = &self.kind {
            frames.iter().copied().filter(|&f| f != 0).for_each(frame::put);
        }
        // An image inode's slot is its alone: no other is made of its
        // dinode while it lives (and none once its last name is gone).
        if let Some(slot) = INODES.get().get_mut(slot_of(self.ino)) {
            // One not kept is made again as the image has it: a change made
            // without keeping it (`change`, `copy_up`) would be lost.
            // (A closure, so that a release build reads nothing.)
            let image = || META.get().inodes[slot_of(self.ino)];
            let copied = match &self.kind {
                Kind::File(Pages::Frames(frames)) => !frames.is_empty(),
                Kind::Dir(dir) => dir.changes.is_some(),
                _ => false,
            };
            // One whose last name is gone is never found again.
            let found = self.dinode.nlink > 0 && !self.kept;
            debug_assert!(!found || (self.dinode == image() && !copied), "{} lost", self.ino);
            *slot = None;
        }
        // Parents held only by their child (a deep tree removed from the
        // bottom) go in a loop, not each inside its child's drop: 20,000
        // levels overflowed the kernel's stack (deepdirs.rs).
        let mut place = core::mem::replace(&mut self.place, Place::Unnamed);
        while let Place::Named { parent, .. } = place {
            let Ok(parent) = Rc::try_unwrap(parent) else { break };
            let mut parent = parent.into_inner();
            place = core::mem::replace(&mut parent.place, Place::Unnamed);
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

/// The image's metadata, where the boot block says.
static META: Global<Meta<'static>> = Global::new(Meta::EMPTY);
static ROOT: Global<Option<InodeRef>> = Global::new(None);
static NEXT_INO: Global<u64> = Global::new(0);
/// Each distinct (mode, uid, gid) an inode has, by place: the image's
/// (its metadata's perms, copied at boot), then those a program made.
static PERMS: Global<Vec<Perm>> = Global::new(Vec::new());

pub fn perm(at: u32) -> Perm {
    PERMS.get()[at as usize]
}

/// The place of `perm` in `PERMS`, added if new: a scan, as there are few.
pub fn perm_at(perm: Perm) -> u32 {
    let perms = PERMS.get();
    let at = perms.iter().position(|&p| p == perm).unwrap_or_else(|| {
        perms.push(perm);
        perms.len() - 1
    });
    at as u32
}
/// The inodes made of the image's dinodes, by their place in the
/// metadata, each there while it lives, so that a name's lookup finds the
/// one inode of its file (a hard link's names are one dinode): one held (open,
/// mapped, a cwd, a child's parent, one of `RECENT`), or changed from the image's (`keep`:
/// a directory's names too). Any other is freed when its last holder lets go,
/// clearing its slot (`Inode`'s `Drop`), and made again by the next
/// lookup. Off the heap, in memory the host zeroed (`frame::init`): a
/// slot reads `None` (zero) until written, and a page of slots never
/// written is never backed.
static INODES: Global<&mut [Slot]> = Global::new(&mut []);
const _: () = assert!(size_of::<Slot>() == kernook_abi::INODE_SLOT_BYTES as usize);

/// The inode number of the metadata's dinode at `at`: its place there,
/// from 1, since 0 is no inode (glibc's readdir skips an entry with 0).
fn ino_of(at: u32) -> u64 {
    at as u64 + 1
}

/// An inode's slot in `INODES`, its dinode's place in the metadata (a
/// kernel-made inode's is past the table's end).
fn slot_of(ino: u64) -> usize {
    ino as usize - 1
}

pub fn tree_root() -> InodeRef {
    ROOT.get().clone().unwrap()
}

/// The tree of the image's `meta`, `inodes` its inodes' table, all `None`.
pub fn init(meta: Meta<'static>, inodes: &'static mut [Slot]) {
    *META.get() = meta;
    *PERMS.get() = meta.perms.to_vec();
    // The metadata's dinodes are inodes 1 on (`from_image`); then the kernel's.
    *NEXT_INO.get() = meta.inodes.len() as u64;
    *INODES.get() = inodes;
    *ROOT.get() = Some(from_image(meta.dentries[0].ino(), Place::Root));
}

/// An inode made of the metadata's dinode `ino`, found by `dentry`, in `INODES`.
fn from_image(ino: u32, place: Place) -> InodeRef {
    let meta = *META.get();
    let dinode = meta.inodes[ino as usize];
    let kind = match perm(dinode.perm).mode & S_IFMT {
        S_IFDIR => Kind::Dir(Dir::default()),
        S_IFLNK => Kind::Symlink(meta.target(&dinode).into()),
        S_IFCHR => Kind::Dev,
        _ => Kind::File(Pages::Image),
    };
    let n = Inode { ino: ino_of(ino), dinode, place, kept: false, kind };
    let inode = Rc::new(RefCell::new(n));
    INODES.get()[ino as usize] = core::ptr::NonNull::new(Rc::as_ptr(&inode).cast_mut());
    if is_dir(&inode) {
        let (dirs, last) = RECENT.get();
        *last = (*last + 1) % dirs.len();
        dirs[*last] = Some(inode.clone());
    }
    inode
}

/// The image directories made last, held a while: fts (rm -rf, find)
/// opens each directory it reads twice, the first fd closed before the
/// second, and a directory none holds is freed (rm conda +4% made again).
static RECENT: Global<([Option<InodeRef>; 16], usize)> = Global::new(([const { None }; 16], 0));

/// An inode not (yet) in the tree, root's.
pub fn new_inode(mode: u32, kind: Kind) -> InodeRef {
    new_owned(Perm { mode, uid: 0, gid: 0 }, kind)
}

fn new_owned(perm: Perm, kind: Kind) -> InodeRef {
    *NEXT_INO.get() += 1;
    let nlink = if matches!(kind, Kind::Dir(_)) { 2 } else { 1 };
    let size = if let Kind::Symlink(target) = &kind { target.len() as u64 } else { 0 };
    let perm = perm_at(perm);
    let mtime = crate::time::realtime_ns();
    let dinode = Dinode { perm, nlink, mtime, size, ..Dinode::default() };
    let ino = *NEXT_INO.get();
    Rc::new(RefCell::new(Inode { ino, dinode, place: Place::Unnamed, kept: false, kind }))
}

/// An object's inode for a walk (`Kind::Object`): its number and record
/// its fstat's, so that its stat is.
pub fn object_inode(ino: u64, dinode: Dinode, file: crate::file::FileRef) -> InodeRef {
    let kind = Kind::Object(file);
    Rc::new(RefCell::new(Inode { ino, dinode, place: Place::Unnamed, kept: false, kind }))
}

/// A directory, of the tree or of /proc: its mode says (every directory
/// kind is made with S_IFDIR, and nothing else is).
pub fn is_dir(inode: &InodeRef) -> bool {
    inode.borrow().mode() & S_IFMT == S_IFDIR
}

/// `inode`'s record to change (its mode, ids, time, or count of names):
/// an image inode's kept from now on.
pub fn change(inode: &InodeRef) -> RefMut<'_, Inode> {
    let mut n = inode.borrow_mut();
    n.keep();
    n
}

impl Inode {
    pub fn perm(&self) -> Perm {
        perm(self.dinode.perm)
    }

    pub fn mode(&self) -> u32 {
        self.perm().mode
    }

    /// Its mode and owner now `perm` (an inode to change: `change`'s).
    pub fn set_perm(&mut self, perm: Perm) {
        self.dinode.perm = perm_at(perm);
    }

    /// An image inode at its first change from the image's dinode or data:
    /// kept from now on by a count its slot holds, as it can't be made
    /// again (The kernel's own, past the image's, are their directory's).
    /// Not once its last name is gone: then it lives while held.
    pub fn keep(&mut self) {
        if !self.kept
            && self.dinode.nlink > 0
            && let Some(Some(slot)) = INODES.get().get(slot_of(self.ino))
        {
            self.kept = true;
            unsafe { Rc::increment_strong_count(slot.as_ptr()) };
        }
    }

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

/// Where an inode's name is: the root's; or a directory's, its parent,
/// and the metadata's dentry it was first found by, 0 for none (an upper
/// name); or none (never named: an object's, /proc's, shared anonymous
/// memory's). A directory's parent is exact; a file's is one directory
/// that names it, for printing its path (a known difference from Linux). Held, so that a
/// directory freed when nothing holds it is never a parent gone. While
/// the dentry is one of the parent's names and not gone, it is the
/// inode's name, so its path (`path_of`) needs no walk of the parent's
/// names.
enum Place {
    Root,
    Named { parent: InodeRef, dentry: u32 },
    Unnamed,
}

/// Where a name is in a directory, or would go, as a lookup found it, so
/// that naming or unnaming it there needs no search of the metadata again.
/// The metadata never changes, so a place stays good while other names come
/// and go.
#[derive(Clone, Copy)]
enum Spot {
    /// Among the names the program added, or, in neither, to be.
    Added,
    /// The metadata's child `at`: this name's, there or removed.
    Image(u32),
}

/// `dir`'s entry `name` and its place: the program's, else the metadata's,
/// by binary search there (its inode made only when a call needs one:
/// `Found`); none if `dir` is no directory of the tree (a /proc one the
/// kernel makes, or no directory). One borrow of `dir`, if it has an
/// inode; else its record, read in place, as the image has it.
/// Inlined into the walk: its answer returned through memory cost a walk
/// about 40 instructions (rm conda +1.3%). Not in a debug build, whose
/// kernel has little room (inlined, it took 10 KB more of it).
#[cfg_attr(not(debug_assertions), inline(always))]
fn lookup_one(dir: &Found, name: &[u8]) -> Option<(Spot, Option<Found>)> {
    let key = key(name);
    let mut n;
    let (dinode, d, hint) = match *dir {
        Found::Inode(ref inode) => {
            n = inode.borrow_mut();
            let Inode { dinode, kind: Kind::Dir(d), .. } = &mut *n else { return None };
            let added = d.changes.as_ref().and_then(|c| c.added.get(&(key, name) as &dyn Named));
            if let Some(inode) = added {
                return Some((Spot::Added, Some(Found::Inode(inode.clone()))));
            }
            let Dir { hint, changes } = d;
            (&*dinode, changes.as_deref(), hint)
        }
        Found::Image { dinode, .. } if dir.is_dir() => {
            let (of, hint) = &mut HINTS.get()[dinode as usize % HINTS_LEN];
            if *of != dinode {
                (*of, *hint) = (dinode, u32::MAX);
            }
            (record(dinode), None, hint)
        }
        Found::Image { .. } => return None,
    };
    let meta: &'static Meta = META.get();
    let children = meta.children(dinode);
    let at = match children.get(*hint as usize).filter(|e| meta.order(e, key, name).is_eq()) {
        Some(_) => Ok(*hint as usize),
        None => meta.search(dinode, name),
    };
    let Ok(at) = at else { return Some((Spot::Added, None)) };
    let place = Spot::Image(at as u32);
    if d.is_some_and(|c| c.is_gone(at)) {
        return Some((place, None));
    }
    *hint = at as u32;
    let e = &children[at];
    Some((place, Some(image(e.ino(), dinode.off + at as u32, e.ty()))))
}

/// The image name last looked up in a directory none holds, by its
/// dinode's place in the metadata (`HINTS_LEN` of them, a dinode the one
/// at its place modulo that): its dinode and the name's position.
static HINTS: Global<[(u32, u32); HINTS_LEN]> = Global::new([(0, 0); HINTS_LEN]);
const HINTS_LEN: usize = 256;

/// The metadata's dinode `dinode`, of type `ty`, found by `dentry` (0 for
/// none): its inode if one lives, else itself.
fn image(dinode: u32, dentry: u32, ty: u32) -> Found {
    match INODES.get()[dinode as usize] {
        Some(p) => Found::Inode(alive(p)),
        None => Found::Image { dinode, dentry, ty },
    }
}

/// The inode a slot holds (its `Drop` clears the slot): one holder more.
fn alive(p: core::ptr::NonNull<RefCell<Inode>>) -> InodeRef {
    Rc::clone(&ManuallyDrop::new(unsafe { Rc::from_raw(p.as_ptr()) }))
}

/// What a name names: an inode, or an image file none holds, by its dinode
/// and the dentry it was found by, made into an inode only for a call that
/// needs one; stat, statx, access, and readlink read its record (`record`),
/// and a walk passes through a directory none holds by its record. Its
/// type is its dentry's (`ty`), so a walk reads no record's permissions.
#[derive(Clone)]
pub enum Found {
    Inode(InodeRef),
    Image { dinode: u32, dentry: u32, ty: u32 },
}

impl Found {
    /// Its inode, made now with the parent `parent` makes, unless one lives
    /// since the walk (a call's first walk made it: rename's two).
    fn made(self, parent: impl FnOnce() -> InodeRef) -> InodeRef {
        match self {
            Found::Inode(inode) => inode,
            Found::Image { dinode, dentry, .. } => match INODES.get()[dinode as usize] {
                Some(p) => alive(p),
                None => from_image(dinode, Place::Named { parent: parent(), dentry }),
            },
        }
    }

    /// A directory's inode: an image directory's parent is its record's, as
    /// one none holds is as the image has it, never moved.
    fn into_dir(self) -> InodeRef {
        match self {
            Found::Inode(inode) => inode,
            Found::Image { dinode, .. } => {
                self.made(|| image(record(dinode).parent, 0, S_IFDIR).into_dir())
            }
        }
    }

    /// A name's inode: an image file's parent is `dir`, where it was found
    /// (a hard link's record names only one), a directory's its record's.
    fn into_inode(self, dir: &Found) -> InodeRef {
        match self {
            Found::Inode(inode) => inode,
            Found::Image { .. } if self.is_dir() => self.into_dir(),
            Found::Image { .. } => self.made(|| dir.clone().into_dir()),
        }
    }

    /// A directory's parent: an image directory's its record's.
    fn parent(&self) -> Found {
        match *self {
            Found::Inode(ref inode) => Found::Inode(parent(inode)),
            Found::Image { dinode, .. } => image(record(dinode).parent, 0, S_IFDIR),
        }
    }

    pub fn ino(&self) -> u64 {
        match *self {
            Found::Inode(ref inode) => inode.borrow().ino,
            Found::Image { dinode, .. } => ino_of(dinode),
        }
    }

    pub fn mode(&self) -> u32 {
        match *self {
            Found::Inode(ref inode) => inode.borrow().mode(),
            Found::Image { dinode, .. } => perm(record(dinode).perm).mode,
        }
    }

    pub fn is_dir(&self) -> bool {
        match *self {
            Found::Inode(ref inode) => is_dir(inode),
            Found::Image { ty, .. } => ty == S_IFDIR,
        }
    }

    /// Where it points, if it is a symlink, an image symlink's target
    /// borrowed, not copied: inlined into the walk as `lookup_one` is, for
    /// each name on the way.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn target(&self) -> Option<Cow<'static, [u8]>> {
        match *self {
            Found::Inode(ref inode) => match &inode.borrow().kind {
                Kind::Symlink(t) => Some(t.clone()),
                _ => None,
            },
            Found::Image { dinode, ty, .. } => {
                (ty == S_IFLNK).then(|| META.get().target(record(dinode)).into())
            }
        }
    }
}

/// The metadata's dinode `dinode`, read in place: a `Found::Image`'s
/// record, as no inode of it lives.
pub fn record(dinode: u32) -> &'static Dinode {
    &META.get().inodes[dinode as usize]
}

/// Give `inode` the name `name` in `dir`, free at `place`: `dir` its
/// parent now (a file's: the directory that last named it), its count of
/// names one more for a directory's "..", its time now.
fn name_it(dir: &InodeRef, name: &[u8], place: Spot, inode: InodeRef) {
    inode.borrow_mut().place = Place::Named { parent: dir.clone(), dentry: 0 };
    // A change, so an image directory's kept (`change`).
    let mut n = change(dir);
    n.dinode.mtime = crate::time::realtime_ns();
    if is_dir(&inode) {
        n.dinode.nlink += 1;
    }
    let (dinode, d) = n.dir().unwrap();
    let ino = inode.borrow().ino;
    match place {
        // Its own image name (renamed away and back): there again, its
        // inode still in `INODES`, as an inode with no names left isn't linked.
        Spot::Image(at) if ino_of(META.get().children(dinode)[at as usize].ino()) == ino => {
            d.set_gone(dinode, at as usize, false)
        }
        _ => drop(d.changes.get_or_insert_default().added.insert((key(name), name.into()), inode)),
    }
}

/// Take away `dir`'s name `name`, at `place`, which names a directory if
/// `is_dir`: its time now.
fn unname(dir: &InodeRef, name: &[u8], place: Spot, is_dir: bool) {
    let mut n = change(dir); // as name_it's
    n.dinode.mtime = crate::time::realtime_ns();
    if is_dir {
        n.dinode.nlink -= 1;
    }
    let (dinode, d) = n.dir().unwrap();
    match place {
        Spot::Image(at) => d.set_gone(dinode, at as usize, true),
        _ => drop(d.changes.as_mut().unwrap().added.remove(&(key(name), name) as &dyn Named)),
    }
}

/// Whether `inode` has a name in the tree: a parent, or it is the root.
pub fn has_name(inode: &InodeRef) -> bool {
    !matches!(inode.borrow().place, Place::Unnamed)
}

/// Its parent; the root's, or one never named, itself.
pub fn parent(inode: &InodeRef) -> InodeRef {
    let Place::Named { parent, .. } = &inode.borrow().place else { return inode.clone() };
    parent.clone()
}

/// Where a walk ended: what every call that takes a path asks, whether
/// it uses the inode or changes the name.
pub struct Walk<'a> {
    /// The directory the last name is in (for ".", "..", and "/", the
    /// directory walked to): its inode made only for a call that wants it
    /// (`dir`).
    dir: Found,
    pub name: &'a [u8],
    /// Where the name is in `dir`, or would go; for one no call may
    /// change, the error: ".", "..", and "/" (EINVAL), a process's in
    /// /proc (EPERM, Linux's unlink there).
    place: Result<Spot>,
    /// What it names, if anything.
    pub found: Option<Found>,
}

impl Walk<'_> {
    /// The inode of what it names, if anything, made if none lives.
    pub fn inode(&self) -> Option<InodeRef> {
        Some(self.found.clone()?.into_inode(&self.dir))
    }

    /// Where what it names is, as exec keeps its program: none for a name
    /// the kernel makes (/proc's).
    pub fn at(&self) -> Option<At> {
        let dir = self.place.is_ok().then(|| self.dir().into_owned())?;
        Some(At { dir, name: self.name.into() })
    }

    /// The directory's inode, made if none lives (borrowed if one does: no
    /// count moved for each name an `rm -rf` removes).
    pub fn dir(&self) -> Cow<'_, InodeRef> {
        match &self.dir {
            Found::Inode(dir) => Cow::Borrowed(dir),
            image => Cow::Owned(image.clone().into_dir()),
        }
    }
}

/// Walk `path` from `start` (the root, for an absolute path), following
/// the symlinks on the way, and one at the end too if `follow` (`links`
/// so far, at most `MAX_SYMLINKS` in all, as Linux), and hand where it
/// ended to `last`: the one walk, and the only place a symlink is
/// followed. A closure, not a value returned, so that a lookup builds
/// nothing it doesn't use, and a name in a symlink's target needs no copy.
pub fn walk<T>(
    start: Found,
    path: &[u8],
    follow: bool,
    links: &mut u32,
    last: impl FnOnce(Walk) -> Result<T>,
) -> Result<T> {
    if path.is_empty() {
        return Err(ENOENT);
    }
    let mut dir = start;
    let mut rest = skip_slashes(path);
    loop {
        // The next name, and what follows it past its slashes: the path
        // split by one scan, so the last name is known as it is taken.
        let (name, after) =
            rest.split_at(rest.iter().position(|&b| b == b'/').unwrap_or(rest.len()));
        rest = skip_slashes(after);
        let end = rest.is_empty();
        let (place, found) = match name {
            // "/" alone ("") is the root, as "." is the directory; the
            // root's ".." is the root.
            b"." | b"" | b".." => {
                if !dir.is_dir() {
                    return Err(ENOTDIR);
                }
                let up = name == b".." && dir.ino() != fd::root_dir().borrow().ino;
                (Err(EINVAL), Some(if up { dir.parent() } else { dir.clone() }))
            }
            // A process's names in /proc: none to make (ENOENT) or remove
            // (EPERM), as Linux.
            _ => match lookup_one(&dir, name) {
                Some((place, Some(found))) => (Ok(place), Some(found)),
                // Not there: in /proc, a process's directory; in
                // /proc/self, the running process's file (`lookup_proc`).
                Some((place, None)) => match pseudo::proc_which(dir.ino()) {
                    Some(at) => (Err(EPERM), Some(Found::Inode(pseudo::lookup_proc(at, name)?))),
                    None => (Ok(place), None),
                },
                // None: `dir` is no `Kind::Dir`: a process's directory,
                // /proc/self/fd or /proc/self/task, whose names `proc_child`
                // makes; or no directory at all.
                None => match &dir {
                    Found::Inode(d) if is_dir(d) => (
                        Err(EPERM),
                        Some(Found::Inode(pseudo::proc_child(d, name, !follow && end)?)),
                    ),
                    _ => return Err(ENOTDIR),
                },
            },
        };
        // A symlink is followed on the way, and at the end if asked.
        let follows_link = !end || follow;
        let target = if follows_link { found.as_ref().and_then(Found::target) } else { None };
        if let Some(target) = target {
            if *links == MAX_SYMLINKS {
                return Err(ELOOP);
            }
            *links += 1;
            let from = if target.starts_with(b"/") { Found::Inode(fd::root_dir()) } else { dir };
            if end {
                // Its target then wants a directory too.
                let slash = path.ends_with(b"/");
                let target = if slash { [&target[..], b"/"].concat().into() } else { target };
                return walk(from, &target, true, links, last);
            }
            dir = walk(from, &target, true, links, found_of)?;
        } else if end {
            // A lookup's trailing slash wants a directory (`path_at` follows
            // then); a name to change leaves it to its call (unlink's and
            // rename's `file::no_dir`; the others ignore it, a known gap).
            if follow && path.ends_with(b"/") && found.as_ref().is_some_and(|f| !f.is_dir()) {
                return Err(ENOTDIR);
            }
            return last(Walk { dir, name, place, found });
        } else {
            dir = found.ok_or(ENOENT)?;
        }
    }
}

fn skip_slashes(path: &[u8]) -> &[u8] {
    &path[path.iter().position(|&b| b != b'/').unwrap_or(path.len())..]
}

/// A walk's inode, which it must have.
fn inode_of(w: Walk) -> Result<InodeRef> {
    w.inode().ok_or(ENOENT)
}

/// What a walk ended at, which must be something. A function, not a
/// closure: a closure's type would carry `walk`'s parameters, so `walk`
/// calling itself through a symlink would instantiate without end.
fn found_of(w: Walk) -> Result<Found> {
    w.found.ok_or(ENOENT)
}

/// Walk a path argument relative to `dirfd` (`walk`). A path in /proc,
/// /sys, or /dev that a call fails with ENOENT is logged: a program may
/// expect a file there that isn't here.
pub fn walk_at<T>(
    dirfd: u64,
    path: &[u8],
    follow: bool,
    last: impl FnOnce(Walk) -> Result<T>,
) -> Result<T> {
    let start = match dirfd as i32 {
        // An absolute path ignores dirfd, as Linux's.
        _ if path.starts_with(b"/") => fd::root_dir(),
        AT_FDCWD => fd::cwd(),
        _ => fd::file(dirfd)?.borrow().inode().ok_or(ENOTDIR)?.clone(),
    };
    let walked = walk(Found::Inode(start), path, follow, &mut 0, last);
    // The log asked first: ENOENT is the commonest answer (PATH, imports).
    let logged = || [&b"/proc/"[..], b"/sys/", b"/dev/"].iter().any(|dir| path.starts_with(dir));
    if *crate::vmm::LOGGING.get() && matches!(walked, Err(ENOENT)) && logged() {
        crate::missing!("{}", path.escape_ascii());
    }
    walked
}

/// The program at `path`, from the cwd, its symlinks followed, and where
/// it is (`Walk::at`): a program exec runs.
pub fn program_at(path: &[u8]) -> Result<Program> {
    walk_at(AT_FDCWD as u64, path, true, |w| Ok((w.inode().ok_or(ENOENT)?, w.at())))
}

/// The file a path argument names, relative to `dirfd`, its last symlink
/// followed if `follow` or a trailing slash wants a directory.
pub fn path_at(dirfd: u64, path: &[u8], follow: bool) -> Result<InodeRef> {
    walk_at(dirfd, path, follow || path.ends_with(b"/"), inode_of)
}

/// What a path argument names, as `path_at` finds it, its inode not made:
/// for a call that reads its record.
pub fn found_at(dirfd: u64, path: &[u8], follow: bool) -> Result<Found> {
    walk_at(dirfd, path, follow || path.ends_with(b"/"), found_of)
}

/// Where `path` ends, relative to `dirfd`, a symlink there not followed:
/// for a call that changes the name, all of them through one copy of the
/// walk (`nameless`), where a closure each made 4 to 6 KB of text each. The
/// lookups keep their own, `walk` inlined into them.
pub fn walk_to(dirfd: u64, path: &[u8]) -> Result<Walk<'_>> {
    Ok(Walk { name: last_name(path), ..walk_at(dirfd, path, false, nameless)? })
}

/// As `walk_to`, from `start`.
pub fn walk_from(start: Found, path: &[u8]) -> Result<Walk<'_>> {
    Ok(Walk { name: last_name(path), ..walk(start, path, false, &mut 0, nameless)? })
}

/// A walk's end but its name, which, no symlink at the end followed, is
/// the path's own (`last_name`).
fn nameless(w: Walk) -> Result<Walk<'static>> {
    Ok(Walk { name: &[], dir: w.dir, place: w.place, found: w.found })
}

/// The last name in `path`, as `walk` takes it: the slashes at the end
/// aside ("" for "/"). A dot name (".", "..", "") is never made or
/// moved: the walk ends there with `found` set and `place` EINVAL, so
/// `free` gives EEXIST (create, link) and `rename`/`remove` stop at
/// `place` before the name is used (dirs.rs's `dots`).
fn last_name(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').find(|name| !name.is_empty()).unwrap_or_default()
}

/// The directory at `path`, made with `mode` where missing, as `mkdir -p`.
pub fn mkdir_p(path: &[u8], mode: u32) -> InodeRef {
    let mut dir = tree_root();
    for name in path.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
        let made = walk_from(Found::Inode(dir.clone()), name)
            .and_then(|w| create(&w, S_IFDIR | mode, Kind::Dir(Dir::default())));
        dir = made.or_else(|_| walk(Found::Inode(dir), name, true, &mut 0, inode_of)).unwrap();
    }
    dir
}

/// A new inode at the walk's last name: EEXIST if something is there (as
/// ".", "..", and "/" are).
pub fn create(w: &Walk, mode: u32, kind: Kind) -> Result<InodeRef> {
    // Free first: a new inode takes an inode number and reads the clock.
    let place = free(w)?;
    // The creator's, its group the directory's if that is set-group-ID
    // (and so is a directory made in it), as Linux's: Postfix's delivery
    // creates a mailbox as its recipient, then checks it is theirs.
    let dir = w.dir();
    let (cred, of_dir) = (crate::proc::ucred(), dir.borrow().perm());
    let inherit = of_dir.mode & S_ISGID != 0;
    let gid = if inherit { of_dir.gid } else { cred.gid };
    let sgid = if inherit && mode & S_IFMT == S_IFDIR { S_ISGID } else { 0 };
    let inode = new_owned(Perm { mode: mode | sgid, uid: cred.uid, gid }, kind);
    name_it(&dir, w.name, place, inode.clone());
    Ok(inode)
}

/// The place of the walk's last name, if it names nothing, in a directory
/// that has a name itself (ENOENT, as Linux's, in one removed: a name made
/// there, holding it as its parent, would never be freed).
fn free(w: &Walk) -> Result<Spot> {
    if w.found.is_some() {
        return Err(EEXIST);
    }
    if removed(&w.dir) {
        return Err(ENOENT);
    }
    w.place
}

/// Whether `dir` is a directory removed (rmdir counts its names 0).
fn removed(dir: &Found) -> bool {
    matches!(dir, Found::Inode(dir) if dir.borrow().dinode.nlink == 0)
}

/// Remove the walk's last name: a directory (which must be empty) if
/// `want_dir`, anything else otherwise.
pub fn remove(w: &Walk, want_dir: bool) -> Result<()> {
    // An image file none holds, its last name going: nothing of it but the
    // name changes, so no inode is made (rm conda's unlinks: 23% of them).
    if let Some(found @ &Found::Image { dinode, .. }) = w.found.as_ref()
        && !want_dir
        && !found.is_dir()
        && record(dinode).nlink == 1
    {
        unname(&w.dir(), w.name, w.place?, false);
        return Ok(());
    }
    let inode = &w.inode().ok_or(ENOENT)?;
    let place = w.place?;
    match (is_dir(inode), want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        (true, true) if inode.borrow().names(None)?.next().is_some() => return Err(ENOTEMPTY),
        _ => {}
    }
    unname(&w.dir(), w.name, place, is_dir(inode));
    let mut n = inode.borrow_mut();
    // A directory has one name, whatever its count says: none now. Its
    // last name gone, a kept image inode's slot lets go of it: it lives
    // while held, and a change through an fd takes no count again (`keep`).
    n.dinode.nlink = if matches!(n.kind, Kind::Dir(_)) { 0 } else { n.dinode.nlink - 1 };
    if n.dinode.nlink > 0 {
        n.keep();
    } else if core::mem::take(&mut n.kept) {
        unsafe { Rc::decrement_strong_count(Rc::as_ptr(inode)) };
    }
    Ok(())
}

/// A new name for `inode`, the walk's last.
pub fn link(inode: &InodeRef, w: &Walk) -> Result<()> {
    let place = free(w)?;
    if is_dir(inode) {
        return Err(EPERM);
    }
    // One whose names are all gone, though open, stays gone, as on Linux
    // (no O_TMPFILE here).
    if inode.borrow().dinode.nlink == 0 {
        return Err(ENOENT);
    }
    name_it(&w.dir(), w.name, place, inode.clone());
    change(inode).dinode.nlink += 1;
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

/// Move the name `from` walked to, to `to`'s, replacing what is there
/// unless `noreplace` (EEXIST). Both places stay good across the change
/// (`Place`).
pub fn rename(from: &Walk, to: &Walk, noreplace: bool) -> Result<()> {
    let inode = from.inode().ok_or(ENOENT)?;
    let (old, new) = (from.place?, to.place?);
    if removed(&to.dir) {
        return Err(ENOENT);
    }
    let (from_dir, to_dir) = (from.dir(), to.dir());
    if is_dir(&inode) && under(&to_dir, &inode) {
        return Err(EINVAL);
    }
    match &to.found {
        Some(_) if noreplace => return Err(EEXIST),
        Some(existing) if existing.ino() == inode.borrow().ino => return Ok(()),
        Some(_) => remove(to, is_dir(&inode))?,
        None => {}
    }
    unname(&from_dir, from.name, old, is_dir(&inode));
    name_it(&to_dir, to.name, new, inode);
    Ok(())
}

/// The absolute path of an inode, from its parents: a loop up them, not a
/// call a level (the kernel's one stack has no guard below it).
pub fn path_of(inode: &InodeRef) -> Vec<u8> {
    // Each named inode from this one up, with room for a library's path at
    // once: maps prints one for every mapping of a file.
    let mut named = Vec::with_capacity(8);
    let mut inode = inode.clone();
    loop {
        let parent = parent(&inode);
        if Rc::ptr_eq(&parent, &inode) || Rc::ptr_eq(&inode, &crate::fd::root_dir()) {
            break;
        }
        named.push(inode);
        inode = parent;
    }
    if named.is_empty() {
        return b"/".to_vec();
    }
    // Each name copied once, straight into the path.
    let mut path = Vec::new();
    for inode in named.iter().rev() {
        path.push(b'/');
        push_name(&mut path, &parent(inode), inode);
    }
    path
}

/// Appends `inode`'s name in `parent`, where it was made or last moved to;
/// its name there may be gone (removed, though open or still linked
/// elsewhere).
fn push_name(path: &mut Vec<u8>, parent: &InodeRef, inode: &InodeRef) {
    let (p, n) = (parent.borrow(), inode.borrow());
    let Kind::Dir(d) = &p.kind else { unreachable!() };
    let Place::Named { dentry, .. } = n.place else { unreachable!("named: it has a parent") };
    let (meta, at) = (META.get(), dentry.wrapping_sub(p.dinode.off) as usize);
    let found = meta.children(&p.dinode).get(at).filter(|_| !d.is_gone(at));
    // Named here since, or that name gone: another name here for it.
    let walk = || p.names(None).unwrap().find(|&(_, ino, _)| ino == n.ino).map(|(name, ..)| name);
    path.extend_from_slice(found.map(|e| meta.name(e)).or_else(walk).unwrap_or(b"(deleted)"));
}

/// Where exec found a program: its directory and its name there, for
/// /proc/self/exe and its process's name, made only when read (Linux's
/// `d_path` of its `exe_file`): a hard-linked program reads by the name it
/// was run by (busybox's applets), symlinks resolved.
#[derive(Clone)]
pub struct At {
    dir: InodeRef,
    name: Box<[u8]>,
}

/// A program's file, and where exec found it (none through /proc/self/fd).
pub type Program = (InodeRef, Option<At>);

/// A program's path (/proc/self/exe), " (deleted)" after it once its names
/// are all gone; by its inode's (`path_of`) if exec found it nowhere.
pub fn program_path((inode, at): &Program) -> Vec<u8> {
    let Some(at) = at else { return path_of(inode) };
    let mut path = path_of(&at.dir);
    if path.len() > 1 {
        path.push(b'/');
    }
    path.extend_from_slice(&at.name);
    if inode.borrow().dinode.nlink == 0 {
        path.extend_from_slice(b" (deleted)");
    }
    path
}

/// A program's name, its process's (`stat`, `status`, `PR_GET_NAME`).
pub fn program_name(program: &Program) -> Vec<u8> {
    match &program.1 {
        Some(at) => at.name.to_vec(),
        None => program_path(program).rsplit(|&b| b == b'/').next().unwrap().to_vec(),
    }
}
