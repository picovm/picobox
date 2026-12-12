//! Our image format: one layer of a container image's file system,
//! converted once on the host (`nook pull`) and used in place by the guest
//! kernel, each VM in its own copy (the host's file is never written). An
//! image is its layers, oldest first, which the kernel merges (`merge`) as
//! it reads a directory. The format is the contract between the two, so
//! writer, reader, and the merge live here together.
//!
//! ```text
//! 0   entry count, u64
//! 8   offset of the entries, u64
//! 16  file data, names, and symlink targets, at offsets the entries give
//!     then the entries, ENTRY bytes each; entry 0 is the root directory
//! ```
//!
//! The format has no magic or version: the host's layer cache names it
//! (crates/host/src/store.rs), and only this build writes and reads it.
//!
//! The entries come last so that a writer can stream file data out as
//! the layer is read and add the entries once its tree is final. Each file's
//! data starts at a multiple of 4096 and has its pages to itself (zeros
//! after it to the next page), so that the kernel can map them in place and
//! write the file there.
//!
//! Entry fields (little-endian): mode (type and permissions), uid, gid,
//! parent index, name offset and length, link count, mtime, size, `off`,
//! inode, and flags. For a file or symlink, `size` bytes of data (the
//! contents or the target) start at offset `off`; for a directory, its
//! `size` children are entries `off..`, sorted by name (the kernel lists
//! them in order). Hard links are entries with the same inode: the index of
//! the first of them, in the same layer. A whiteout (an entry of no type,
//! mode 0) hides its name in lower layers; a directory's flags say whether
//! it hides what lower layers have under it (`OPAQUE`), and whether the
//! layer only implies it, holding entries under it, so its metadata is a
//! lower layer's (`IMPLIED`).

#![no_std]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

#[cfg(feature = "std")]
mod builder;
#[cfg(feature = "std")]
pub use builder::{Builder, Kind, Node};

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
    pub parent: u32,
    name_off: u64,
    name_len: u32,
    /// Names (entries) of this inode; directories leave it to the reader.
    pub nlink: u32,
    pub mtime: i64,
    pub size: u64,
    off: u64,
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
}

impl<'a> Image<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Image(bytes)
    }

    /// The layer at `at`, which runs to its entries' end (they come last).
    ///
    /// # Safety
    /// A layer is at `at`, and stays there.
    pub unsafe fn at(at: *const u8) -> Image<'static> {
        let header = unsafe { core::slice::from_raw_parts(at, 16) };
        let head = Image(header);
        let len = head.u64_at(8) as usize + head.entries() * ENTRY;
        Image(unsafe { core::slice::from_raw_parts(at, len) })
    }

    /// Its length to its last page's end: where the next layer starts.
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
            parent: self.u32_at(o + 12),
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

    /// A file's contents or a symlink's target.
    pub fn data(&self, e: &Entry) -> &'a [u8] {
        &self.0[e.off as usize..][..e.size as usize]
    }

    pub fn children(&self, dir: &Entry) -> impl Iterator<Item = Entry> + use<'a> {
        let img = *self;
        (dir.off as u32..(dir.off + dir.size) as u32).map(move |i| img.entry(i))
    }

    /// `dir`'s child `name`, by binary search: children are sorted by name.
    pub fn child(&self, dir: &Entry, name: &[u8]) -> Option<Entry> {
        let mut low = dir.off as u32;
        let mut high = (dir.off + dir.size) as u32;
        while low < high {
            let mid = low + (high - low) / 2;
            let e = self.entry(mid);
            match self.name(&e).cmp(name) {
                Ordering::Less => low = mid + 1,
                Ordering::Greater => high = mid,
                Ordering::Equal => return Some(e),
            }
        }
        None
    }
}

/// An entry of an image: its layer (the oldest is 0) and its index there.
pub type At = (usize, u32);

/// A name in a directory of several layers: the newest layer that has it,
/// its entry there (with a lower layer's metadata if that one is only
/// implied), and, for a directory, its entry in each layer whose entries
/// under it show, newest first (`merge` reads them).
pub struct Merged {
    pub layer: usize,
    pub entry: Entry,
    pub sources: Vec<At>,
    /// Lower layers' entries under it don't show (an opaque directory).
    opaque: bool,
    /// Nothing lower shows: it, or a lower layer's entry, isn't a directory.
    closed: bool,
}

impl Merged {
    fn new(layer: usize, entry: Entry) -> Self {
        let dir = entry.is_dir();
        let sources = if dir { vec![(layer, entry.index)] } else { Vec::new() };
        Merged { layer, entry, sources, opaque: entry.flags & OPAQUE != 0, closed: !dir }
    }

