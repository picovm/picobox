//! The file system: one in-memory tree that starts as the image (the
//! image's metadata, which merges its layers, at abi's `META`) and is
//! filled in lazily. A directory is its names in the metadata, read in
//! place, under the program's changes to them (`Dir`). A lookup finds one
//! name (`lookup_one`), and a call makes the vnode only if it wants it
//! (`Found`). A file's data is its pages, which stay a layer's until the
//! file's first change copies them into RAM's frames (`Pages`). Deleting
//! just removes the name, so the guest writes no whiteouts, and since the
//! tree lives in guest memory, a fork of the VM copies it too.
//!
//! Sections, in order:
//! - The tree's types: `Vnode`, `Body`, `Dir` and its changes, `Pages`.
//! - The tree and its vnodes: the image's metadata, the vnode table, made
//!   and dropped vnodes, their permissions.
//! - A file's data: its pages, read and written.
//! - Lookup: `Found`, one name in a directory, and the lookup caches.
//! - Path walks: `WalkEnd`, and the paths a call names.
//! - Changing names: create, remove, link, rename.
//! - Names' syscalls: `readlinkat`, `mkdirat`, `mknodat`, `symlinkat`,
//!   `linkat`, `unlinkat`, `renameat2`.
//! - Changing metadata: `chmod`, `chown`, and the times.
//! - Paths from vnodes: `path_of`, and a program's path.
use crate::file::as_vnode;
use crate::frame::{self, PAGE};
use crate::pseudo::{self, ProcNode};
use crate::time::SEC;
use crate::{Result, Unchecked, fd, user};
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
use picobox_image::meta::{self, Dirent, MAX_SYMLINKS, Meta, Perm, Stat, key};

// ## The tree's types

pub type VnodeRef = Rc<RefCell<Vnode>>;

pub struct Vnode {
    pub ino: u64,
    /// What stat says of it; an image file's vnode copies it from its image
    /// inode. It holds the mode and ids (by their index in `Fs.perms`); the
    /// count of names (for a directory: its name, its ".", and each
    /// subdirectory's ".."); the last change (written, truncated, or, for a
    /// directory, a name added or removed; atime and ctime say the same); a
    /// file's or a symlink's length; and a directory's count of image
    /// children as its image inode has it (none for a new one), which isn't
    /// read here (`Dir.image` holds them).
    pub stat: Stat,
    /// Where its name is (`Name`).
    name: Name,
    /// Whether its slot in `Fs.image_vnodes` holds a count of it too, so
    /// that it lives on. It is set when an image file's vnode first changes
    /// (`pin`), a change to a directory's names or time included, and lasts
    /// until its last name goes. The flag is here, not in the slot, because
    /// a slot is a pointer, 8 bytes, with no room but a tag in its low bits.
    pinned: bool,
    pub body: Body,
}

// A vnode's `Rc` block (its two counts, then the vnode) stays in the
// heap's 128-byte class: a vnode is made per file looked up.
const _: () = assert!(2 * size_of::<usize>() + size_of::<RefCell<Vnode>>() <= 128);

pub enum Body {
    // The tree's own: a file, a symlink, a directory.
    File(Pages),
    /// Its target: an image symlink's borrowed from the metadata, not copied.
    Symlink(Cow<'static, [u8]>),
    Dir(Dir),
    // Answered by the kernel as each is read or written.
    /// A device, by its number (`st_rdev`, `pseudo::dev_read`, `dev_write`).
    Dev(u32),
    /// A file of /proc the kernel answers when it is used (/proc/self's for
    /// the process using it).
    Proc(ProcNode),
    // Names for a live anon file, which an open or a connect reaches.
    /// A named pipe (mknod, mkfifo): opening it gives an end of its pipe.
    Fifo(crate::pipe::PipeRef),
    /// /dev/pts/N: opening it gives its terminal end.
    Terminal(alloc::rc::Weak<RefCell<crate::pty::Pty>>),
    /// A Unix socket's name (bind's): connects find the socket through it,
    /// wherever the name goes (renamed, linked); a closed one's is dead.
    Socket(alloc::rc::Weak<RefCell<crate::socket::Socket>>),
    /// /proc/self/fd/N followed, where N's file is one that no path names
    /// (a pipe, a socket, an eventfd, an epoll: `file::Backing`, Linux's
    /// anonymous inode). Such a file has no vnode, so one is made for the
    /// walk, which must end at a vnode (`anon_vnode`).
    Anon(crate::file::OpenFileRef),
}

impl Body {
    /// A regular file with no pages yet.
    pub const EMPTY_FILE: Body = Body::File(Pages::Ram(Vec::new()));
}

/// Where a vnode's name is. It is the root's; or in a directory, given by
/// its parent (`dir`) and the place, among the parent's image names, of
/// the dirent it was first found by; or none (never named: an anon file's,
/// /proc's, shared anonymous memory's). The place is UNSEARCHED while none
/// is known yet (for an ancestor, a "..", or a name the program gave, until
/// its first print looks among the parent's image names: `push_name`), and
/// NO_DIRENT once that search found none. A directory's parent is exact; a
/// file's is one directory that names it, for printing its path
/// (a known difference from Linux). The parent is held, so that a directory freed when
/// nothing holds it is never a parent that is gone. While that name is one
/// of the parent's names and not gone, it is the vnode's name, so the
/// vnode's path (`path_of`) needs no walk of the parent's names.
enum Name {
    Root,
    In { dir: VnodeRef, dirent: Cell<u32> },
    None,
}

/// `Name::In`'s dirent not looked for yet.
const UNSEARCHED: u32 = u32::MAX - 1;
/// `Name::In`'s dirent once looked for and not found: no image name's.
const NO_DIRENT: u32 = u32::MAX;

/// A directory: its children in the metadata (sorted by name and read in
/// place: `Vnode::image_dirents`; their vnodes, once made, are in
/// `Fs.image_vnodes`), and the program's changes, made only when first
/// needed so that a vnode stays in a 128-byte block.
#[derive(Default)]
pub struct Dir {
    /// Its children in the metadata, read in place.
    image: &'static [Dirent],
    /// The image name last looked up, by position: looked up again first.
    hint: u32,
    changes: Option<Box<Changes>>,
}

#[derive(Default)]
struct Changes {
    /// The image's names removed, by position.
    gone: Vec<bool>,
    /// The names it added, each with its key (`meta::key`), ordered as
    /// the metadata's dirents are: an image name here is gone from the
    /// image's, and names another vnode.
    added: BTreeMap<(u64, Box<[u8]>), VnodeRef>,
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

/// The tuple's own order, as `Borrow` requires, which is also the names'
/// order (the metadata's). Names hold no zero byte, so two names of up to
/// eight bytes with one key are the same name.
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

/// A borrowed name and its key as a key of `Changes.added`, which is
/// looked up by `dyn Named`, so no name is copied.
fn as_named<'a>(name: &'a (u64, &'a [u8])) -> &'a (dyn Named + 'a) {
    name
}

impl<'a> core::borrow::Borrow<dyn Named + 'a> for (u64, Box<[u8]>) {
    fn borrow(&self) -> &(dyn Named + 'a) {
        self
    }
}

impl Dir {
    /// A directory whose added names are `names` (/proc/self/fd's as it is
    /// read; /proc's processes, beside its names in the metadata).
    pub fn of(names: impl Iterator<Item = (Box<[u8]>, VnodeRef)>) -> Dir {
        // Inserted one by one: `collect` sorts first, and its sort was 19 KB of text.
        let mut changes = Box::<Changes>::default();
        changes.added.extend(names.map(|(name, vnode)| ((key(&name), name), vnode)));
        Dir { changes: Some(changes), ..Dir::default() }
    }

    /// Mark the image name at `at` as removed, or as there again. It is
    /// inlined so that `gone` is a constant in each caller: `rm -rf` of an
    /// image's conda cache ran 0.9% fewer kernel instructions (`#[inline]`
    /// left it a call).
    #[inline(always)]
    fn set_gone(&mut self, at: usize, gone: bool) {
        let changes = self.changes.get_or_insert_default();
        changes.gone.resize(self.image.len(), false);
        changes.gone[at] = gone;
    }

    /// Its names in order, after `after` (`image` is its vnode's image
    /// names): each one's name, number, and type (the mode's `S_IFMT`
    /// bits). An image name's come from its dirent, so no vnode is made.
    pub fn list<'a>(
        &'a self,
        image: &'static [Dirent],
        after: Option<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], u64, u32)> + use<'a> {
        let meta: &'static Meta = &FS.get().image;
        let of_image = move |e: &'static Dirent| (meta.name(e), e.ino() as u64, e.ty());
        // The image's names past `after`: from the one after it, or from
        // where it would be if it isn't one of them.
        let skip = match after.map(|name| meta.search(image, name)) {
            None => 0,
            Some(Ok(at)) => at + 1,
            Some(Err(at)) => at,
        };
        // With no changes, the image's names alone, as one slice, rather than
        // each passing through a merge with nothing (maps -7.8%, rm conda
        // -3.7%).
        let unchanged = if self.changes.is_none() { &image[skip..] } else { &[] };
        let after = after.map(|name| (key(name), name));
        let after =
            after.as_ref().map_or(Bound::Unbounded, |after| Bound::Excluded(as_named(after)));
        // Else the image's names not gone, merged with the added ones.
        let mut merged = self.changes.as_deref().map(|c| {
            let kept = (skip..image.len()).filter(move |&i| !c.is_gone(i));
            let added = c.added.range::<dyn Named, _>((after, Bound::Unbounded));
            (kept.map(move |i| &image[i]).peekable(), added.peekable())
        });
        let merged = core::iter::from_fn(move || {
            let (image, added) = merged.as_mut()?;
            let from_image = match (image.peek(), added.peek()) {
                (None, None) => return None,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(e), Some(((key, name), _))) => meta.order(e, *key, name).is_lt(),
            };
            if !from_image {
                let ((_, name), vnode) = added.next().unwrap();
                let n = vnode.borrow();
                return Some((&name[..], n.ino, n.mode() & S_IFMT));
            }
            Some(of_image(image.next().unwrap()))
        });
        unchanged.iter().map(of_image).chain(merged)
    }
}

