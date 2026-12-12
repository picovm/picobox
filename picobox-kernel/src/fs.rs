//! The file system: one in-memory tree that starts as the image (the
//! image's metadata, which merges its layers, after them past RAM's end)
//! and is filled in lazily. A directory is its names in the metadata, read
//! in place, under the program's changes to them (`Dir`); a lookup finds
//! one name (`lookup_one`), and a call makes the inode only if it wants it
//! (`Found`); a file's data is its pages, a layer's until its first
//! change copies it into RAM's frames (`Pages`). Deleting just removes
//! the name, so the guest writes no whiteouts, and since the tree lives
//! in guest memory, a fork of the VM copies it too.
//!
//! Sections, in order:
//! - The tree's types: `Inode`, `Body`, `Dir` and its changes, `Pages`.
//! - The tree and its inodes: the image's metadata, the inode table, made
//!   and dropped inodes, their permissions.
//! - A file's data: its pages, read and written.
//! - Lookup: `Found`, one name in a directory, and the lookup caches.
//! - Path walks: `Walk`, and the paths a call names.
//! - Changing names: create, remove, link, rename.
//! - Names' syscalls: `readlinkat`, `mkdirat`, `mknodat`, `symlinkat`,
//!   `linkat`, `unlinkat`, `renameat2`.
//! - Changing metadata: `chmod`, `chown`, and the times.
//! - Paths from inodes: `path_of`, and a program's path.
use crate::file::as_inode;
use crate::frame::{self, PAGE};
use crate::pseudo::{self, ProcNode};
use crate::time::SEC;
use crate::{Global, Result, fd, user};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell, RefMut};
use core::mem::ManuallyDrop;
use core::num::NonZeroU64;
use core::ops::{Bound, Range};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_image::meta::{Dentry, Dinode, MAX_SYMLINKS, Meta, Perm, Stat, key};

// ## The tree's types

pub type InodeRef = Rc<RefCell<Inode>>;

pub struct Inode {
    pub ino: u64,
    /// What stat says of it, an image inode's copied from its dinode: its
    /// mode and ids (by their index in `Fs.perms`), its count of names (a
    /// directory's: its name, its ".", and each subdirectory's ".."); its
    /// last change (written, truncated, or, for a directory, a name added
    /// or removed; atime and ctime say the same); a file's or a symlink's
    /// length; a directory's number of children in the metadata (none for
    /// a new one), which stay as they are.
    pub stat: Stat,
    /// Where its name is (`Name`).
    name: Name,
    /// Whether its slot in `Fs.inodes` holds a count of it too, so that it
    /// lives on: an image inode once changed (`make_upper`), a directory's names
    /// or time too, until its last name goes. Here, not in the slot: a
    /// slot is a pointer, 8 bytes, with no room but a tag in its low bits.
    upper: bool,
    pub body: Body,
}

// An inode's `Rc` block (its two counts, then the inode) stays in the
// heap's 128-byte class: an inode is made per file looked up.
const _: () = assert!(2 * size_of::<usize>() + size_of::<RefCell<Inode>>() <= 128);

pub enum Body {
    File(Pages),
    /// Its target: an image symlink's borrowed from the metadata, not copied.
    Symlink(Cow<'static, [u8]>),
    Dir(Dir),
    /// A device, by its number (`st_rdev`, `pseudo::dev_read`, `dev_write`).
    Dev(u32),
    /// A file of /proc the kernel answers when it is used (/proc/self's for
    /// the process using it).
    Proc(ProcNode),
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
    Object(crate::file::OpenFileRef),
}

impl Body {
    /// A regular file with no pages yet.
    pub const EMPTY_FILE: Body = Body::File(Pages::Upper(Vec::new()));
}

/// Where an inode's name is: the root's; or in a directory, its parent
/// (`dir`), and the metadata's dentry it was first found by: UNSEARCHED
/// for none yet (an ancestor's, a ".."'s, a name the program gave, until
/// its first print looks among the parent's image names: `push_name`),
/// NO_DENTRY once that found none; or none (never named: an object's,
/// /proc's, shared anonymous memory's). A directory's parent is exact; a
/// file's is one directory that names it, for printing its path
/// (a known difference from Linux). Held, so that a directory freed when nothing holds it
/// is never a parent gone. While the dentry is one of the parent's names
/// and not gone, it is the inode's name, so its path (`path_of`) needs no
/// walk of the parent's names.
enum Name {
    Root,
    In { dir: InodeRef, dentry: Cell<u32> },
    None,
}

/// `Name::In`'s dentry not looked for yet: no image name's (the root's).
const UNSEARCHED: u32 = 0;
/// `Name::In`'s dentry once looked for and not found: no image name's.
const NO_DENTRY: u32 = u32::MAX;

/// A directory: its children in the metadata (sorted by name, read in
/// place: `Inode::lower_dentries`; their inodes, once made, are `Fs.inodes`'), and the
/// program's changes, made when first needed, so that an inode stays in a
/// 128-byte block.
#[derive(Default)]
pub struct Dir {
    /// Its first child's dentry in the metadata (its count is its size).
    first: u32,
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
/// up or adding a name).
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

    /// Its children in the metadata, `stat` its inode's.
    fn lower_dentries(&self, stat: &Stat) -> &'static [Dentry] {
        FS.get().lower.children_at(self.first, stat.size)
    }

    /// Mark the image's name `at` among its `children` ones removed, or
    /// there again. Inlined, its `gone` a constant in each caller: `rm -rf`
    /// of an image's conda cache 0.9% fewer kernel instructions
    /// (`#[inline]` left it a call).
    #[inline(always)]
    fn set_gone(&mut self, children: usize, at: usize, gone: bool) {
        let changes = self.changes.get_or_insert_default();
        changes.gone.resize(children, false);
        changes.gone[at] = gone;
    }

    /// Its names in order, after `after` (`image` its inode's): each one's
    /// name, inode, and type, mode's `S_IFMT` bits (an image name's from
    /// its dentry, making no inode).
    pub fn list<'a>(
        &'a self,
        image: &'static [Dentry],
        after: Option<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a> {
        let meta: &'static Meta = &FS.get().lower;
        let of_image = move |e: &'static Dentry| (meta.name(e), e.ino() as u64, e.ty());
        // The image's names past `after`: from the one after it, or from
        // where it would be if it isn't one of them.
        let skip = match after.map(|name| meta.search(image, name)) {
            None => 0,
            Some(Ok(at)) => at + 1,
            Some(Err(at)) => at,
        };
        // With no changes, the image's names alone, one slice, not each
        // through a merge with none (maps -7.8%, rm conda -3.7%).
        let unchanged = if self.changes.is_none() { &image[skip..] } else { &[] };
        let after = after.map(|name| (key(name), name));
        let after = after.as_ref().map_or(Bound::Unbounded, |a| Bound::Excluded(a as &dyn Named));
        // Else the image's names not gone, merged with the added ones.
        let mut merged = self.changes.as_deref().map(|c| {
            let kept = (skip..image.len()).filter(move |&i| !c.is_gone(i));
            let added = c.added.range::<dyn Named, _>((after, Bound::Unbounded));
            (kept.map(move |i| &image[i]).peekable(), added.peekable())
        });
        let merged = core::iter::from_fn(move || {
            let (image, added) = merged.as_mut()?;
            let from_lower = match (image.peek(), added.peek()) {
                (None, None) => return None,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(e), Some(((key, name), _))) => meta.order(e, *key, name).is_lt(),
            };
            if !from_lower {
                let ((_, name), inode) = added.next().unwrap();
                let n = inode.borrow();
                return Some((&name[..], n.ino, n.mode() & S_IFMT));
            }
            Some(of_image(image.next().unwrap()))
        });
        unchanged.iter().map(of_image).chain(merged)
    }
}

