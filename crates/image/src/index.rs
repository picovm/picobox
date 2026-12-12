//! An index (lib.rs says what it is: a layer's tree, or an image's),
//! read where it is mapped: its parts are views of the bytes as they lie,
//! one cast each, no field decoded. One build writes and reads it, on
//! x86-64 (little-endian).
//!
//! ```text
//! Header
//! entries   ENTRY bytes each, names; entry 0 is the root directory
//! inodes    INODE bytes each, what the entries name
//! metas     each mode, uid, and gid an inode has, once
//! names     names and symlinks' targets, each once
//! ```

use core::cmp::Ordering;
use core::mem::size_of;
use core::slice;

/// At the index's start (a page boundary, so every part is aligned).
#[repr(C)]
pub struct Header {
    pub entries: u32,
    pub inodes: u32,
    pub metas: u32,
    pub names: u32,
}

/// A name in a directory: 24 bytes, so a page holds 170.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Entry {
    /// The name's first eight bytes, big-endian, zeros past its end
    /// (`key`): a search compares them before the name, which it reads
    /// only on a tie (bbtree's inline keys).
    pub key: u64,
    /// The name, in the names.
    pub name: u32,
    pub name_len: u32,
    /// What it names, in the inodes: two entries of one inode are hard links.
    pub ino: u32,
    /// Padding made a field, here and in `Inode`, so that writing the
    /// struct's bytes writes no uninitialized ones.
    pub _pad: u32,
}

/// A file, symlink, or directory: 32 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Inode {
    /// Its mode, uid, and gid, in the metas.
    pub meta: u32,
    /// A file's or symlink's names; a directory's 2 and one per
    /// subdirectory.
    pub nlink: u32,
    /// A file's first page on the disk (a layer's: in the layer), a
    /// symlink's target in the names, a directory's first child entry.
    pub off: u32,
    pub _pad: u32,
    pub mtime: i64,
    /// A file's or symlink's length; a directory's number of children.
    pub size: u64,
}

pub const ENTRY: usize = size_of::<Entry>();
pub const INODE: usize = size_of::<Inode>();
const _: () = assert!(ENTRY == 24 && INODE == 32);

#[repr(C)]
pub struct Meta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Copy)]
pub struct Index<'a> {
    pub entries: &'a [Entry],
    pub inodes: &'a [Inode],
    metas: &'a [Meta],
    names: &'a [u8],
    /// Its length in bytes.
    len: usize,
}

impl Header {
    /// The length of the index it heads.
    fn len(&self) -> usize {
        size_of::<Header>()
            + self.entries as usize * ENTRY
            + self.inodes as usize * INODE
            + self.metas as usize * size_of::<Meta>()
            + self.names as usize
    }
}

impl Inode {
    pub fn children(&self) -> usize {
        self.size as usize
    }
}

impl Index<'static> {
    pub const EMPTY: Index<'static> =
        Index { entries: &[], inodes: &[], metas: &[], names: &[], len: 0 };

    /// The index at `at`.
    ///
    /// # Safety
    /// An index is at `at`, from a page boundary, and stays there.
    pub unsafe fn at(at: *const u8) -> Index<'static> {
        let len = unsafe { &*at.cast::<Header>() }.len();
        Index::new(unsafe { slice::from_raw_parts(at, len) })
    }
}

impl<'a> Index<'a> {
    /// The index that `bytes` start with (from a page boundary).
    pub fn new(bytes: &'a [u8]) -> Index<'a> {
        let mut rest = bytes;
        let h = &table::<Header>(&mut rest, 1)[0];
        let entries = table(&mut rest, h.entries);
        let inodes = table(&mut rest, h.inodes);
        let metas = table(&mut rest, h.metas);
        let names = table(&mut rest, h.names);
        Index { entries, inodes, metas, names, len: h.len() }
    }

    /// Its length to its last page's end.
    pub fn span(&self) -> usize {
        self.len.next_multiple_of(4096)
    }

    pub fn inode(&self, e: &Entry) -> &'a Inode {
        &self.inodes[e.ino as usize]
    }

