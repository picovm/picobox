//! Our read-only image format: a container image's file system, flattened
//! once on the host (`wl pull`) and read in place by the guest kernel.
//! The format is the contract between the two, so writer and reader live
//! here together.
//!
//! ```text
//! 0   magic, 8 bytes
//! 8   entry count, u64
//! 16  offset of the entries, u64
//! 24  file data, names, and symlink targets, at offsets the entries give
//!     then the entries, ENTRY bytes each; entry 0 is the root directory
//! ```
//!
//! The entries come last so that a writer can stream file data out as
//! layers are read and add the entries once the tree is final. The data of
//! a file of 4096 bytes or more starts at a multiple of 4096, so that its
//! pages can be mapped in place.
//!
//! Entry fields (little-endian): mode (type and permissions), uid, gid,
//! parent index, name offset and length, link count, mtime, size, `off`,
//! and inode. For a file or symlink, `size` bytes of data (the contents or
//! the target) start at offset `off`; for a directory, its `size` children
//! are entries `off..`, sorted by name, so lookup is a binary search. Hard
//! links are entries with the same inode: the index of the first of them.

#![no_std]

#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "std")]
mod builder;
#[cfg(feature = "std")]
pub use builder::{Blob, Builder, Kind, Node};

pub const MAGIC: [u8; 8] = *b"WLIMG\0\0\x03";
const ENTRY: usize = 64;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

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
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }
}

impl<'a> Image<'a> {
    pub fn new(bytes: &'a [u8]) -> Option<Self> {
        bytes.starts_with(&MAGIC).then_some(Image(bytes))
    }

    fn u32_at(&self, o: usize) -> u32 {
        u32::from_le_bytes(self.0[o..o + 4].try_into().unwrap())
    }

    fn u64_at(&self, o: usize) -> u64 {
        u64::from_le_bytes(self.0[o..o + 8].try_into().unwrap())
    }

    pub fn len(&self) -> usize {
        self.u64_at(8) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn entry(&self, index: u32) -> Entry {
        let o = self.u64_at(16) as usize + index as usize * ENTRY;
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
        assert!(!e.is_dir());
        &self.0[e.off as usize..][..e.size as usize]
    }

    pub fn children(&self, dir: &Entry) -> impl Iterator<Item = Entry> + '_ {
        assert!(dir.is_dir());
        (dir.off as u32..(dir.off + dir.size) as u32).map(|i| self.entry(i))
    }

    pub fn child(&self, dir: &Entry, name: &[u8]) -> Option<Entry> {
        let (mut lo, mut hi) = (dir.off as u32, (dir.off + dir.size) as u32);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e = self.entry(mid);
            match self.name(&e).cmp(name) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Some(e),
            }
        }
        None
    }
}