/// A regular file's contents, in frames, which mappings of the file map
/// too: a file from the image is its pages there (its own, as conversion
/// page-aligns every file), never written (I1: `docs/files.md`), until its
/// first change copies it into frames from RAM, a new file's from the
/// start: one or the other, never both. Its frames are freed when it is
/// deleted (shared anonymous memory's when its last mapping goes), its
/// image pages never. A page's bytes past the end are zeros; a page it has
/// none of reads as zeros. Its length is its inode's (`stat.size`): the
/// inode's methods below read and write it.
pub enum Pages {
    /// A lower file's: its pages in the image from this one, as many as its
    /// size has.
    Lower(u32),
    /// Each page's frame, if it has one (frame 0 is the boot page tables',
    /// so the option takes no room).
    Upper(Vec<Option<NonZeroU64>>),
}

// ## The tree and its inodes

/// The tree, from the boot block (`init`).
struct Fs {
    /// The image's metadata, where the boot block says.
    lower: Meta<'static> = Meta::EMPTY,
    next_ino: u64 = 0,
    /// Each distinct (mode, uid, gid) an inode has, by index: the image's
    /// (its metadata's perms, copied at boot), then those a program made.
    perms: Vec<Perm> = Vec::new(),
    /// The inodes made of the image's dinodes, by their index in the
    /// metadata, their number (slot 0, no inode, unused), each there while
    /// it lives, so that a name's lookup finds the one inode of its file (a
    /// hard link's names are one dinode): one held (open, mapped, a cwd, a
    /// child's parent, one of `Lookup.recent`), or changed from the image's
    /// (`make_upper`: a directory's names too). Any other is freed when its last
    /// holder lets go, clearing its slot (`Inode`'s `Drop`), and made again
    /// by the next lookup. Off the heap, in memory the host zeroed
    /// (`frame::init`): a slot reads `None` (zero) until written, and a
    /// page of slots never written is never backed.
    inodes: &'static mut [Slot],
}

// No files until boot's.
static FS: Global<Fs> = Global::new(Fs { inodes: &mut [], .. });

/// A place in `Fs.inodes`: the inode made of its dinode, while one lives.
pub type Slot = Option<core::ptr::NonNull<RefCell<Inode>>>;
const _: () = assert!(size_of::<Slot>() == picobox_abi::INODE_SLOT_BYTES as usize);

/// The tree of the image `lower`, its inodes' table of `len` slots at
/// `table` (`frame::init`'s), every slot `None`.
pub fn init(lower: Meta<'static>, (table, len): (u64, usize)) {
    // SAFETY: the table is `frame::init`'s (its SAFETY), made only here;
    // zeros are values: a `Slot` is a word, aligned as one (asserted
    // above), and zero is `None`.
    let inodes = unsafe { core::slice::from_raw_parts_mut(crate::paging::phys(table).cast(), len) };
    // The next number: the metadata's inodes' are their places (`from_lower`).
    let next_ino = lower.dinodes.len() as u64;
    *FS.get() = Fs { lower, next_ino, perms: lower.perms.to_vec(), inodes };
    // Held for good, so that its slot always has it (`tree_root`).
    core::mem::forget(from_lower(picobox_image::meta::ROOT, Name::Root));
}

pub fn tree_root() -> InodeRef {
    let slot = FS.get().inodes[picobox_image::meta::ROOT as usize];
    alive(slot.expect("the root lives (`init`)"))
}

/// An inode not (yet) in the tree, root's.
pub fn new_inode(mode: u32, body: Body) -> InodeRef {
    new_owned(Perm { mode, uid: 0, gid: 0 }, body)
}

/// An object's inode for a walk (`Body::Object`): its number and stat its
/// fstat's.
pub fn object_inode(ino: u64, stat: Stat, file: crate::file::OpenFileRef) -> InodeRef {
    let body = Body::Object(file);
    Rc::new(RefCell::new(Inode { ino, stat, name: Name::None, upper: false, body }))
}

pub fn perm(at: u32) -> Perm {
    FS.get().perms[at as usize]
}

/// The index of `perm` in `Fs.perms`, added if new: a scan, as there are few.
pub fn perm_index(perm: Perm) -> u32 {
    let perms = &mut FS.get().perms;
    let at = perms.iter().position(|&p| p == perm).unwrap_or_else(|| {
        perms.push(perm);
        perms.len() - 1
    });
    at as u32
}

/// A directory, of the tree or of /proc: its mode says (every directory
/// kind is made with S_IFDIR, and nothing else is).
pub fn is_dir(inode: &InodeRef) -> bool {
    inode.borrow().mode() & S_IFMT == S_IFDIR
}

/// `inode`'s stat to change (its mode, ids, time, or count of names):
/// an image inode's upper from now on. An object's, by its fd or walked to
/// through /proc/self/fd/N, is never upper: the call changes an inode made
/// for it alone, logged (a known difference from Linux: GNU `touch -` sets stdout's time).
pub fn change(inode: &InodeRef) -> RefMut<'_, Inode> {
    let mut n = inode.borrow_mut();
    if let Body::Object(_) = n.body {
        core::hint::cold_path();
        missing!("an object's mode, ids, or time (not kept)");
    }
    n.make_upper();
    n
}

/// The metadata's dinode `ino`, read in place: a `Found::Lower`'s, as no
/// inode of it lives.
pub fn dinode(ino: u32) -> &'static Dinode {
    &FS.get().lower.dinodes[ino as usize]
}

impl Inode {
    pub fn perm(&self) -> Perm {
        perm(self.stat.perm)
    }

    pub fn mode(&self) -> u32 {
        self.perm().mode
    }

    /// Its mode and owner now `perm` (an inode to change: `change`'s).
    pub fn set_perm(&mut self, perm: Perm) {
        self.stat.perm = perm_index(perm);
    }

    /// An image inode at its first change from the image's stat or data:
    /// upper from now on, held by a count its slot holds, as it can't be made
    /// again (The kernel's own, past the image's, are their directory's).
    /// Not once its last name is gone: then it lives while held.
    fn make_upper(&mut self) {
        if !self.upper
            && self.stat.nlink > 0
            && let Some(Some(slot)) = FS.get().inodes.get(self.ino as usize)
        {
            self.upper = true;
            // SAFETY: a slot holds a live inode's `Rc` pointer: `Drop`
            // clears it before the inode goes.
            unsafe { Rc::increment_strong_count(slot.as_ptr()) };
        }
    }