/// A regular file's contents, in frames, which mappings of the file map
/// too. A file from the image is its pages there (its own, because
/// conversion page-aligns every file), never written (I1:
/// `docs/files.md`), until its first change copies it into frames from
/// RAM; a new file's frames are RAM's from the start. A file is one or the
/// other, never both. Its frames are freed when it is deleted (shared
/// anonymous memory's when its last mapping goes); its image pages never
/// are. A page's bytes past the end are zeros, and a page it has none of
/// reads as zeros. Its length is its vnode's (`stat.size`), which the
/// vnode's methods below read and write.
pub enum Pages {
    /// Still the image's: its pages in the image from this one, as many as
    /// its size has.
    Image(u32),
    /// Each page's frame, if it has one. Frame 0 is never a page's (it is
    /// below the kernel's stack), so the option takes no room.
    Ram(Vec<Option<NonZeroU64>>),
}

// ## The tree and its vnodes

/// The tree (`init`).
struct Fs {
    /// The image's metadata, at abi's `META`.
    image: Meta<'static> = Meta::EMPTY,
    next_ino: u64 = 0,
    /// Each distinct (mode, uid, gid) a vnode has, by index: the image's
    /// (its metadata's perms, copied at boot), then those a program made.
    perms: Vec<Perm> = Vec::new(),
    /// The vnodes made of the image's inodes, by their index in the
    /// metadata, which is their number (slot 0, no inode, is unused). Each
    /// is there while it lives, so that a name's lookup finds the one vnode
    /// of its file (a hard link's names are one image inode). A vnode lives
    /// while it is held (open, mapped, a cwd, a child's parent, one of
    /// `Lookup.recent`) or changed from the image's (`pin`: a directory's
    /// names too). Any other is freed when its last holder lets go, clearing
    /// its slot (`Vnode`'s `Drop`), and made again by the next lookup. The
    /// slots are pointers to the vnodes, which are on the heap; the table
    /// itself is off the heap, at abi's IMAGE_VNODES, which the host zeroed,
    /// so a slot reads `None` (zero) until written, and a page of slots
    /// never written is never backed.
    image_vnodes: &'static mut [Slot],
}

// No files until boot's.
static FS: Unchecked<Fs> = Unchecked::new(Fs { image_vnodes: &mut [], .. });

/// A place in `Fs.image_vnodes`: the vnode made of its image inode, while one lives.
pub type Slot = Option<core::ptr::NonNull<RefCell<Vnode>>>;
const _: () = assert!(size_of::<Slot>() == picobox_abi::IMAGE_VNODES_BYTES as usize);

/// The tree of `image`, its vnodes' table a slot for each of
/// its image inodes, every slot `None`.
pub fn init(image: Meta<'static>) {
    let table = crate::arch::phys(picobox_abi::IMAGE_VNODES.0).cast();
    // SAFETY: the table's room in abi's layout, the kernel's alone, has a
    // slot for each of the most image inodes an image has (picobox-image's
    // `write_meta` refuses more), made only here; zeros are values: a
    // `Slot` is a word, aligned as one (asserted above), and zero is `None`.
    let image_vnodes = unsafe { core::slice::from_raw_parts_mut(table, image.inodes.len()) };
    // The next number: the metadata's inodes' are their places (`from_image`).
    let next_ino = image.inodes.len() as u64;
    *FS.get() = Fs { image, next_ino, perms: image.perms.to_vec(), image_vnodes };
    // Held for good, so that its slot always has it (`tree_root`).
    core::mem::forget(from_image(picobox_image::meta::ROOT, Name::Root));
}

pub fn tree_root() -> VnodeRef {
    let slot = FS.get().image_vnodes[picobox_image::meta::ROOT as usize];
    slot_vnode(slot.expect("the root lives (`init`)"))
}

/// A vnode not (yet) in the tree, root's.
pub fn new_vnode(mode: u32, body: Body) -> VnodeRef {
    new_owned(Perm { mode, uid: 0, gid: 0 }, body)
}

/// An anon file's vnode for a walk (`Body::Anon`): its number and stat its
/// fstat's.
pub fn anon_vnode(ino: u64, stat: Stat, file: crate::file::OpenFileRef) -> VnodeRef {
    let body = Body::Anon(file);
    Rc::new(RefCell::new(Vnode { ino, stat, name: Name::None, pinned: false, body }))
}

pub fn perm_at(at: u32) -> Perm {
    FS.get().perms[at as usize]
}

/// The index of `perm` in `Fs.perms`, added if new: a scan, as there are few.
pub fn intern_perm(perm: Perm) -> u32 {
    let perms = &mut FS.get().perms;
    let at = perms.iter().position(|&p| p == perm).unwrap_or_else(|| {
        perms.push(perm);
        perms.len() - 1
    });
    at as u32
}

