//! Our image format: an image's layers, each converted once on the host
//! (`nook pull`) from a layer of a container image, then the image's
//! index, which merges them. The guest kernel reads the index alone, and
//! the files' data in place in the layers, each VM in its own copy (the
//! host's files are never written). The format is the contract between the
//! two, so writers and reader live here together: the reader (`Image`),
//! for both; the writers, of a layer (`Builder`) and of an index (`index`,
//! by `merge`), on the host's side alone (`std`).
//!
//! A layer and an index are laid out alike:
//!
//! ```text
//! 0   entry count, u64
//! 8   offset of the entries, u64
//! 16  file data, names, and symlink targets, at offsets the entries give
//!     then the entries, ENTRY bytes each; entry 0 is the root directory
//! ```
//!
//! The format has no magic or version: the host's cache names it
//! (crates/host/src/store.rs), and only this build writes and reads it.
//!
//! The entries come last so that a writer can stream file data out as
//! the layer is read and add the entries once its tree is final. Each file's
//! data starts at a multiple of 4096 and has its pages to itself (zeros
//! after it to the next page), so that the kernel can map them in place and
//! write the file there.
//!
//! Entry fields (little-endian): mode (type and permissions), uid, gid,
//! the name's hash, name offset and length, link count, mtime, size,
//! `off`, inode, and flags. For a file or symlink, `size` bytes of data
//! (the contents or the target) start at offset `off`; for a directory,
//! its `size` children are entries `off..`. Hard links are entries with
//! the same inode: the index of the first of them.
//!
//! In a layer, a directory's children are sorted by name (`merge` reads
//! them in step), the hash is 0, `off` is in the layer, and a hard link's
//! first entry too. A whiteout (an entry of no type, mode 0) hides its
//! name in lower layers; a directory's flags say whether it hides what
//! lower layers have under it (`OPAQUE`), and whether the layer only
//! implies it, holding entries under it, so its metadata is a lower
//! layer's (`IMPLIED`).
//!
//! An index is the image as the guest sees it, its layers merged as the
//! OCI image spec merges them (`merge`): no whiteouts and no flags, and a
//! directory's children sorted by their names' hash (`hash`), then name,
//! as ext4 orders a directory, so a search compares hashes first. Its
//! files' data is the layers': a file's or symlink's `off` is on the disk,
//! where the layers lie one after another, each from a page boundary, and
//! the index after them. A directory's link count is 2 and one for each
//! directory in it, as Linux counts them (a layer's is 1).

#![no_std]

#[cfg(feature = "std")]
extern crate std;

use core::cmp::Ordering;

#[cfg(feature = "std")]
mod builder;
#[cfg(feature = "std")]
mod merge;
#[cfg(feature = "std")]
pub use builder::{Builder, Kind, Node};
#[cfg(feature = "std")]
pub use merge::{At, Merged, index, merge, root};

const ENTRY: usize = 64;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

/// Entry flags: a directory hiding lower layers' entries under it, and one
/// the layer has only as the parent of its entries.
pub const OPAQUE: u32 = 1;
pub const IMPLIED: u32 = 2;

#[derive(Clone, Copy)]
pub struct Image<'a>(&'a [u8]);

#[derive(Clone, Copy)]
pub struct Entry {
    pub index: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// In an index, `hash` of the name.
    pub hash: u32,
    name_off: u64,
    name_len: u32,
    /// Names (entries) of this inode; a directory's, as the format says.
    pub nlink: u32,
    pub mtime: i64,
    pub size: u64,
    /// Where a file's or symlink's data starts (in an index, on the disk),
    /// or a directory's first child.
    pub off: u64,
    /// The index of the inode's first entry: hard links share it.
    pub ino: u32,
    pub flags: u32,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_whiteout(&self) -> bool {
        self.mode & S_IFMT == 0
    }

    /// Append it to `out` as the format writes it (its `index` is where).
    #[cfg(feature = "std")]
    fn put(&self, out: &mut std::vec::Vec<u8>) {
        out.extend(self.mode.to_le_bytes());
        out.extend(self.uid.to_le_bytes());
        out.extend(self.gid.to_le_bytes());
        out.extend(self.hash.to_le_bytes());
        out.extend(self.name_off.to_le_bytes());
        out.extend(self.name_len.to_le_bytes());
        out.extend(self.nlink.to_le_bytes());
        out.extend(self.mtime.to_le_bytes());
        out.extend(self.size.to_le_bytes());
        out.extend(self.off.to_le_bytes());
        out.extend(self.ino.to_le_bytes());
        out.extend(self.flags.to_le_bytes());
    }
}