    /// A directory's children in the metadata (`Dir::lower_dentries`); none for
    /// anything else.
    pub fn lower_dentries(&self) -> &'static [Dentry] {
        let Body::Dir(dir) = &self.body else { return &[] };
        dir.lower_dentries(&self.stat)
    }

    /// A directory's names in order, after `after` (`Dir::list`).
    pub fn names<'a>(
        &'a self,
        after: Option<&[u8]>,
    ) -> Result<impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a>> {
        let Body::Dir(dir) = &self.body else { return Err(ENOTDIR) };
        Ok(dir.list(self.lower_dentries(), after))
    }
}

impl Drop for Inode {
    fn drop(&mut self) {
        // A lower file's pages stay the image's.
        if let Body::File(Pages::Upper(frames)) = &self.body {
            frames.iter().flatten().for_each(|f| frame::put(f.get()));
        }
        // An image inode's slot is its alone: no other is made of its
        // dinode while it lives (and none once its last name is gone).
        if let Some(slot) = FS.get().inodes.get_mut(self.ino as usize) {
            // One not upper is made again as the image has it: a change made
            // without making it upper (`change`, `copy_up`) would be lost.
            // (A closure, so that a release build reads nothing.)
            let image = || dinode(self.ino as u32).stat;
            let copied = match &self.body {
                Body::File(Pages::Upper(frames)) => !frames.is_empty(),
                Body::Dir(dir) => dir.changes.is_some(),
                _ => false,
            };
            // One whose last name is gone is never found again.
            let remade = self.stat.nlink > 0 && !self.upper;
            debug_assert!(!remade || (self.stat == image() && !copied), "{} lost", self.ino);
            *slot = None;
        }
        // Parents held only by their child (a deep tree removed from the
        // bottom) go in a loop, not each inside its child's drop: 20,000
        // levels overflowed the kernel's stack (deepdirs.rs).
        let mut name = core::mem::replace(&mut self.name, Name::None);
        while let Name::In { dir, .. } = name {
            let Ok(dir) = Rc::try_unwrap(dir) else { break };
            let mut dir = dir.into_inner();
            name = core::mem::replace(&mut dir.name, Name::None);
        }
    }
}

/// An inode made of the metadata's dinode `ino`, named `name`, put in its
/// slot in `Fs.inodes`: its number is its place there (from 1, as 0 is no
/// inode, which glibc's readdir skips).
fn from_lower(ino: u32, name: Name) -> InodeRef {
    let meta = FS.get().lower;
    let dinode = dinode(ino);
    let body = match perm(dinode.stat.perm).mode & S_IFMT {
        S_IFDIR => Body::Dir(Dir { first: dinode.off, ..Dir::default() }),
        S_IFLNK => Body::Symlink(meta.target(dinode).into()),
        S_IFCHR => Body::Dev(dinode.off),
        _ => Body::File(Pages::Lower(dinode.off)),
    };
    let n = Inode { ino: ino as u64, stat: dinode.stat, name, upper: false, body };
    let inode = Rc::new(RefCell::new(n));
    FS.get().inodes[ino as usize] = core::ptr::NonNull::new(Rc::as_ptr(&inode).cast_mut());
    if is_dir(&inode) {
        let (dirs, last) = &mut LOOKUP.get().recent;
        *last = (*last + 1) % dirs.len();
        dirs[*last] = Some(inode.clone());
    }
    inode
}

fn new_owned(perm: Perm, body: Body) -> InodeRef {
    let next_ino = &mut FS.get().next_ino;
    let ino = *next_ino;
    *next_ino += 1;
    let nlink = if matches!(body, Body::Dir(_)) { 2 } else { 1 };
    let size = if let Body::Symlink(target) = &body { target.len() as u64 } else { 0 };
    let perm = perm_index(perm);
    let mtime = crate::time::realtime_ns();
    let stat = Stat { perm, nlink, mtime, size };
    Rc::new(RefCell::new(Inode { ino, stat, name: Name::None, upper: false, body }))
}

/// The inode a slot holds (its `Drop` clears the slot): one holder more.
fn alive(p: core::ptr::NonNull<RefCell<Inode>>) -> InodeRef {
    // SAFETY: as `make_upper`'s; `ManuallyDrop`, so the slot's pointer is
    // borrowed, not its count taken.
    Rc::clone(&ManuallyDrop::new(unsafe { Rc::from_raw(p.as_ptr()) }))
}

// ## A file's data

/// A regular file's methods: each panics on any other inode.
impl Inode {
    fn data(&self) -> &Pages {
        let Body::File(data) = &self.body else { unreachable!("not a file") };
        data
    }

    fn data_mut(&mut self) -> &mut Pages {
        let Body::File(data) = &mut self.body else { unreachable!("not a file") };
        data
    }

    /// Copy what is at `off` into `out`, up to the end; how much.
    pub fn read(&self, off: u64, out: &mut [u8]) -> usize {
        read_pages(self.stat.size, off, out, |index| self.page(index))
    }

    /// Its frames, a lower file's first made: its first `len` bytes (all,
    /// if it is shorter) copied from the image whole, on its first change
    /// (a write, a truncate, a write to a shared mapping). None, still
    /// lower, if RAM can't hold them.
    fn copy_up(&mut self, len: u64) -> Option<&mut Vec<Option<NonZeroU64>>> {
        self.make_upper();
        if let Pages::Lower(first) = *self.data() {
            let pages = self.stat.size.min(len).div_ceil(PAGE);
            if frame::free_bytes() < pages * PAGE {
                return None;
            }
            let copy = |index| {
                let frame = frame::alloc(frame::Pool::Kept, false);
                frame::bytes(frame).copy_from_slice(frame::bytes(frame::image_page(first, index)));
                NonZeroU64::new(frame)
            };
            *self.data_mut() = Pages::Upper((0..pages).map(copy).collect());
        }
        let Pages::Upper(frames) = self.data_mut() else { unreachable!("copied") };
        Some(frames)
    }

    /// Cut or grow it to `len` (ENOSPC if what a lower file keeps doesn't
    /// fit in RAM; EINVAL, as Linux's, for a length negative as a signed one).
    pub fn truncate(&mut self, len: u64) -> Result<()> {
        if (len as i64) < 0 {
            return Err(EINVAL);
        }
        let frames = self.copy_up(len).ok_or(ENOSPC)?;
        if let Some(Some(frame)) = frames.get((len / PAGE) as usize) {
            frame::bytes(frame.get())[(len % PAGE) as usize..].fill(0);
        }
        // A frame past the end that a mapping still maps stays, zeroed, so
        // that the mapping goes on seeing the file if it grows again.
        for slot in frames.iter_mut().skip(len.div_ceil(PAGE) as usize) {
            let Some(frame) = slot.map(NonZeroU64::get) else { continue };
            if frame::held_elsewhere(frame) {
                frame::bytes(frame).fill(0);
            } else {
                *slot = None;
                frame::put(frame);
            }
        }
        self.stat.size = len;
        self.stat.mtime = crate::time::realtime_ns();
        Ok(())
    }