/// A directory, of the tree or of /proc: its mode says (every directory
/// kind is made with S_IFDIR, and nothing else is).
pub fn is_dir(vnode: &VnodeRef) -> bool {
    vnode.borrow().mode() & S_IFMT == S_IFDIR
}

/// `vnode`'s stat, to change (its mode, ids, time, or count of names). An
/// image file's vnode is pinned from now on. An anon file's vnode, by its fd
/// or walked to through /proc/self/fd/N, is never pinned: the call changes
/// a vnode made for it alone, and this is logged (a known difference from Linux: GNU `touch
/// -` sets stdout's time).
pub fn pin_mut(vnode: &VnodeRef) -> RefMut<'_, Vnode> {
    let mut n = vnode.borrow_mut();
    if let Body::Anon(_) = n.body {
        core::hint::cold_path();
        missing!("an object's mode, ids, or time (not kept)");
    }
    n.pin();
    n
}

/// The metadata's image inode `ino`, read in place: a `Found::Image`'s, as no
/// vnode of it lives.
pub fn image_inode(ino: u32) -> &'static meta::Inode {
    &FS.get().image.inodes[ino as usize]
}

impl Vnode {
    pub fn perm(&self) -> Perm {
        perm_at(self.stat.perm_index)
    }

    pub fn mode(&self) -> u32 {
        self.perm().mode
    }

    /// Its mode and owner now `perm` (a vnode to change: `pin_mut`'s).
    pub fn set_perm(&mut self, perm: Perm) {
        self.stat.perm_index = intern_perm(perm);
    }

    /// Pin an image file's vnode at its first change from the image's stat
    /// or data: from now on its slot holds a count of it, because it can't
    /// be made again. (The kernel's own vnodes, numbered past the image's,
    /// are held by their directory.) A vnode whose last name is gone isn't
    /// pinned: it lives while held.
    fn pin(&mut self) {
        if !self.pinned
            && self.stat.nlink > 0
            && let Some(Some(slot)) = FS.get().image_vnodes.get(self.ino as usize)
        {
            self.pinned = true;
            // SAFETY: a slot holds a live vnode's `Rc` pointer: `Drop`
            // clears it before the vnode goes.
            unsafe { Rc::increment_strong_count(slot.as_ptr()) };
        }
    }

    /// A directory's children in the metadata (`Dir.image`); none for
    /// anything else.
    pub fn image_dirents(&self) -> &'static [Dirent] {
        let Body::Dir(dir) = &self.body else { return &[] };
        dir.image
    }

    /// A directory with no names (rmdir's ENOTEMPTY otherwise).
    pub fn is_empty_dir(&self) -> bool {
        let Body::Dir(dir) = &self.body else { return false };
        dir.list(dir.image, None).next().is_none()
    }
}

impl Drop for Vnode {
    fn drop(&mut self) {
        // Only a file in RAM has frames to free.
        if let Body::File(Pages::Ram(frames)) = &self.body {
            frames.iter().flatten().for_each(|f| frame::release(f.get()));
        }
        // An image file's vnode's slot is its alone: no other is made of its
        // image inode while it lives (and none once its last name is gone).
        if let Some(slot) = FS.get().image_vnodes.get_mut(self.ino as usize) {
            // One not pinned is made again as the image has it: a change made
            // without pinning it (`pin_mut`, `copy_to_ram`) would be lost.
            // (A closure, so that a release build reads nothing.)
            let image = || image_inode(self.ino as u32).stat;
            let copied = match &self.body {
                Body::File(Pages::Ram(frames)) => !frames.is_empty(),
                Body::Dir(dir) => dir.changes.is_some(),
                _ => false,
            };
            // One whose last name is gone is never found again.
            let remade = self.stat.nlink > 0 && !self.pinned;
            debug_assert!(!remade || (self.stat == image() && !copied), "{} lost", self.ino);
            *slot = None;
        }
        // Parents held only by their child (a deep tree removed from the
        // bottom) are dropped in a loop, not each inside its child's drop,
        // because 20,000 levels overflowed the kernel's stack (deepdirs.rs).
        let mut name = core::mem::replace(&mut self.name, Name::None);
        while let Name::In { dir, .. } = name {
            let Ok(dir) = Rc::try_unwrap(dir) else { break };
            let mut dir = dir.into_inner();
            name = core::mem::replace(&mut dir.name, Name::None);
        }
    }
}

/// A vnode made of the metadata's image inode `ino`, named `name`, and put
/// in its slot in `Fs.image_vnodes`. Its number is its place there (from
/// 1, because 0 means no inode, which glibc's readdir skips).
fn from_image(ino: u32, name: Name) -> VnodeRef {
    let meta = FS.get().image;
    let inode = image_inode(ino);
    let body = match perm_at(inode.stat.perm_index).mode & S_IFMT {
        S_IFDIR => Body::Dir(Dir { image: meta.children(inode), ..Dir::default() }),
        S_IFLNK => Body::Symlink(meta.target(inode).into()),
        S_IFCHR => Body::Dev(inode.off),
        _ => Body::File(Pages::Image(inode.off)),
    };
    let n = Vnode { ino: ino as u64, stat: inode.stat, name, pinned: false, body };
    let vnode = Rc::new(RefCell::new(n));
    FS.get().image_vnodes[ino as usize] = core::ptr::NonNull::new(Rc::as_ptr(&vnode).cast_mut());
    if is_dir(&vnode) {
        let (dirs, last) = &mut LOOKUP.get().recent;
        *last = (*last + 1) % dirs.len();
        dirs[*last] = Some(vnode.clone());
    }
    vnode
}

/// A number no file or anon file has had, for a new vnode, a pipe, a socket,
/// an epoll, or an eventfd (it is also its `Key::Ino`). It is counted on
/// from the image's inodes, so every one is its own (record locks wait on
/// a tree file's number as a `Key::Ino` too). It is counted rather than
/// an address, so that a run's numbers, and so its journal, don't depend
/// on the heap's layout, and no kernel address shows.
pub fn new_ino() -> u64 {
    let fs = FS.get();
    let ino = fs.next_ino;
    fs.next_ino += 1;
    ino
}

fn new_owned(perm: Perm, body: Body) -> VnodeRef {
    let ino = new_ino();
    let nlink = if matches!(body, Body::Dir(_)) { 2 } else { 1 };
    let size = if let Body::Symlink(target) = &body { target.len() as u64 } else { 0 };
    let perm_index = intern_perm(perm);
    let mtime = crate::time::realtime_ns();
    let stat = Stat { perm_index, nlink, mtime, size };
    Rc::new(RefCell::new(Vnode { ino, stat, name: Name::None, pinned: false, body }))
}

/// The vnode a slot holds (its `Drop` clears the slot): one holder more.
fn slot_vnode(p: core::ptr::NonNull<RefCell<Vnode>>) -> VnodeRef {
    // SAFETY: as `pin`'s; `ManuallyDrop`, so the slot's pointer is
    // borrowed, not its count taken.
    Rc::clone(&ManuallyDrop::new(unsafe { Rc::from_raw(p.as_ptr()) }))
}

// ## A file's data

/// A regular file's methods: each panics on any other vnode.
impl Vnode {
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