    pub fn meta(&self, i: &Inode) -> &'a Meta {
        &self.metas[i.meta as usize]
    }

    pub fn name(&self, e: &Entry) -> &'a [u8] {
        &self.names[e.name as usize..][..e.name_len as usize]
    }

    /// A symlink's target.
    pub fn target(&self, i: &Inode) -> &'a [u8] {
        &self.names[i.off as usize..][..i.size as usize]
    }

    pub fn children(&self, dir: &Inode) -> &'a [Entry] {
        &self.entries[dir.off as usize..][..dir.children()]
    }

    /// `dir`'s child `name`, by binary search.
    pub fn find(&self, dir: &Inode, name: &[u8]) -> Option<&'a Entry> {
        Some(&self.children(dir)[self.search(dir, name).ok()?])
    }

    /// Where `name` is among `dir`'s children (sorted by name), or would
    /// be, by binary search, comparing keys before names.
    pub fn search(&self, dir: &Inode, name: &[u8]) -> Result<usize, usize> {
        let key = key(name);
        self.children(dir).binary_search_by(|e| self.order(e, key, name))
    }

    /// How `e` orders against `name`, whose `key` is `key`: two names of at
    /// most eight bytes with one key are the same, unread.
    pub fn order(&self, e: &Entry, key: u64, name: &[u8]) -> Ordering {
        e.key.cmp(&key).then_with(|| match name.len() <= 8 && e.name_len <= 8 {
            true => Ordering::Equal,
            false => self.name(e).cmp(name),
        })
    }
}

/// The first `n` `T`s of `bytes`, cast in place; `bytes` goes on past them.
fn table<'a, T>(bytes: &mut &'a [u8], n: u32) -> &'a [T] {
    let (part, rest) = bytes.split_at(n as usize * size_of::<T>());
    *bytes = rest;
    assert!(part.as_ptr().cast::<T>().is_aligned());
    unsafe { slice::from_raw_parts(part.as_ptr().cast(), n as usize) }
}

/// A name's first eight bytes as a number, in their order: a shorter name
/// is padded with zeros, which no name holds.
pub fn key(name: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    let n = name.len().min(8);
    bytes[..n].copy_from_slice(&name[..n]);
    u64::from_be_bytes(bytes)
}

/// An index being made: its tables in memory, names and metas each stored
/// once, written out whole (`write`).
#[cfg(feature = "std")]
#[derive(Default)]
pub(crate) struct Tables<'a> {
    pub entries: std::vec::Vec<Entry>,
    pub inodes: std::vec::Vec<Inode>,
    metas: std::vec::Vec<Meta>,
    meta_of: std::collections::HashMap<(u32, u32, u32), u32>,
    names: std::vec::Vec<u8>,
    name_of: std::collections::HashMap<&'a [u8], u32>,
}

#[cfg(feature = "std")]
impl<'a> Tables<'a> {
    /// Where `bytes` are in the names.
    pub fn name(&mut self, bytes: &'a [u8]) -> u32 {
        *self.name_of.entry(bytes).or_insert_with(|| {
            self.names.extend(bytes);
            fits(self.names.len() - bytes.len())
        })
    }

    pub fn entry(&mut self, name: &'a [u8], ino: u32) {
        let at = self.name(name);
        let entry = Entry { key: key(name), name: at, name_len: fits(name.len()), ino, _pad: 0 };
        self.entries.push(entry);
    }

    /// A new inode, of `mode`, `uid`, and `gid`: where it is.
    pub fn inode(
        &mut self,
        (mode, uid, gid): (u32, u32, u32),
        nlink: u32,
        off: u32,
        mtime: i64,
        size: u64,
    ) -> u32 {
        let metas = &mut self.metas;
        let meta = *self.meta_of.entry((mode, uid, gid)).or_insert_with(|| {
            metas.push(Meta { mode, uid, gid });
            fits(metas.len() - 1)
        });
        self.inodes.push(Inode { meta, nlink, off, _pad: 0, mtime, size });
        fits(self.inodes.len() - 1)
    }

    pub fn write(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let header = Header {
            entries: fits(self.entries.len()),
            inodes: fits(self.inodes.len()),
            metas: fits(self.metas.len()),
            names: fits(self.names.len()),
        };
        out.write_all(as_bytes(slice::from_ref(&header)))?;
        out.write_all(as_bytes(&self.entries))?;
        out.write_all(as_bytes(&self.inodes))?;
        out.write_all(as_bytes(&self.metas))?;
        out.write_all(&self.names)
    }
}

/// `n` as the index's `u32`: an image too large for it fails its import.
#[cfg(feature = "std")]
pub(crate) fn fits(n: impl TryInto<u32>) -> u32 {
    n.try_into().ok().expect("an image larger than an index holds")
}

/// `values`' bytes, as the index lays them out: only for its `repr(C)`
/// structs, which have no implicit padding (uninitialized bytes otherwise).
#[cfg(feature = "std")]
fn as_bytes<T>(values: &[T]) -> &[u8] {
    unsafe { slice::from_raw_parts(values.as_ptr().cast(), size_of_val(values)) }
}