    /// Page `index`, made if the file has none (zeroed, unless `zero` is
    /// false for a caller that overwrites it whole), a lower file copied up
    /// first; None if RAM is all used, so that a write is ENOSPC
    /// where a program's page ends the run (no RAM is kept back for the
    /// steps after it: no task has needed one).
    pub fn page_for_write(&mut self, index: u64, zero: bool) -> Option<u64> {
        let frames = self.copy_up(self.stat.size)?;
        let index = index as usize;
        // The map's slots up to the page are heap, whose growth past RAM
        // ends the run: a write far past the data (a sparse file) is ENOSPC
        // instead, as a full tmpfs's, if growing them (old and new at once,
        // at most three times the slots) could take what is free.
        let may_take = (index as u64 + 1) * 3 * size_of::<u64>() as u64;
        if index >= frames.capacity() && may_take > frame::free_bytes() {
            missing!("a sparse file's page map past free RAM (ENOSPC)");
            return None;
        }
        frames.resize(frames.len().max(index + 1), None);
        if frames[index].is_none() {
            if frame::free_bytes() == 0 {
                return None;
            }
            frames[index] = NonZeroU64::new(frame::alloc(frame::Pool::Kept, zero));
        }
        frames[index].map(NonZeroU64::get)
    }

    /// Its first page in the image and how many of its pages are there:
    /// none for a file changed or new.
    pub fn lower_extent(&self) -> Option<(u32, u32)> {
        let Pages::Lower(first) = *self.data() else { return None };
        Some((first, self.stat.size.div_ceil(PAGE) as u32))
    }

    /// Page `index`, if the file has it: in the image, or a frame.
    pub fn page(&self, index: u64) -> Option<u64> {
        self.pages()(index)
    }

    /// `page`, its kind checked once for many pages (a fault's around).
    pub fn pages(&self) -> impl Fn(u64) -> Option<u64> + '_ {
        let (data, size) = (self.data(), self.stat.size);
        move |index| match *data {
            Pages::Lower(first) => (index * PAGE < size).then(|| frame::image_page(first, index)),
            Pages::Upper(ref frames) => {
                frames.get(index as usize).copied().flatten().map(NonZeroU64::get)
            }
        }
    }
}

/// `Inode::read` into the program's memory: the inode is borrowed to find
/// each page, not while copying it, as `out` may be a page of a mapping of
/// this same file not touched yet, whose fault borrows it (`mm::page_fault`;
/// in the closure, the borrow ends before the copy).
pub fn read(inode: &InodeRef, off: u64, out: &mut [u8]) -> usize {
    let size = inode.borrow().stat.size;
    read_pages(size, off, out, |index| inode.borrow().page(index))
}

/// What is at `off` in a file of `size` bytes into `out`, from its pages as
/// `page` finds them: how much.
fn read_pages(size: u64, off: u64, out: &mut [u8], page: impl Fn(u64) -> Option<u64>) -> usize {
    let n = size.saturating_sub(off).min(out.len() as u64) as usize;
    // Stopped at a page that absorbed a fault: a huge buffer over a gap,
    // reading a huge hole, would absorb every page until RAM ran out.
    for (index, in_page, part) in pieces(off, n).take_while(|_| !crate::user::absorbed()) {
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
        // A page the write covers needs no zeros first. Its source's ends
        // are touched first: if they are a mapping of this very page, not
        // made yet (a hole), their fault makes it zeroed; made unzeroed
        // first, the fault would map it and the copy read a freed frame's.
        let source = &bytes[part.clone()];
        let whole = source.len() == PAGE as usize;
        if whole {
            for end in [&source[0], &source[source.len() - 1]] {
                // SAFETY: a reference's byte; volatile, so the read isn't dropped.
                unsafe { core::ptr::read_volatile(end) };
            }
            // Their fault, unseen by the compiler, before the page is made.
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        }
        let Some(frame) = inode.borrow_mut().page_for_write(index, !whole) else { break };
        frame::bytes(frame)[in_page..][..part.len()].copy_from_slice(source);
        if crate::user::absorbed() {
            break; // this page has zeros from a bad buffer: a huge one would fill RAM
        }
        done = part.end;
    }
    if done == 0 {
        return Err(ENOSPC);
    }
    let stat = &mut inode.borrow_mut().stat;
    stat.size = stat.size.max(off + done as u64);
    stat.mtime = crate::time::realtime_ns();
    Ok(done)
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

// ## Lookup

/// What a name names: an inode, or an image file none holds, by its dinode
/// and the dentry it was found by, made into an inode only for a call that
/// needs one; stat, statx, access, and readlink read its dinode (`dinode`),
/// and a walk passes through a directory none holds by its dinode. Its
/// type is its dentry's (`ty`), so a walk reads no dinode's permissions.
#[derive(Clone)]
pub enum Found {
    Inode(InodeRef),
    Lower { ino: u32, dentry: u32, ty: u32 },
}

impl Found {
    /// Whether it is the image's as the image has it: an image inode never
    /// upper, with a name (statx's NODUMP). The kernel's own are
    /// numbered past the image's; one with no name left isn't upper.
    pub fn unchanged(&self) -> bool {
        match self {
            Found::Inode(inode) => {
                let n = inode.borrow();
                let of_image = n.ino < FS.get().lower.dinodes.len() as u64;
                let named = n.stat.nlink > 0;
                of_image && named && !n.upper
            }
            Found::Lower { .. } => true,
        }
    }

    /// Its inode, made now with the parent `parent` makes, unless one lives
    /// since the walk (a call's first walk made it: rename's two).
    fn made(self, parent: impl FnOnce() -> InodeRef) -> InodeRef {
        match self {
            Found::Inode(inode) => inode,
            Found::Lower { ino, dentry, .. } => match FS.get().inodes[ino as usize] {
                Some(p) => alive(p),
                None => from_lower(ino, Name::In { dir: parent(), dentry: Cell::new(dentry) }),
            },
        }
    }

    /// A directory's inode: an image directory's parent is its dinode's, as
    /// one none holds is as the image has it, never moved.
    fn into_dir(self) -> InodeRef {
        match self {
            Found::Inode(inode) => inode,
            Found::Lower { ino, .. } => {
                self.made(|| found_dinode(dinode(ino).parent, UNSEARCHED, S_IFDIR).into_dir())
            }
        }
    }

    /// A name's inode: an image file's parent is `dir`, where it was found
    /// (a hard link's dinode names only one), a directory's its dinode's.
    fn into_inode(self, dir: &Found) -> InodeRef {
        match self {
            Found::Inode(inode) => inode,
            Found::Lower { .. } if self.is_dir() => self.into_dir(),
            Found::Lower { .. } => self.made(|| dir.clone().into_dir()),
        }
    }

    /// A directory's parent: an image directory's its dinode's.
    fn parent(&self) -> Found {
        match *self {
            Found::Inode(ref inode) => Found::Inode(parent(inode)),
            Found::Lower { ino, .. } => found_dinode(dinode(ino).parent, UNSEARCHED, S_IFDIR),
        }
    }

    pub fn ino(&self) -> u64 {
        match *self {
            Found::Inode(ref inode) => inode.borrow().ino,
            Found::Lower { ino, .. } => ino as u64,
        }
    }

    pub fn mode(&self) -> u32 {
        match *self {
            Found::Inode(ref inode) => inode.borrow().mode(),
            Found::Lower { ino, .. } => perm(dinode(ino).stat.perm).mode,
        }
    }

    pub fn is_dir(&self) -> bool {
        match *self {
            Found::Inode(ref inode) => is_dir(inode),
            Found::Lower { ty, .. } => ty == S_IFDIR,
        }
    }

    /// Where it points, if it is a symlink, an image symlink's target
    /// borrowed, not copied: inlined into the walk as `lookup_one` is, for
    /// each name on the way.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn target(&self) -> Option<Cow<'static, [u8]>> {
        match *self {
            Found::Inode(ref inode) => match &inode.borrow().body {
                Body::Symlink(t) => Some(t.clone()),
                _ => None,
            },
            Found::Lower { ino, ty, .. } => {
                (ty == S_IFLNK).then(|| FS.get().lower.target(dinode(ino)).into())
            }
        }
    }
}