    /// Its frames, with a file still the image's first copied to RAM: its
    /// first `len` bytes (all, if it is shorter) are copied from the image
    /// whole, on its first change (a write, a truncate, a write to a shared
    /// mapping). None, leaving it the image's, if RAM can't hold them.
    fn copy_to_ram(&mut self, len: u64) -> Option<&mut Vec<Option<NonZeroU64>>> {
        self.pin();
        if let Pages::Image(first) = *self.data() {
            let pages = self.stat.size.min(len).div_ceil(PAGE);
            let mut frames: Vec<Option<NonZeroU64>> = Vec::with_capacity(pages as usize);
            for index in 0..pages {
                let Some(frame) = frame::try_alloc(frame::Pool::Lasting, false) else {
                    // All or none: the frames allocated so far go back.
                    for allocated in frames.into_iter().flatten() {
                        frame::release(allocated.get());
                    }
                    return None;
                };
                frame::bytes(frame).copy_from_slice(frame::bytes(frame::image_page(first, index)));
                frames.push(NonZeroU64::new(frame));
            }
            *self.data_mut() = Pages::Ram(frames);
        }
        let Pages::Ram(frames) = self.data_mut() else { unreachable!("copied") };
        Some(frames)
    }

    /// Cut or grow it to `len` (ENOSPC if what an image file keeps doesn't
    /// fit in RAM; EINVAL, as Linux's, for a length negative as a signed one).
    pub fn truncate(&mut self, len: u64) -> Result<()> {
        let len = crate::file::offset(len)?;
        let frames = self.copy_to_ram(len).ok_or(ENOSPC)?;
        if let Some(Some(frame)) = frames.get((len / PAGE) as usize) {
            frame::bytes(frame.get())[(len % PAGE) as usize..].fill(0);
        }
        // A frame past the end that a mapping still maps stays, zeroed, so
        // that the mapping goes on seeing the file if it grows again.
        for slot in frames.iter_mut().skip(len.div_ceil(PAGE) as usize) {
            let Some(frame) = slot.map(NonZeroU64::get) else { continue };
            if frame::has_other_holders(frame) {
                frame::bytes(frame).fill(0);
            } else {
                *slot = None;
                frame::release(frame);
            }
        }
        self.stat.size = len;
        self.stat.mtime = crate::time::realtime_ns();
        Ok(())
    }

    /// Page `index`, made (zeroed) if the file has none, with a file still
    /// the image's copied to RAM first. None if RAM is all used, so that a
    /// write is ENOSPC where a program's page ends the run (no RAM is kept
    /// back for the steps after it: no task has needed one).
    pub fn page_for_write(&mut self, index: u64) -> Option<u64> {
        let frames = self.copy_to_ram(self.stat.size)?;
        let index = index as usize;
        // The map's slots up to the page are on the heap, and the heap's
        // room used up ends the run. So a write far past the data (a sparse
        // file) is ENOSPC instead, as on a full tmpfs, if growing the slots
        // could take what is left (the new block's class is at most four
        // times the slots, and its alignment as much again).
        let may_take = (index as u64 + 1) * 8 * size_of::<u64>() as u64;
        if index >= frames.capacity() && may_take > crate::heap::left() {
            missing!("a sparse file's page map past the heap's room (ENOSPC)");
            return None;
        }
        frames.resize(frames.len().max(index + 1), None);
        if frames[index].is_none() {
            frames[index] = NonZeroU64::new(frame::try_alloc(frame::Pool::Lasting, true)?);
        }
        frames[index].map(NonZeroU64::get)
    }

    /// Its first page in the image and how many of its pages are there:
    /// none for a file changed or new.
    pub fn image_extent(&self) -> Option<(u32, u32)> {
        let Pages::Image(first) = *self.data() else { return None };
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
            Pages::Image(first) => (index * PAGE < size).then(|| frame::image_page(first, index)),
            Pages::Ram(ref frames) => {
                frames.get(index as usize).copied().flatten().map(NonZeroU64::get)
            }
        }
    }
}