    /// The same name in a lower layer: under a directory, its entries show
    /// too, unless one above hid them, and it gives an implied directory
    /// its metadata.
    fn lower(&mut self, layer: usize, e: Entry) {
        if self.closed || !e.is_dir() {
            self.closed = true;
            return;
        }
        if self.entry.flags & IMPLIED != 0 && e.flags & IMPLIED == 0 {
            let Entry { mode, uid, gid, mtime, .. } = e;
            self.entry =
                Entry { mode, uid, gid, mtime, flags: self.entry.flags & !IMPLIED, ..self.entry };
        }
        if !self.opaque {
            self.sources.push((layer, e.index));
            self.opaque = e.flags & OPAQUE != 0;
        }
    }

    /// Whether lower layers can add nothing: no entries, nor metadata.
    fn done(&self) -> bool {
        self.closed || self.opaque && self.entry.flags & IMPLIED == 0
    }
}

/// What shows of one name, given its entry in each layer that has it,
/// newest first: nothing under a whiteout.
fn fold(mut found: impl Iterator<Item = (usize, Entry)>) -> Option<Merged> {
    let (layer, e) = found.next()?;
    if e.is_whiteout() {
        return None;
    }
    let mut m = Merged::new(layer, e);
    while !m.done()
        && let Some((layer, e)) = found.next()
    {
        m.lower(layer, e);
    }
    Some(m)
}

/// The root of `layers` (oldest first).
pub fn root(layers: &[Image]) -> Merged {
    fold((0..layers.len()).rev().map(|layer| (layer, layers[layer].root()))).unwrap()
}

/// A directory's entries, its `sources` (`Merged`'s) merged, as the OCI
/// image spec merges layers: a name is the newest layer's, a whiteout hides
/// it in the layers below, and a directory's entries are those of every
/// layer down to one that hides what is below it. `each` gets them in
/// order of name.
pub fn merge<'a>(layers: &[Image<'a>], sources: &[At], mut each: impl FnMut(&'a [u8], Merged)) {
    if let &[(layer, index)] = sources {
        // Most directories are in one layer: its entries, as they are.
        let img = layers[layer];
        for e in img.children(&img.entry(index)).filter(|e| !e.is_whiteout()) {
            each(img.name(&e), Merged::new(layer, e));
        }
        return;
    }
    // Each layer's entries are sorted: merged in one pass a layer, newest
    // first, whiteouts kept until the end to hide names below them.
    let mut merged: Vec<(&[u8], Merged)> = Vec::new();
    for &(layer, index) in sources {
        let img = layers[layer];
        let dir = img.entry(index);
        let mut lower = img.children(&dir).map(|e| (img.name(&e), e)).peekable();
        let mut upper = core::mem::take(&mut merged).into_iter().peekable();
        merged.reserve(upper.len() + dir.size as usize);
        loop {
            match (upper.peek(), lower.peek()) {
                (Some((above, _)), Some((name, _))) if above == name => {
                    // A whiteout above is closed: it hides this.
                    let (name, mut m) = upper.next().unwrap();
                    let (_, e) = lower.next().unwrap();
                    m.lower(layer, e);
                    merged.push((name, m));
                }
                (Some((above, _)), Some((name, _))) if above < name => {
                    merged.push(upper.next().unwrap());
                }
                (_, Some(_)) => {
                    let (name, e) = lower.next().unwrap();
                    merged.push((name, Merged::new(layer, e)));
                }
                (Some(_), None) => merged.push(upper.next().unwrap()),
                (None, None) => break,
            }
        }
    }
    for (name, m) in merged.into_iter().filter(|(_, m)| !m.entry.is_whiteout()) {
        each(name, m);
    }
}

/// The entry `merge` would give for `name`, found in each layer by binary
/// search, the other names left unread.
pub fn find(layers: &[Image], sources: &[At], name: &[u8]) -> Option<Merged> {
    fold(sources.iter().filter_map(|&(layer, index)| {
        let img = layers[layer];
        Some((layer, img.child(&img.entry(index), name)?))
    }))
}

/// How many directories `merge` would give, without making its entries
/// when the directory is in one layer (stat counts an unread one's).
pub fn subdirs(layers: &[Image], sources: &[At]) -> usize {
    if let &[(layer, index)] = sources {
        let img = layers[layer];
        return img.children(&img.entry(index)).filter(Entry::is_dir).count();
    }
    let mut dirs = 0;
    merge(layers, sources, |_, m| {
        if m.entry.is_dir() {
            dirs += 1;
        }
    });
    dirs
}