/// Where a name is in a directory, or would go, as a lookup found it, so
/// that naming or unnaming it there needs no search of the metadata again.
/// The metadata never changes, so a spot stays good while other names come
/// and go.
#[derive(Clone, Copy)]
enum Spot {
    /// Among the names the program added, or, in neither, to be.
    Upper,
    /// The metadata's child `at`: this name's, there or removed.
    Lower(u32),
}

/// What lookups keep to go faster: a cache, which nothing else reads.
struct Lookup {
    /// The image directories made last, held a while, and the last's
    /// place: fts (rm -rf, find) opens each directory it reads twice, the
    /// first fd closed before the second, and a directory none holds is
    /// freed (rm conda +4% made again).
    recent: ([Option<InodeRef>; 16], usize) = ([const { None }; 16], 0),
    /// The image name last looked up in a directory none holds, by its
    /// dinode's index in the metadata (`HINTS_LEN` of them, a dinode the
    /// one at its index modulo that): its dinode and the name's position.
    hints: [(u32, u32); HINTS_LEN] = [(0, 0); HINTS_LEN],
}

static LOOKUP: Global<Lookup> = Global::new(Lookup { .. });
const HINTS_LEN: usize = 256;

/// `dir`'s entry `name` and its spot: the program's, else the metadata's,
/// by binary search there (its inode made only when a call needs one:
/// `Found`); none if `dir` is no directory of the tree (a /proc one the
/// kernel makes, or no directory). One borrow of `dir`, if it has an
/// inode; else its dinode, read in place, as the image has it.
/// Inlined into the walk: its answer returned through memory cost a walk
/// about 40 instructions (rm conda +1.3%). Not in a debug build, whose
/// kernel has little room (inlined, it took 10 KB more of it).
#[cfg_attr(not(debug_assertions), inline(always))]
fn lookup_one(dir: &Found, name: &[u8]) -> Option<(Spot, Option<Found>)> {
    let key = key(name);
    let mut n;
    let (first, children, d, hint) = match *dir {
        Found::Inode(ref inode) => {
            n = inode.borrow_mut();
            let Inode { stat, body: Body::Dir(d), .. } = &mut *n else { return None };
            let added = d.changes.as_ref().and_then(|c| c.added.get(&(key, name) as &dyn Named));
            if let Some(inode) = added {
                return Some((Spot::Upper, Some(Found::Inode(inode.clone()))));
            }
            let children = d.lower_dentries(stat);
            let Dir { first, hint, changes } = d;
            (*first, children, changes.as_deref(), hint)
        }
        Found::Lower { ino, .. } if dir.is_dir() => {
            let (of, hint) = &mut LOOKUP.get().hints[ino as usize % HINTS_LEN];
            if *of != ino {
                (*of, *hint) = (ino, u32::MAX);
            }
            let dinode = dinode(ino);
            (dinode.off, FS.get().lower.children(dinode), None, hint)
        }
        Found::Lower { .. } => return None,
    };
    let meta: &'static Meta = &FS.get().lower;
    let at = match children.get(*hint as usize).filter(|e| meta.order(e, key, name).is_eq()) {
        Some(_) => Ok(*hint as usize),
        None => meta.search(children, name),
    };
    let Ok(at) = at else { return Some((Spot::Upper, None)) };
    let spot = Spot::Lower(at as u32);
    if d.is_some_and(|c| c.is_gone(at)) {
        return Some((spot, None));
    }
    *hint = at as u32;
    let e = &children[at];
    Some((spot, Some(found_dinode(e.ino(), first + at as u32, e.ty()))))
}

/// The metadata's dinode `ino`, of type `ty`, found by `dentry` (or
/// UNSEARCHED): its inode if one lives, else itself.
fn found_dinode(ino: u32, dentry: u32, ty: u32) -> Found {
    match FS.get().inodes[ino as usize] {
        Some(p) => Found::Inode(alive(p)),
        None => Found::Lower { ino, dentry, ty },
    }
}

/// Give `inode` the name `bytes` in `dir`, free at `spot`: `dir` its
/// parent now (a file's: the directory that last named it), its count of
/// names one more for a directory's "..", its time now.
fn name_it(dir: &InodeRef, bytes: &[u8], spot: Spot, inode: InodeRef) {
    inode.borrow_mut().name = Name::In { dir: dir.clone(), dentry: Cell::new(UNSEARCHED) };
    // A change, so an image directory's kept (`change`).
    let mut n = change(dir);
    n.stat.mtime = crate::time::realtime_ns();
    if is_dir(&inode) {
        n.stat.nlink += 1;
    }
    let Inode { stat, body: Body::Dir(d), .. } = &mut *n else { unreachable!("a directory") };
    let ino = inode.borrow().ino;
    match spot {
        // Its own image name (renamed away and back): there again, its
        // inode still in `Fs.inodes`, as an inode with no names left isn't linked.
        Spot::Lower(at) if d.lower_dentries(stat)[at as usize].ino() as u64 == ino => {
            d.set_gone(stat.size as usize, at as usize, false)
        }
        _ => {
            drop(d.changes.get_or_insert_default().added.insert((key(bytes), bytes.into()), inode))
        }
    }
}

/// Take away `dir`'s name `name`, at `spot`, which names a directory if
/// `is_dir`: its time now.
fn unname(dir: &InodeRef, name: &[u8], spot: Spot, is_dir: bool) {
    let mut n = change(dir); // as name_it's
    n.stat.mtime = crate::time::realtime_ns();
    if is_dir {
        n.stat.nlink -= 1;
    }
    let Inode { stat, body: Body::Dir(d), .. } = &mut *n else { unreachable!("a directory") };
    match spot {
        Spot::Lower(at) => d.set_gone(stat.size as usize, at as usize, true),
        _ => drop(d.changes.as_mut().unwrap().added.remove(&(key(name), name) as &dyn Named)),
    }
}

/// Whether `inode` has a name in the tree: a parent, or it is the root.
pub fn has_name(inode: &InodeRef) -> bool {
    !matches!(inode.borrow().name, Name::None)
}