/// `Vnode::read` into the program's memory. The vnode is borrowed to find
/// each page but not while copying it, because `out` may be an untouched
/// page of a mapping of this same file, whose fault borrows the vnode
/// (`mm::page_fault`; in the closure, the borrow ends before the copy).
pub fn read(vnode: &VnodeRef, off: u64, out: &mut [u8]) -> usize {
    let size = vnode.borrow().stat.size;
    read_pages(size, off, out, |index| vnode.borrow().page(index))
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

/// Write `bytes` at `off` in `vnode`, growing it; returns how much went in
/// before RAM was full (ENOSPC if nothing did). As in `read`, the vnode is
/// borrowed to find (or make) each page but not while copying, because
/// the bytes may be the program's, in a mapping of this same file.
pub fn write(vnode: &VnodeRef, off: u64, bytes: &[u8]) -> Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let mut done = 0;
    for (index, in_page, part) in pieces(off, bytes.len()) {
        let Some(frame) = vnode.borrow_mut().page_for_write(index) else { break };
        frame::bytes(frame)[in_page..][..part.len()].copy_from_slice(&bytes[part.clone()]);
        if crate::user::absorbed() {
            break; // this page has zeros from a bad buffer: a huge one would fill RAM
        }
        done = part.end;
    }
    if done == 0 {
        return Err(ENOSPC);
    }
    let stat = &mut vnode.borrow_mut().stat;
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

/// What a name names: a vnode, or an image file that nothing holds, given
/// by its image inode and the place, among its directory's image names, of
/// the dirent it was found by. The latter is made into a vnode only for a
/// call that needs one: stat, statx, access, and readlink read its image
/// inode (`image_inode`), and a walk passes through a directory that
/// nothing holds by its image inode. Its type is its dirent's (`ty`), so a
/// walk reads no image inode's permissions.
#[derive(Clone)]
pub enum Found {
    Vnode(VnodeRef),
    Image { ino: u32, dirent: u32, ty: u32 },
}

impl Found {
    /// Whether it is as the image has it: an image file's vnode that was
    /// never pinned and still has a name (statx's NODUMP). The
    /// kernel's own vnodes are numbered past the image's; one with no name
    /// left isn't pinned.
    pub fn is_as_image(&self) -> bool {
        match self {
            Found::Vnode(vnode) => {
                let n = vnode.borrow();
                let of_image = n.ino < FS.get().image.inodes.len() as u64;
                let named = n.stat.nlink > 0;
                of_image && named && !n.pinned
            }
            Found::Image { .. } => true,
        }
    }

    /// Its vnode, made now with the parent `parent` makes, unless one lives
    /// since the walk (a call's first walk made it: rename's two).
    fn into_vnode_with(self, parent: impl FnOnce() -> VnodeRef) -> VnodeRef {
        match self {
            Found::Vnode(vnode) => vnode,
            Found::Image { ino, dirent, .. } => match FS.get().image_vnodes[ino as usize] {
                Some(p) => slot_vnode(p),
                None => from_image(ino, Name::In { dir: parent(), dirent: Cell::new(dirent) }),
            },
        }
    }

    /// A directory's vnode. An image directory's parent is its image
    /// inode's parent, because a directory that nothing holds is as the
    /// image has it, never moved.
    fn into_dir(self) -> VnodeRef {
        match self {
            Found::Vnode(vnode) => vnode,
            Found::Image { ino, .. } => self.into_vnode_with(|| {
                found_image(image_inode(ino).parent, UNSEARCHED, S_IFDIR).into_dir()
            }),
        }
    }

    /// A name's vnode: an image file's parent is `dir`, where it was found
    /// (a hard link's image inode names only one), a directory's its image inode's.
    fn into_vnode(self, dir: &Found) -> VnodeRef {
        match self {
            Found::Vnode(vnode) => vnode,
            Found::Image { .. } if self.is_dir() => self.into_dir(),
            Found::Image { .. } => self.into_vnode_with(|| dir.clone().into_dir()),
        }
    }

    /// A directory's parent: an image directory's its image inode's.
    fn parent(&self) -> Found {
        match *self {
            Found::Vnode(ref vnode) => Found::Vnode(parent(vnode)),
            Found::Image { ino, .. } => found_image(image_inode(ino).parent, UNSEARCHED, S_IFDIR),
        }
    }

    pub fn ino(&self) -> u64 {
        match *self {
            Found::Vnode(ref vnode) => vnode.borrow().ino,
            Found::Image { ino, .. } => ino as u64,
        }
    }

    pub fn mode(&self) -> u32 {
        match *self {
            Found::Vnode(ref vnode) => vnode.borrow().mode(),
            Found::Image { ino, .. } => perm_at(image_inode(ino).stat.perm_index).mode,
        }
    }

    pub fn is_dir(&self) -> bool {
        match *self {
            Found::Vnode(ref vnode) => is_dir(vnode),
            Found::Image { ty, .. } => ty == S_IFDIR,
        }
    }

    /// Where it points, if it is a symlink, an image symlink's target
    /// borrowed, not copied: inlined into the walk as `lookup_one` is, for
    /// each name on the way.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn target(&self) -> Option<Cow<'static, [u8]>> {
        match *self {
            Found::Vnode(ref vnode) => match &vnode.borrow().body {
                Body::Symlink(t) => Some(t.clone()),
                _ => None,
            },
            Found::Image { ino, ty, .. } => {
                (ty == S_IFLNK).then(|| FS.get().image.target(image_inode(ino)).into())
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
    Added,
    /// The metadata's child `at`: this name's, there or removed.
    Image(u32),
}

/// What lookups keep to go faster: a cache, which nothing else reads.
struct Lookup {
    /// The image directories made last, held a while, and the place of the
    /// last one. fts (rm -rf, find) opens each directory it reads twice,
    /// closing the first fd before the second, and a directory that nothing
    /// holds is freed (making them again cost rm conda +4%).
    recent: ([Option<VnodeRef>; 16], usize) = ([const { None }; 16], 0),
    /// The image name last looked up in a directory that nothing holds,
    /// kept by the directory's image inode's index in the metadata: there
    /// are `HINTS_LEN` of them, and an image inode uses the one at its index
    /// modulo that. Each holds the image inode and the name's position.
    hints: [(u32, u32); HINTS_LEN] = [(0, 0); HINTS_LEN],
}

static LOOKUP: Unchecked<Lookup> = Unchecked::new(Lookup { .. });
const HINTS_LEN: usize = 256;

/// `dir`'s entry `name` and its spot: the program's, else the metadata's,
/// found by binary search there (its vnode is made only when a call needs
/// one: `Found`). None if `dir` is no directory of the tree (a /proc one
/// the kernel makes, or no directory). It borrows `dir` once, if it has a
/// vnode; otherwise it reads its image inode in place, as the image has
/// it. Inlined into the walk, because returning its answer through memory
/// cost a walk about 40 instructions (rm conda +1.3%). Not in a debug
/// build, whose kernel has little room (inlined, it took 10 KB more of it).
#[cfg_attr(not(debug_assertions), inline(always))]
fn lookup_one(dir: &Found, name: &[u8]) -> Option<(Spot, Option<Found>)> {
    let key = key(name);
    let mut n;
    let (children, d, hint) = match *dir {
        Found::Vnode(ref vnode) => {
            n = vnode.borrow_mut();
            let Vnode { body: Body::Dir(d), .. } = &mut *n else { return None };
            let added = d.changes.as_ref().and_then(|c| c.added.get(as_named(&(key, name))));
            if let Some(vnode) = added {
                return Some((Spot::Added, Some(Found::Vnode(vnode.clone()))));
            }
            let Dir { image, hint, changes } = d;
            (*image, changes.as_deref(), hint)
        }
        Found::Image { ino, .. } if dir.is_dir() => {
            let (of, hint) = &mut LOOKUP.get().hints[ino as usize % HINTS_LEN];
            if *of != ino {
                (*of, *hint) = (ino, u32::MAX);
            }
            (FS.get().image.children(image_inode(ino)), None, hint)
        }
        Found::Image { .. } => return None,
    };
    let meta: &'static Meta = &FS.get().image;
    // The name last found, or the one after it: fts (rm -rf, find) looks
    // up a directory's names in the order it read them.
    let is_name =
        |i: u32| children.get(i as usize).is_some_and(|e| meta.order(e, key, name).is_eq());
    let at = if is_name(*hint) {
        Ok(*hint as usize)
    } else if let Some(next) = hint.checked_add(1).filter(|&i| is_name(i)) {
        Ok(next as usize)
    } else {
        meta.search(children, name)
    };
    let Ok(at) = at else { return Some((Spot::Added, None)) };
    let spot = Spot::Image(at as u32);
    if d.is_some_and(|c| c.is_gone(at)) {
        return Some((spot, None));
    }
    *hint = at as u32;
    let e = &children[at];
    Some((spot, Some(found_image(e.ino(), at as u32, e.ty()))))
}

/// The metadata's image inode `ino`, of type `ty`, found by `dirent` (or
/// UNSEARCHED): its vnode if one lives, else itself.
fn found_image(ino: u32, dirent: u32, ty: u32) -> Found {
    match FS.get().image_vnodes[ino as usize] {
        Some(p) => Found::Vnode(slot_vnode(p)),
        None => Found::Image { ino, dirent, ty },
    }
}

/// Give `vnode` the name `bytes` in `dir`, free at `spot`. `dir` is now its
/// parent (for a file, the directory that last named it); if `vnode` is a
/// directory, `dir` counts one more name (its ".."); and `dir`'s time is now.
fn name_it(dir: &VnodeRef, bytes: &[u8], spot: Spot, vnode: VnodeRef) {
    vnode.borrow_mut().name = Name::In { dir: dir.clone(), dirent: Cell::new(UNSEARCHED) };
    // A change, so an image directory's kept (`pin_mut`).
    let mut n = pin_mut(dir);
    n.stat.mtime = crate::time::realtime_ns();
    if is_dir(&vnode) {
        n.stat.nlink += 1;
    }
    let Vnode { body: Body::Dir(d), .. } = &mut *n else { unreachable!("a directory") };
    let ino = vnode.borrow().ino;
    match spot {
        // Its own image name (renamed away and back) is there again; its
        // vnode is still in `Fs.image_vnodes`, because a vnode with no names
        // left isn't linked.
        Spot::Image(at) if d.image[at as usize].ino() as u64 == ino => {
            d.set_gone(at as usize, false)
        }
        _ => {
            let added = &mut d.changes.get_or_insert_default().added;
            added.insert((key(bytes), bytes.into()), vnode);
        }
    }
}

/// Take away `dir`'s name `name`, at `spot`, which names a directory if
/// `is_dir`: its time now.
fn unname(dir: &VnodeRef, name: &[u8], spot: Spot, is_dir: bool) {
    let mut n = pin_mut(dir); // as name_it's
    n.stat.mtime = crate::time::realtime_ns();
    if is_dir {
        n.stat.nlink -= 1;
    }
    let Vnode { body: Body::Dir(d), .. } = &mut *n else { unreachable!("a directory") };
    match spot {
        Spot::Image(at) => d.set_gone(at as usize, true),
        _ => {
            let added = &mut d.changes.as_mut().unwrap().added;
            added.remove(as_named(&(key(name), name)));
        }
    }
}

/// Whether `vnode` has a name in the tree: a parent, or it is the root.
pub fn has_name(vnode: &VnodeRef) -> bool {
    !matches!(vnode.borrow().name, Name::None)
}

/// Its parent; the root's, or one never named, itself.
pub fn parent(vnode: &VnodeRef) -> VnodeRef {
    let Name::In { dir: parent, .. } = &vnode.borrow().name else { return vnode.clone() };
    parent.clone()
}

// ## Path walks

/// Where a walk ended: what every call that takes a path asks, whether
/// it uses the vnode or changes the name.
pub struct WalkEnd<'a> {
    /// The directory the last name is in (for ".", "..", and "/", the
    /// directory walked to): its vnode made only for a call that wants it
    /// (`dir`).
    dir: Found,
    pub name: &'a [u8],
    /// Where the name is in `dir`, or would go. For a name no call may
    /// change, the error instead: EINVAL for ".", "..", and "/", and EPERM
    /// for a process's name in /proc (Linux's unlink there).
    spot: Result<Spot>,
    /// What it names, if anything.
    pub found: Option<Found>,
}

impl WalkEnd<'_> {
    /// The vnode of what it names, if anything, made if none lives.
    pub fn vnode(&self) -> Option<VnodeRef> {
        Some(self.found.clone()?.into_vnode(&self.dir))
    }

    /// The directory's vnode, made if none lives (borrowed if one does: no
    /// count moved for each name an `rm -rf` removes).
    pub fn dir(&self) -> Cow<'_, VnodeRef> {
        match &self.dir {
            Found::Vnode(dir) => Cow::Borrowed(dir),
            image => Cow::Owned(image.clone().into_dir()),
        }
    }
}

