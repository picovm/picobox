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

/// One name of the merged tree: 32 bytes, so a page holds 128.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Entry {
    /// The name's `hash`: a directory's children are in its order, then
    /// the name's.
    pub hash: u32,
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
const _: () = assert!(ENTRY == 32);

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

    /// `dir`'s child `name`, whose `hash` is `hash`, by binary search: its
    /// index and its entry.
    pub fn find(&self, dir: &Entry, hash: u32, name: &[u8]) -> Option<(u32, &'a Entry)> {
        let children = self.children(dir);
        let order = |e: &Entry| e.hash.cmp(&hash).then_with(|| self.name(e).cmp(name));
        let at = children.binary_search_by(order).ok()?;
        Some((dir.off + at as u32, &children[at]))
    }

    /// File `index`'s inode (its first entry) and link count.
    pub fn link(&self, index: u32) -> (u32, u32) {
        match self.links.binary_search_by_key(&index, |l| l.entry) {
            Ok(at) => (self.links[at].ino, self.links[at].nlink),
            Err(_) => (index, 1),
        }
    }
}