/// Its parent; the root's, or one never named, itself.
pub fn parent(inode: &InodeRef) -> InodeRef {
    let Name::In { dir: parent, .. } = &inode.borrow().name else { return inode.clone() };
    parent.clone()
}

// ## Path walks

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
    spot: Result<Spot>,
    /// What it names, if anything.
    pub found: Option<Found>,
}

impl Walk<'_> {
    /// The inode of what it names, if anything, made if none lives.
    pub fn inode(&self) -> Option<InodeRef> {
        Some(self.found.clone()?.into_inode(&self.dir))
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
        let (spot, found) = match name {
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
                Some((spot, Some(found))) => (Ok(spot), Some(found)),
                // Not there: in /proc, a process's directory; in
                // /proc/self, the running process's file (`lookup_proc`).
                Some((spot, None)) => match pseudo::proc_which(dir.ino()) {
                    Some(at) => (Err(EPERM), Some(Found::Inode(pseudo::lookup_proc(at, name)?))),
                    None => (Ok(spot), None),
                },
                // None: `dir` is no `Body::Dir`: a process's directory,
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
            // A lookup's trailing slash wants a directory (`inode_at` follows
            // then); a name to change leaves it to its call (unlink's and
            // rename's `no_dir`; the others ignore it, unlike Linux).
            if follow && path.ends_with(b"/") && found.as_ref().is_some_and(|f| !f.is_dir()) {
                return Err(ENOTDIR);
            }
            return last(Walk { dir, name, spot, found });
        } else {
            dir = found.ok_or(ENOENT)?;
        }
    }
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
    if crate::hypercall::CALLS.get().logging && matches!(walked, Err(ENOENT)) && logged() {
        missing!("{}", path.escape_ascii());
    }
    walked
}

/// The program at `path`, from the cwd, its symlinks followed, and where
/// it is (`ExecName`): a program exec runs.
pub fn program_at(path: &[u8]) -> Result<Program> {
    walk_at(AT_FDCWD as u64, path, true, |w| {
        let file = w.inode().ok_or(ENOENT)?;
        // Where exec found it: none for a name the kernel makes (/proc's).
        let dir = w.spot.is_ok().then(|| w.dir().into_owned());
        let name = dir.map(|dir| ExecName { dir, name: w.name.into() });
        Ok(Program { file, name })
    })
}

/// The file a path argument names, relative to `dirfd`, its last symlink
/// followed if `follow` or a trailing slash wants a directory.
pub fn inode_at(dirfd: u64, path: &[u8], follow: bool) -> Result<InodeRef> {
    walk_at(dirfd, path, follow || path.ends_with(b"/"), inode_of)
}

/// What a path argument names, as `inode_at` finds it, its inode not made:
/// for a call that reads its dinode.
pub fn found_at(dirfd: u64, path: &[u8], follow: bool) -> Result<Found> {
    walk_at(dirfd, path, follow || path.ends_with(b"/"), found_of)
}

/// Where `path` ends, relative to `dirfd`, a symlink there not followed:
/// for a call that changes the name, all of them but unlinkat's through one
/// copy of the walk (`nameless`), where a closure each made 4 to 6 KB of
/// text each. The lookups keep their own, `walk` inlined into them.
pub fn walk_to(dirfd: u64, path: &[u8]) -> Result<Walk<'_>> {
    Ok(Walk { name: last_name(path), ..walk_at(dirfd, path, false, nameless)? })
}

/// As `walk_to`, from `start`.
pub fn walk_from(start: Found, path: &[u8]) -> Result<Walk<'_>> {
    Ok(Walk { name: last_name(path), ..walk(start, path, false, &mut 0, nameless)? })
}

/// `inode`, if it is a directory.
pub fn as_dir(inode: InodeRef) -> Result<InodeRef> {
    if is_dir(&inode) { Ok(inode) } else { Err(ENOTDIR) }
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

/// A walk's end but its name, which, no symlink at the end followed, is
/// the path's own (`last_name`).
fn nameless(w: Walk) -> Result<Walk<'static>> {
    Ok(Walk { name: &[], dir: w.dir, spot: w.spot, found: w.found })
}

/// The last name in `path`, as `walk` takes it: the slashes at the end
/// aside ("" for "/"). A dot name (".", "..", "") is never made or
/// moved: the walk ends there with `found` set and `spot` EINVAL, so
/// `free` gives EEXIST (create, link) and `rename`/`remove` stop at
/// `spot` before the name is used (dirs.rs's `dots`).
fn last_name(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').find(|name| !name.is_empty()).unwrap_or_default()
}

// ## Changing names

/// A new inode at the walk's last name: EEXIST if something is there (as
/// ".", "..", and "/" are).
pub fn create(w: &Walk, mode: u32, body: Body) -> Result<InodeRef> {
    // Free first: a new inode takes an inode number and reads the clock.
    let spot = free(w)?;
    // The creator's, its group the directory's if that is set-group-ID
    // (and so is a directory made in it), as Linux's: Postfix's delivery
    // creates a mailbox as its recipient, then checks it is theirs.
    let dir = w.dir();
    let (cred, of_dir) = (crate::process::ucred(), dir.borrow().perm());
    let inherit = of_dir.mode & S_ISGID != 0;
    let gid = if inherit { of_dir.gid } else { cred.gid };
    let sgid = if inherit && mode & S_IFMT == S_IFDIR { S_ISGID } else { 0 };
    let inode = new_owned(Perm { mode: mode | sgid, uid: cred.uid, gid }, body);
    name_it(&dir, w.name, spot, inode.clone());
    Ok(inode)
}

/// Remove the walk's last name: a directory (which must be empty) if
/// `want_dir`, anything else otherwise.
pub fn remove(w: &Walk, want_dir: bool) -> Result<()> {
    // An image file none holds, its last name going: nothing of it but the
    // name changes, so no inode is made (rm conda's unlinks: 23% of them).
    if let Some(found @ &Found::Lower { ino, .. }) = w.found.as_ref()
        && !want_dir
        && !found.is_dir()
        && dinode(ino).stat.nlink == 1
    {
        unname(&w.dir(), w.name, w.spot?, false);
        return Ok(());
    }
    let inode = &w.inode().ok_or(ENOENT)?;
    let spot = w.spot?;
    // Its mode says its body: a name a walk may change is the tree's.
    let dir = is_dir(inode);
    match (dir, want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        (true, true) if inode.borrow().names(None)?.next().is_some() => return Err(ENOTEMPTY),
        _ => {}
    }
    unname(&w.dir(), w.name, spot, dir);
    let mut n = inode.borrow_mut();
    // A directory has one name, whatever its count says: none now. Its
    // last name gone, an upper image inode's slot lets go of it: it lives
    // while held, and a change through an fd takes no count again (`make_upper`).
    n.stat.nlink = if dir { 0 } else { n.stat.nlink - 1 };
    if n.stat.nlink > 0 {
        n.make_upper();
    } else if core::mem::take(&mut n.upper) {
        // SAFETY: the count `make_upper` added; `inode` holds another, so this
        // doesn't free it.
        unsafe { Rc::decrement_strong_count(Rc::as_ptr(inode)) };
    }
    Ok(())
}