/// Walk `path` from `start` (the root, for an absolute path), following
/// the symlinks on the way, and one at the end too if `follow` (`links`
/// counts those followed so far; at most `MAX_SYMLINKS` in all, as on
/// Linux), and hand where it ended to `last`. This is the one walk, and the
/// only place a symlink is followed. It takes a closure rather than
/// returning a value, so that a lookup builds nothing it doesn't use, and
/// a name in a symlink's target needs no copy.
pub fn walk<T>(
    start: Found,
    path: &[u8],
    follow: bool,
    links: &mut u32,
    last: impl FnOnce(WalkEnd) -> Result<T>,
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
                    Some(at) => (Err(EPERM), Some(Found::Vnode(pseudo::lookup_proc(at, name)?))),
                    None => (Ok(spot), None),
                },
                // None: `dir` is no `Body::Dir`: a process's directory,
                // /proc/self/fd or /proc/self/task, whose names `proc_child`
                // makes; or no directory at all.
                None => match &dir {
                    Found::Vnode(d) if is_dir(d) => (
                        Err(EPERM),
                        Some(Found::Vnode(pseudo::proc_child(d, name, !follow && end)?)),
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
            let from = if target.starts_with(b"/") { Found::Vnode(fd::root_dir()) } else { dir };
            if end {
                // Its target then wants a directory too.
                let slash = path.ends_with(b"/");
                let target = if slash { [&target[..], b"/"].concat().into() } else { target };
                return walk(from, &target, true, links, last);
            }
            dir = walk(from, &target, true, links, found_of)?;
        } else if end {
            // A lookup's trailing slash asks for a directory (`lookup_at`
            // follows then); a name to change leaves it to its call (unlink's
            // and rename's `check_trailing_slash`; the others ignore it,
            // unlike Linux).
            if follow && path.ends_with(b"/") && found.as_ref().is_some_and(|f| !f.is_dir()) {
                return Err(ENOTDIR);
            }
            return last(WalkEnd { dir, name, spot, found });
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
    last: impl FnOnce(WalkEnd) -> Result<T>,
) -> Result<T> {
    let start = match dirfd as i32 {
        // An absolute path ignores dirfd, as Linux's.
        _ if path.starts_with(b"/") => fd::root_dir(),
        AT_FDCWD => fd::cwd(),
        _ => fd::file(dirfd)?.borrow().vnode().ok_or(ENOTDIR)?.clone(),
    };
    let walked = walk(Found::Vnode(start), path, follow, &mut 0, last);
    // The log asked first: ENOENT is the commonest answer (PATH, imports).
    let logged = || [&b"/proc/"[..], b"/sys/", b"/dev/"].iter().any(|dir| path.starts_with(dir));
    if crate::hypercall::CALLS.logging.get() && matches!(walked, Err(ENOENT)) && logged() {
        missing!("{}", path.escape_ascii());
    }
    walked
}

/// The program at `path`, from the cwd, its symlinks followed, and where
/// it is (`ExecName`): a program exec runs.
pub fn program_at(path: &[u8]) -> Result<Program> {
    walk_at(AT_FDCWD as u64, path, true, |w| {
        let file = w.vnode().ok_or(ENOENT)?;
        // Where exec found it: none for a name the kernel makes (/proc's).
        let dir = w.spot.is_ok().then(|| w.dir().into_owned());
        let name = dir.map(|dir| ExecName { dir, name: w.name.into() });
        Ok(Program { file, name })
    })
}

/// The file a path argument names, relative to `dirfd`, its last symlink
/// followed if `follow` or a trailing slash wants a directory.
pub fn lookup_at(dirfd: u64, path: &[u8], follow: bool) -> Result<VnodeRef> {
    walk_at(dirfd, path, follow || path.ends_with(b"/"), |w| w.vnode().ok_or(ENOENT))
}

/// What a path argument names, as `lookup_at` finds it, its vnode not made:
/// for a call that reads its image inode.
pub fn found_at(dirfd: u64, path: &[u8], follow: bool) -> Result<Found> {
    walk_at(dirfd, path, follow || path.ends_with(b"/"), found_of)
}

/// Where `path` ends, relative to `dirfd`, with a symlink there not
/// followed: for a call that changes the name. All of them but unlinkat go
/// through one copy of the walk (`without_name`), where a closure for each made
/// 4 to 6 KB of text each. The lookups keep their own copies, with `walk`
/// inlined into them.
pub fn walk_to(dirfd: u64, path: &[u8]) -> Result<WalkEnd<'_>> {
    Ok(WalkEnd { name: last_name(path), ..walk_at(dirfd, path, false, without_name)? })
}

/// As `walk_to`, from `start`.
pub fn walk_from(start: Found, path: &[u8]) -> Result<WalkEnd<'_>> {
    Ok(WalkEnd { name: last_name(path), ..walk(start, path, false, &mut 0, without_name)? })
}

/// `vnode`, if it is a directory.
pub fn as_dir(vnode: VnodeRef) -> Result<VnodeRef> {
    if is_dir(&vnode) { Ok(vnode) } else { Err(ENOTDIR) }
}

fn skip_slashes(path: &[u8]) -> &[u8] {
    &path[path.iter().position(|&b| b != b'/').unwrap_or(path.len())..]
}

/// What a walk ended at, which must be something. A function, not a
/// closure: a closure's type would carry `walk`'s parameters, so `walk`
/// calling itself through a symlink would instantiate without end.
fn found_of(w: WalkEnd) -> Result<Found> {
    w.found.ok_or(ENOENT)
}

