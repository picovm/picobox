//! An image's index (lib.rs says what it is), read where it is mapped:
//! its parts are views of the bytes as they lie, one cast each, no field
//! decoded. One build writes and reads it, on x86-64 (little-endian).
//!
//! ```text
//! Header
//! entries   ENTRY bytes each; entry 0 is the root directory
//! metas     each mode, uid, and gid an entry has, once
//! links     the files with hard links, by entry
//! names     names and symlinks' targets, each once
//! ```

use core::cmp::Ordering;
use core::mem::size_of;
use core::slice;

/// At the index's start (a page boundary, so every part is aligned).
#[repr(C)]
pub struct Header {
    pub entries: u32,
    pub metas: u32,
    pub links: u32,
    pub names: u32,
}

/// One name of the merged tree: 40 bytes, so a page holds 102.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Entry {
    /// The name's first eight bytes, big-endian, zeros past its end
    /// (`key`): a search compares them before the name, which it reads
    /// only on a tie (bbtree's inline keys).
    pub key: u64,
    /// The name, in the names.
    pub name: u32,
    pub name_len: u16,
    /// Its mode, uid, and gid, in the metas.
    pub meta: u16,
    /// A file's first page on the disk, a symlink's target in the names,
    /// a directory's first child.
    pub off: u32,
    pub mtime: i64,
    /// A file's or symlink's length; a directory's number of children,
    /// its link count above them (`<< 32`: 2 and one per subdirectory).
    pub size: u64,
}

pub const ENTRY: usize = size_of::<Entry>();
const _: () = assert!(ENTRY == 40);

#[repr(C)]
pub struct Meta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

/// A file with hard links: its entry, its inode (the first of its
/// entries), and how many names it has.
#[repr(C)]
pub struct Link {
    pub entry: u32,
    pub ino: u32,
    pub nlink: u32,
}

#[derive(Clone, Copy)]
pub struct Index<'a> {
    pub entries: &'a [Entry],
    metas: &'a [Meta],
    links: &'a [Link],
    names: &'a [u8],
}

impl Entry {
    pub fn children(&self) -> usize {
        self.size as u32 as usize
    }

    /// A directory's link count.
    pub fn dir_nlink(&self) -> u32 {
        (self.size >> 32) as u32
    }
}

impl Index<'static> {
    pub const EMPTY: Index<'static> = Index { entries: &[], metas: &[], links: &[], names: &[] };

    /// The index at `at`.
    ///
    /// # Safety
    /// An index is at `at`, from a page boundary, and stays there.
    pub unsafe fn at(at: *const u8) -> Index<'static> {
        unsafe {
            let header = &*at.cast::<Header>();
            let entries = at.add(size_of::<Header>()).cast::<Entry>();
            let entries = slice::from_raw_parts(entries, header.entries as usize);
            let metas = entries.as_ptr_range().end.cast::<Meta>();
            let metas = slice::from_raw_parts(metas, header.metas as usize);
            let links = metas.as_ptr_range().end.cast::<Link>();
            let links = slice::from_raw_parts(links, header.links as usize);
            let names = links.as_ptr_range().end.cast::<u8>();
            let names = slice::from_raw_parts(names, header.names as usize);
            Index { entries, metas, links, names }
        }
    }
}

impl<'a> Index<'a> {
    /// Its length to its last page's end.
    pub fn span(&self) -> usize {
        let start = self.entries.as_ptr() as usize - size_of::<Header>();
        (self.names.as_ptr_range().end as usize - start).next_multiple_of(4096)
    }

    pub fn meta(&self, e: &Entry) -> &'a Meta {
        &self.metas[e.meta as usize]
    }

    pub fn name(&self, e: &Entry) -> &'a [u8] {
        &self.names[e.name as usize..][..e.name_len as usize]
    }

    /// A symlink's target.
    pub fn target(&self, e: &Entry) -> &'a [u8] {
        &self.names[e.off as usize..][..e.size as usize]
    }

    pub fn children(&self, dir: &Entry) -> &'a [Entry] {
        &self.entries[dir.off as usize..][..dir.children()]
    }

    /// `dir`'s child `name`, by binary search: its index and its entry.
    pub fn find(&self, dir: &Entry, name: &[u8]) -> Option<(u32, &'a Entry)> {
        let at = self.search(dir, name).ok()?;
        Some((dir.off + at as u32, &self.children(dir)[at]))
    }

    /// Where `name` is among `dir`'s children (sorted by name), or would
    /// be, by binary search, comparing keys before names.
    pub fn search(&self, dir: &Entry, name: &[u8]) -> Result<usize, usize> {
        let key = key(name);
        self.children(dir).binary_search_by(|e| self.order(e, key, name))
    }

    /// Where `e` is from `name`, whose `key` is `key`: two names of at
    /// most eight bytes with one key are the same, unread.
    pub fn order(&self, e: &Entry, key: u64, name: &[u8]) -> Ordering {
        e.key.cmp(&key).then_with(|| match name.len() <= 8 && e.name_len <= 8 {
            true => Ordering::Equal,
            false => self.name(e).cmp(name),
        })
    }

    /// File `index`'s inode (its first entry) and link count.
    pub fn link(&self, index: u32) -> (u32, u32) {
        match self.links.binary_search_by_key(&index, |l| l.entry) {
            Ok(at) => (self.links[at].ino, self.links[at].nlink),
            Err(_) => (index, 1),
        }
    }
}

/// A name's first eight bytes as a number, in their order: a shorter name
/// is padded with zeros, which no name holds.
pub fn key(name: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    let n = name.len().min(8);
    bytes[..n].copy_from_slice(&name[..n]);
    u64::from_be_bytes(bytes)
}