impl<'a> Image<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Image(bytes)
    }

    /// The layer or index at `at`, which runs to its entries' end (they
    /// come last).
    ///
    /// # Safety
    /// A layer or an index is at `at`, and stays there.
    pub unsafe fn at(at: *const u8) -> Image<'static> {
        let header = unsafe { core::slice::from_raw_parts(at, 16) };
        let head = Image(header);
        let len = head.u64_at(8) as usize + head.entries() * ENTRY;
        Image(unsafe { core::slice::from_raw_parts(at, len) })
    }

    /// Its length to its last page's end: where the next one starts.
    pub fn span(&self) -> usize {
        self.0.len().next_multiple_of(4096)
    }

    fn u32_at(&self, o: usize) -> u32 {
        u32::from_le_bytes(self.0[o..o + 4].try_into().unwrap())
    }

    fn u64_at(&self, o: usize) -> u64 {
        u64::from_le_bytes(self.0[o..o + 8].try_into().unwrap())
    }

    /// How many entries there are.
    pub fn entries(&self) -> usize {
        self.u64_at(0) as usize
    }

    pub fn entry(&self, index: u32) -> Entry {
        let o = self.u64_at(8) as usize + index as usize * ENTRY;
        Entry {
            index,
            mode: self.u32_at(o),
            uid: self.u32_at(o + 4),
            gid: self.u32_at(o + 8),
            hash: self.u32_at(o + 12),
            name_off: self.u64_at(o + 16),
            name_len: self.u32_at(o + 24),
            nlink: self.u32_at(o + 28),
            mtime: self.u64_at(o + 32) as i64,
            size: self.u64_at(o + 40),
            off: self.u64_at(o + 48),
            ino: self.u32_at(o + 56),
            flags: self.u32_at(o + 60),
        }
    }

    pub fn root(&self) -> Entry {
        self.entry(0)
    }

    pub fn name(&self, e: &Entry) -> &'a [u8] {
        &self.0[e.name_off as usize..][..e.name_len as usize]
    }

    /// A file's contents or a symlink's target, in a layer.
    pub fn data(&self, e: &Entry) -> &'a [u8] {
        &self.0[e.off as usize..][..e.size as usize]
    }

    pub fn children(&self, dir: &Entry) -> impl Iterator<Item = Entry> + use<'a> {
        let img = *self;
        (dir.off as u32..(dir.off + dir.size) as u32).map(move |i| img.entry(i))
    }

    /// A layer's `dir`'s child `name`, by binary search.
    pub fn child(&self, dir: &Entry, name: &[u8]) -> Option<Entry> {
        self.search(dir, |e| self.name(e).cmp(name))
    }

    /// An index's `dir`'s child `name`, whose `hash` is `hash`, by binary
    /// search.
    pub fn find(&self, dir: &Entry, hash: u32, name: &[u8]) -> Option<Entry> {
        self.search(dir, |e| e.hash.cmp(&hash).then_with(|| self.name(e).cmp(name)))
    }

    /// The child of `dir` for which `order` (of a child to the one sought)
    /// is equal.
    fn search(&self, dir: &Entry, order: impl Fn(&Entry) -> Ordering) -> Option<Entry> {
        let mut low = dir.off as u32;
        let mut high = (dir.off + dir.size) as u32;
        while low < high {
            let mid = low + (high - low) / 2;
            let e = self.entry(mid);
            match order(&e) {
                Ordering::Less => low = mid + 1,
                Ordering::Greater => high = mid,
                Ordering::Equal => return Some(e),
            }
        }
        None
    }
}

/// A name's hash, the order of an index's directory: FxHash's, unseeded,
/// so the same in every build and run.
pub fn hash(name: &[u8]) -> u32 {
    use core::hash::Hasher;
    let mut hasher = rustc_hash::FxHasher::default();
    hasher.write(name);
    (hasher.finish() >> 32) as u32
}