/// A walk's end but its name, which, no symlink at the end followed, is
/// the path's own (`last_name`).
fn without_name(w: WalkEnd) -> Result<WalkEnd<'static>> {
    Ok(WalkEnd { name: &[], dir: w.dir, spot: w.spot, found: w.found })
}

/// The last name in `path`, as `walk` takes it: the slashes at the end
/// aside ("" for "/"). A dot name (".", "..", "") is never made or
/// moved: the walk ends there with `found` set and `spot` EINVAL, so
/// `vacant_spot` gives EEXIST (create, link) and `rename`/`remove` stop at
/// `spot` before the name is used (dirs.rs's `dots`).
fn last_name(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').find(|name| !name.is_empty()).unwrap_or_default()
}

// ## Changing names

/// A new vnode at the walk's last name: EEXIST if something is there (as
/// ".", "..", and "/" are).
pub fn create(w: &WalkEnd, mode: u32, body: Body) -> Result<VnodeRef> {
    // Free first: a new vnode takes an inode number and reads the clock.
    let spot = vacant_spot(w)?;
    // Owned by the creator, with the directory's group if the directory is
    // set-group-ID (and a directory made in it is set-group-ID too), as on
    // Linux: Postfix's delivery creates a mailbox as its recipient, then
    // checks it is theirs.
    let dir = w.dir();
    let (cred, of_dir) = (crate::task::ucred(), dir.borrow().perm());
    let inherit = of_dir.mode & S_ISGID != 0;
    let gid = if inherit { of_dir.gid } else { cred.gid };
    let sgid = if inherit && mode & S_IFMT == S_IFDIR { S_ISGID } else { 0 };
    let vnode = new_owned(Perm { mode: mode | sgid, uid: cred.uid, gid }, body);
    name_it(&dir, w.name, spot, vnode.clone());
    Ok(vnode)
}

/// Remove the walk's last name: a directory (which must be empty) if
/// `want_dir`, anything else otherwise.
pub fn remove(w: &WalkEnd, want_dir: bool) -> Result<()> {
    // An image file none holds, its last name going: nothing of it but the
    // name changes, so no vnode is made (rm conda's unlinks: 23% of them).
    if let Some(found @ &Found::Image { ino, .. }) = w.found.as_ref()
        && !want_dir
        && !found.is_dir()
        && image_inode(ino).stat.nlink == 1
    {
        unname(&w.dir(), w.name, w.spot?, false);
        return Ok(());
    }
    let vnode = &w.vnode().ok_or(ENOENT)?;
    let spot = w.spot?;
    // Its mode says its body: a name a walk may change is the tree's.
    let dir = is_dir(vnode);
    match (dir, want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        (true, true) if !vnode.borrow().is_empty_dir() => return Err(ENOTEMPTY),
        _ => {}
    }
    unname(&w.dir(), w.name, spot, dir);
    let mut n = vnode.borrow_mut();
    // A directory has one name, whatever its count says, so it has none
    // now. Once its last name is gone, a pinned image file's vnode is let go
    // by its slot: it lives while held, and a change through an fd takes no
    // count again (`pin`).
    n.stat.nlink = if dir { 0 } else { n.stat.nlink - 1 };
    if n.stat.nlink > 0 {
        n.pin();
    } else if core::mem::take(&mut n.pinned) {
        // SAFETY: the count `pin` added; `vnode` holds another, so this
        // doesn't free it.
        unsafe { Rc::decrement_strong_count(Rc::as_ptr(vnode)) };
    }
    Ok(())
}

/// A new name for `vnode`, the walk's last.
pub fn link(vnode: &VnodeRef, w: &WalkEnd) -> Result<()> {
    let spot = vacant_spot(w)?;
    if is_dir(vnode) {
        return Err(EPERM);
    }
    // One whose names are all gone, though open, stays gone, as on Linux
    // (no O_TMPFILE here).
    if vnode.borrow().stat.nlink == 0 {
        return Err(ENOENT);
    }
    name_it(&w.dir(), w.name, spot, vnode.clone());
    pin_mut(vnode).stat.nlink += 1;
    Ok(())
}

/// Move the name `from` walked to, to `to`'s, replacing what is there
/// unless `noreplace` (EEXIST). Both spots stay good across the change
/// (`Spot`).
pub fn rename(from: &WalkEnd, to: &WalkEnd, noreplace: bool) -> Result<()> {
    let vnode = from.vnode().ok_or(ENOENT)?;
    let (old, new) = (from.spot?, to.spot?);
    if is_removed(&to.dir) {
        return Err(ENOENT);
    }
    let (from_dir, to_dir) = (from.dir(), to.dir());
    let moves_dir = is_dir(&vnode);
    if moves_dir && is_under(&to_dir, &vnode) {
        return Err(EINVAL);
    }
    match &to.found {
        Some(_) if noreplace => return Err(EEXIST),
        Some(existing) if existing.ino() == vnode.borrow().ino => return Ok(()),
        Some(_) => remove(to, moves_dir)?,
        None => {}
    }
    unname(&from_dir, from.name, old, moves_dir);
    name_it(&to_dir, to.name, new, vnode);
    Ok(())
}

/// The spot of the walk's last name, if it names nothing and its directory
/// still has a name itself. In a removed directory it is ENOENT, as on
/// Linux, because a name made there, holding it as its parent, would never
/// be freed.
fn vacant_spot(w: &WalkEnd) -> Result<Spot> {
    if w.found.is_some() {
        return Err(EEXIST);
    }
    if is_removed(&w.dir) {
        return Err(ENOENT);
    }
    w.spot
}

/// Whether `dir` is a directory removed (rmdir counts its names 0).
fn is_removed(dir: &Found) -> bool {
    matches!(dir, Found::Vnode(dir) if dir.borrow().stat.nlink == 0)
}