/// A new name for `inode`, the walk's last.
pub fn link(inode: &InodeRef, w: &Walk) -> Result<()> {
    let spot = free(w)?;
    if is_dir(inode) {
        return Err(EPERM);
    }
    // One whose names are all gone, though open, stays gone, as on Linux
    // (no O_TMPFILE here).
    if inode.borrow().stat.nlink == 0 {
        return Err(ENOENT);
    }
    name_it(&w.dir(), w.name, spot, inode.clone());
    change(inode).stat.nlink += 1;
    Ok(())
}

/// Move the name `from` walked to, to `to`'s, replacing what is there
/// unless `noreplace` (EEXIST). Both spots stay good across the change
/// (`Spot`).
pub fn rename(from: &Walk, to: &Walk, noreplace: bool) -> Result<()> {
    let inode = from.inode().ok_or(ENOENT)?;
    let (old, new) = (from.spot?, to.spot?);
    if removed(&to.dir) {
        return Err(ENOENT);
    }
    let (from_dir, to_dir) = (from.dir(), to.dir());
    let moves_dir = is_dir(&inode);
    if moves_dir && under(&to_dir, &inode) {
        return Err(EINVAL);
    }
    match &to.found {
        Some(_) if noreplace => return Err(EEXIST),
        Some(existing) if existing.ino() == inode.borrow().ino => return Ok(()),
        Some(_) => remove(to, moves_dir)?,
        None => {}
    }
    unname(&from_dir, from.name, old, moves_dir);
    name_it(&to_dir, to.name, new, inode);
    Ok(())
}

/// The spot of the walk's last name, if it names nothing, in a directory
/// that has a name itself (ENOENT, as Linux's, in one removed: a name made
/// there, holding it as its parent, would never be freed).
fn free(w: &Walk) -> Result<Spot> {
    if w.found.is_some() {
        return Err(EEXIST);
    }
    if removed(&w.dir) {
        return Err(ENOENT);
    }
    w.spot
}

/// Whether `dir` is a directory removed (rmdir counts its names 0).
fn removed(dir: &Found) -> bool {
    matches!(dir, Found::Inode(dir) if dir.borrow().stat.nlink == 0)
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

// ## Names' syscalls

pub fn readlinkat(dirfd: u64, path: u64, buf: u64, len: u64) -> Result<u64> {
    let name = user::path(path)?;
    // A trailing slash follows the link, as for any lookup (`found_at`),
    // an fd's too: to its file, no link.
    let target = found_at(dirfd, name, false)?.target().ok_or(EINVAL)?;
    let n = target.len().min(len as usize);
    user::bytes_mut(buf, n)?.copy_from_slice(&target[..n]);
    Ok(n as u64)
}

pub fn mkdirat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let mode = S_IFDIR | fd::umasked(mode as u32);
    walk_arg(dirfd, user::path(path)?, |w| create(w, mode, Body::Dir(Dir::default())))?;
    Ok(0)
}

/// A named pipe (valgrind's vgdb), or an empty regular file (Python's
/// os.mknod).
pub fn mknodat(dirfd: u64, path: u64, mode: u64) -> Result<u64> {
    let mode = mode as u32;
    // A FIFO, or an empty regular file (of type 0 too: Python's
    // os.mknod(path) asks so).
    let (ty, body) = match mode & S_IFMT {
        S_IFIFO => (S_IFIFO, Body::Fifo(crate::pipe::Pipe::new())),
        0 | S_IFREG => (S_IFREG, Body::EMPTY_FILE),
        _ => return Err(missing!(EPERM, "mknod of a device or a socket")),
    };
    let mode = ty | fd::umasked(mode);
    walk_arg(dirfd, user::path(path)?, |w| create(w, mode, body))?;
    Ok(0)
}

pub fn symlinkat(target: u64, dirfd: u64, path: u64) -> Result<u64> {
    let target = user::path(target)?;
    let link = Body::Symlink(target.to_vec().into());
    walk_arg(dirfd, user::path(path)?, |w| create(w, S_IFLNK | 0o777, link))?;
    Ok(0)
}

pub fn linkat(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    let follow = flags as u32 & AT_SYMLINK_FOLLOW != 0;
    let inode = inode_at(olddirfd, user::path(old)?, follow)?;
    // /proc's files and objects (a pipe's end, through /proc/self/fd/N)
    // are no file of the tree: as on Linux, another file system. Named
    // in a directory, a pipe's write end would stay open for good.
    if !has_name(&inode) {
        return Err(EXDEV);
    }
    walk_arg(newdirfd, user::path(new)?, |w| link(&inode, w))?;
    Ok(0)
}

pub fn unlinkat(dirfd: u64, path: u64, flags: u64) -> Result<u64> {
    let path = user::path(path)?;
    let slashed = path.ends_with(b"/");
    // Its own copy of the walk, rather than `walk_to`: rm conda's
    // 21,806 unlinks.
    let remove = |w: Walk| {
        if slashed {
            no_dir(&w)?;
        }
        self::remove(&w, flags as u32 & AT_REMOVEDIR != 0)
    };
    walk_at(dirfd, path, false, remove)?;
    Ok(0)
}

/// renameat with flags: RENAME_NOREPLACE fails on an existing target.
pub fn renameat2(olddirfd: u64, old: u64, newdirfd: u64, new: u64, flags: u64) -> Result<u64> {
    if flags as u32 & !RENAME_NOREPLACE != 0 {
        return Err(missing!(EINVAL, "renameat2's flags {flags:#x}"));
    }
    let noreplace = flags as u32 & RENAME_NOREPLACE != 0;
    let (old, new) = (user::path(old)?, user::path(new)?);
    // A trailing slash on either name asks a directory of what moves.
    let slashed = old.ends_with(b"/") || new.ends_with(b"/");
    let rename = |from: &Walk| {
        if slashed {
            no_dir(from)?;
        }
        walk_arg(newdirfd, new, |to| self::rename(from, to, noreplace))
    };
    walk_arg(olddirfd, old, rename)?;
    Ok(0)
}

/// Walk a path argument, read, to its last name, a symlink there not
/// followed: what a call that changes the name takes (`walk_to`). Lent,
/// not moved out of the `Result`: moved, the walk's end is copied whole.
fn walk_arg<T>(dirfd: u64, path: &[u8], last: impl FnOnce(&Walk) -> Result<T>) -> Result<T> {
    walk_to(dirfd, path).as_ref().map_err(|&e| e).and_then(last)
}

/// ENOTDIR for a name to change that a trailing slash asks a directory of
/// but names something else (a link to one too, not followed), as
/// Linux's: `unlink("file/")` would remove the file. Asked only with a
/// slash: is_dir reads an image file's dinode.
fn no_dir(w: &Walk) -> Result<()> {
    let other = w.found.as_ref().is_some_and(|f| !f.is_dir());
    if other { Err(ENOTDIR) } else { Ok(()) }
}

// ## Changing metadata