/// Whether `vnode` is `dir` or one of its parents: a directory can't move
/// there, under itself (EINVAL, as on Linux; the tree would get a cycle).
fn is_under(dir: &VnodeRef, vnode: &VnodeRef) -> bool {
    let mut d = dir.clone();
    while !Rc::ptr_eq(&d, vnode) {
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
    let vnode = lookup_at(olddirfd, user::path(old)?, follow)?;
    // /proc's files and anon files (a pipe's end, through /proc/self/fd/N)
    // are no file of the tree: as on Linux, another file system. Named
    // in a directory, a pipe's write end would stay open for good.
    if !has_name(&vnode) {
        return Err(EXDEV);
    }
    walk_arg(newdirfd, user::path(new)?, |w| link(&vnode, w))?;
    Ok(0)
}

pub fn unlinkat(dirfd: u64, path: u64, flags: u64) -> Result<u64> {
    let path = user::path(path)?;
    let slashed = path.ends_with(b"/");
    // Its own copy of the walk, rather than `walk_to`: rm conda's
    // 21,806 unlinks.
    let remove = |w: WalkEnd| {
        check_trailing_slash(&w, slashed)?;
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
    let rename = |from: &WalkEnd| {
        check_trailing_slash(from, slashed)?;
        walk_arg(newdirfd, new, |to| self::rename(from, to, noreplace))
    };
    walk_arg(olddirfd, old, rename)?;
    Ok(0)
}

/// Read a path argument and walk it to its last name, with a symlink there
/// not followed: what a call that changes the name takes (`walk_to`). The
/// walk's end is lent, not moved out of the `Result`, because moving it
/// copies it whole.
fn walk_arg<T>(dirfd: u64, path: &[u8], last: impl FnOnce(&WalkEnd) -> Result<T>) -> Result<T> {
    walk_to(dirfd, path).as_ref().map_err(|&e| e).and_then(last)
}

/// ENOTDIR for a name to change that a trailing slash (`slashed`) says is
/// a directory but that names something else (a link to one too, as it
/// isn't followed), as on Linux; otherwise `unlink("file/")` would remove
/// the file.
fn check_trailing_slash(w: &WalkEnd, slashed: bool) -> Result<()> {
    // Looked at only with a slash: an unlink from rm -r has none.
    let other = slashed && w.found.as_ref().is_some_and(|f| !f.is_dir());
    if other { Err(ENOTDIR) } else { Ok(()) }
}

// ## Changing metadata

/// Sets a file's modification time (the only time kept; make and tar -x
/// count on it): `times` is two timespecs, access then modification, or
/// NULL for now. The file must exist (busybox's touch creates it on
/// ENOENT). A NULL path is `dirfd` itself (futimens), as an empty one
/// with AT_EMPTY_PATH is.
pub fn utimensat(dirfd: u64, path: u64, times: u64, flags: u64) -> Result<u64> {
    let vnode = match path {
        0 => vnode_of_fd(dirfd)?,
        _ => vnode_at(dirfd, path, flags)?,
    };
    set_mtime(vnode, times, |t: timespec| (t.tv_sec, t.tv_nsec))
}

/// utimes: utimensat's with timevals, at the working directory, no
/// UTIME_* (bullseye's apt sets the time of what it fetched so).
pub fn utimes(path: u64, times: u64) -> Result<u64> {
    let vnode = lookup_at(AT_FDCWD as u64, user::path(path)?, true)?;
    set_mtime(vnode, times, |t: timeval| (t.tv_sec, t.tv_usec.saturating_mul(1000)))
}

/// utimensat's and utimes's setter: `times` is two `T`s, access then
/// modification, each seconds and nanoseconds by `modified`, or NULL for
/// now.
fn set_mtime<T>(vnode: VnodeRef, times: u64, modified: impl Fn(T) -> (i64, i64)) -> Result<u64> {
    // The second: modification. Past the address space's top it wraps,
    // to no address here (EFAULT), not "no times".
    let second = times.wrapping_add(size_of::<T>() as u64);
    let (secs, nsec) = match times {
        0 => (0, UTIME_NOW as i64),
        _ => modified(user::read_struct(second)?),
    };
    let mut n = pin_mut(&vnode);
    // On the whole i64: one past 32 bits is no UTIME_* (Linux's EINVAL,
    // taken here).
    match nsec {
        ns if ns == UTIME_OMIT as i64 => {}
        ns if ns == UTIME_NOW as i64 => n.stat.mtime = crate::time::realtime_ns(),
        _ => n.stat.mtime = secs.saturating_mul(SEC as i64).saturating_add(nsec), // clamped, as Linux's
    }
    Ok(0)
}

/// A symlink's mode can't change: EOPNOTSUPP, as Linux's (GNU tar -x
/// ignores it).
pub fn chmod(vnode: &VnodeRef, mode: u64) -> Result<u64> {
    let mut n = pin_mut(vnode);
    let perm = n.perm();
    if perm.mode & S_IFMT == S_IFLNK {
        return Err(EOPNOTSUPP);
    }
    n.set_perm(Perm { mode: (perm.mode & S_IFMT) | (mode as u32 & 0o7777), ..perm });
    Ok(0)
}

/// No permission checks, as for root; -1 leaves an id as it is.
pub fn chown(vnode: &VnodeRef, uid: u64, gid: u64) -> Result<u64> {
    let mut n = pin_mut(vnode);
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
/// path, `dirfd`'s own (`vnode_of_fd`).
pub fn vnode_at(dirfd: u64, path: u64, flags: u64) -> Result<VnodeRef> {
    let flags = flags as u32;
    let path = user::path(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return vnode_of_fd(dirfd);
    }
    lookup_at(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)
}

/// The file `fd` is open to: its vnode, or, for an anon file, one made for the
/// call (`as_vnode`).
pub fn vnode_of_fd(fd: u64) -> Result<VnodeRef> {
    Ok(as_vnode(fd::file(fd)?))
}

// ## Paths from vnodes

/// Where exec found a program: its directory and its name there, for
/// /proc/self/exe, whose path is made only when read (Linux's `d_path` of
/// its `exe_file`). A hard-linked program reads by the name it was run by
/// (busybox's applets), with symlinks resolved.
pub struct ExecName {
    dir: VnodeRef,
    name: Box<[u8]>,
}

/// A program exec runs.
pub struct Program {
    pub file: VnodeRef,
    /// Where exec found it (none through /proc/self/fd).
    pub name: Option<ExecName>,
}

/// The absolute path of a vnode, from its parents: a loop up them, not a
/// call a level (the kernel's one stack has no guard below it).
pub fn path_of(vnode: &VnodeRef) -> Vec<u8> {
    // Each named vnode from this one up, with room for a library's path at
    // once: maps prints one for each file mapped.
    let mut named = Vec::with_capacity(8);
    let mut vnode = vnode.clone();
    let root = fd::root_dir();
    loop {
        let parent = parent(&vnode);
        if Rc::ptr_eq(&parent, &vnode) || Rc::ptr_eq(&vnode, &root) {
            break;
        }
        named.push(vnode);
        vnode = parent;
    }
    if named.is_empty() {
        return b"/".to_vec();
    }
    // Each name copied once, straight into the path.
    let mut path = Vec::new();
    for vnode in named.iter().rev() {
        path.push(b'/');
        push_name(&mut path, vnode);
    }
    path
}

/// Appends `vnode`'s name in its parent, where it was made or last moved
/// to; its name there may be gone (removed, though open or still linked
/// elsewhere).
fn push_name(path: &mut Vec<u8>, vnode: &VnodeRef) {
    let n = vnode.borrow();
    let Name::In { dir, dirent } = &n.name else { unreachable!("named: it has a parent") };
    let p = dir.borrow();
    let Body::Dir(d) = &p.body else { unreachable!("a parent is a directory") };
    let names = d.image;
    // Found by no dirent yet (an ancestor made by `Found::into_dir`, a "..",
    // a name the program gave): find its image name here by one scan, and
    // keep it as its dirent, or NO_DIRENT for none, so each is scanned for
    // once, at its first print. It is a `Cell` because the walk below
    // borrows the parent's vnodes, this one among them if it was renamed
    // there.
    let scan = || names.iter().position(|e| e.ino() as u64 == n.ino);
    if dirent.get() == UNSEARCHED {
        dirent.set(scan().map_or(NO_DIRENT, |at| at as u32));
    }
    let at = (dirent.get() != NO_DIRENT).then(|| dirent.get() as usize);
    let kept = |&at: &usize| d.changes.as_ref().is_none_or(|c| !c.is_gone(at));
    let name = at.filter(kept).and_then(|at| names.get(at)).map(|e| FS.get().image.name(e));
    // Named here since, or that name gone: another name here for it.
    let walk = || d.list(names, None).find(|&(_, ino, _)| ino == n.ino).map(|(name, ..)| name);
    path.extend_from_slice(name.or_else(walk).unwrap_or(b"(deleted)"));
}

/// A program's path (/proc/self/exe), " (deleted)" after it once its names
/// are all gone; by its vnode's (`path_of`) if exec found it nowhere.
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