/// Sets a file's modification time (the only time kept; make and tar -x
/// count on it): `times` is two timespecs, access then modification, or
/// NULL for now. The file must exist (busybox's touch creates it on
/// ENOENT). A NULL path is `dirfd` itself (futimens), as an empty one
/// with AT_EMPTY_PATH is.
pub fn utimensat(dirfd: u64, path: u64, times: u64, flags: u64) -> Result<u64> {
    let inode = match path {
        0 => target_of(dirfd)?,
        _ => target_at(dirfd, path, flags)?,
    };
    let (secs, nsec) = match times {
        0 => (0, UTIME_NOW as i64),
        _ => {
            // The second timespec: modification. Past the address space's
            // top it wraps, to no address here (EFAULT), as utimes's.
            let second = times.wrapping_add(size_of::<timespec>() as u64);
            let t: timespec = user::read_struct(second)?;
            (t.tv_sec, t.tv_nsec)
        }
    };
    let mut n = change(&inode);
    // On the whole i64: one past 32 bits is no UTIME_* (Linux's EINVAL,
    // taken here).
    match nsec {
        ns if ns == UTIME_OMIT as i64 => {}
        ns if ns == UTIME_NOW as i64 => n.stat.mtime = crate::time::realtime_ns(),
        _ => n.stat.mtime = secs.saturating_mul(SEC as i64).saturating_add(nsec), // clamped, as Linux's
    }
    Ok(0)
}

/// utimes: utimensat's with timevals, at the working directory, no
/// UTIME_* (bullseye's apt sets the time of what it fetched so).
pub fn utimes(path: u64, times: u64) -> Result<u64> {
    let inode = inode_at(AT_FDCWD as u64, user::path(path)?, true)?;
    let mtime = match times {
        0 => crate::time::realtime_ns(),
        // The second timeval: modification. Past the address space's top
        // it wraps, to 0 too, which is no address here, not "no times".
        _ => {
            let second = times.wrapping_add(size_of::<timeval>() as u64);
            crate::time::timeval(second)?.ok_or(EFAULT)? as i64
        }
    };
    change(&inode).stat.mtime = mtime;
    Ok(0)
}

/// A symlink's mode can't change: EOPNOTSUPP, as Linux's (GNU tar -x
/// ignores it).
pub fn chmod(inode: &InodeRef, mode: u64) -> Result<u64> {
    let mut n = change(inode);
    let perm = n.perm();
    if perm.mode & S_IFMT == S_IFLNK {
        return Err(EOPNOTSUPP);
    }
    n.set_perm(Perm { mode: (perm.mode & S_IFMT) | (mode as u32 & 0o7777), ..perm });
    Ok(0)
}

/// No permission checks, as for root; -1 leaves an id as it is.
pub fn chown(inode: &InodeRef, uid: u64, gid: u64) -> Result<u64> {
    let mut n = change(inode);
    let mut perm = n.perm();
    for (id, new) in [(&mut perm.uid, uid as u32), (&mut perm.gid, gid as u32)] {
        if new != u32::MAX {
            *id = new;
        }
    }
    n.set_perm(perm);
    Ok(0)
}

/// The file at `path` from `dirfd` under the *at flags: a symlink there
/// followed but with AT_SYMLINK_NOFOLLOW, and with AT_EMPTY_PATH and no
/// path, `dirfd`'s own (`target_of`).
pub fn target_at(dirfd: u64, path: u64, flags: u64) -> Result<InodeRef> {
    let flags = flags as u32;
    let path = user::path(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return target_of(dirfd);
    }
    inode_at(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)
}

/// The file `fd` is open to: its inode, or for an object one made for the
/// call (`as_inode`).
pub fn target_of(fd: u64) -> Result<InodeRef> {
    Ok(as_inode(fd::file(fd)?))
}

// ## Paths from inodes

/// Where exec found a program: its directory and its name there, for
/// /proc/self/exe, made only when read (Linux's
/// `d_path` of its `exe_file`): a hard-linked program reads by the name it
/// was run by (busybox's applets), symlinks resolved.
pub struct ExecName {
    dir: InodeRef,
    name: Box<[u8]>,
}

/// A program exec runs.
pub struct Program {
    pub file: InodeRef,
    /// Where exec found it (none through /proc/self/fd).
    pub name: Option<ExecName>,
}

/// The absolute path of an inode, from its parents: a loop up them, not a
/// call a level (the kernel's one stack has no guard below it).
pub fn path_of(inode: &InodeRef) -> Vec<u8> {
    // Each named inode from this one up, with room for a library's path at
    // once: maps prints one for each file mapped.
    let mut named = Vec::with_capacity(8);
    let mut inode = inode.clone();
    let root = fd::root_dir();
    loop {
        let parent = parent(&inode);
        if Rc::ptr_eq(&parent, &inode) || Rc::ptr_eq(&inode, &root) {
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
        push_name(&mut path, inode);
    }
    path
}

/// Appends `inode`'s name in its parent, where it was made or last moved
/// to; its name there may be gone (removed, though open or still linked
/// elsewhere).
fn push_name(path: &mut Vec<u8>, inode: &InodeRef) {
    let n = inode.borrow();
    let Name::In { dir, dentry } = &n.name else { unreachable!("named: it has a parent") };
    let p = dir.borrow();
    let Body::Dir(d) = &p.body else { unreachable!("a parent is a directory") };
    let lower = d.lower_dentries(&p.stat);
    // Found by no dentry yet (an ancestor made by `Found::into_dir`, a
    // "..", a name the program gave): its image name here, by one scan,
    // kept as its dentry, or NO_DENTRY for none, so each is scanned for
    // once, at its first print. A `Cell`: the walk below borrows
    // the parent's inodes, this one among them if it was renamed there.
    let scan = || lower.iter().position(|e| e.ino() as u64 == n.ino);
    if dentry.get() == UNSEARCHED {
        dentry.set(scan().map_or(NO_DENTRY, |at| d.first + at as u32));
    }
    // Where its dentry is among the image names here.
    let at = (dentry.get() != NO_DENTRY).then(|| (dentry.get() - d.first) as usize);
    let gone = match (at, &d.changes) {
        (Some(at), Some(changes)) => changes.is_gone(at),
        _ => false,
    };
    let name = at.and_then(|at| lower.get(at)).filter(|_| !gone).map(|e| FS.get().lower.name(e));
    // Named here since, or that name gone: another name here for it.
    let walk = || d.list(lower, None).find(|&(_, ino, _)| ino == n.ino).map(|(name, ..)| name);
    path.extend_from_slice(name.or_else(walk).unwrap_or(b"(deleted)"));
}

/// A program's path (/proc/self/exe), " (deleted)" after it once its names
/// are all gone; by its inode's (`path_of`) if exec found it nowhere.
pub fn program_path(Program { file, name }: &Program) -> Vec<u8> {
    let Some(name) = name else { return path_of(file) };
    let mut path = path_of(&name.dir);
    if path.len() > 1 {
        path.push(b'/');
    }
    path.extend_from_slice(&name.name);
    if file.borrow().stat.nlink == 0 {
        path.extend_from_slice(b" (deleted)");
    }
    path
}
