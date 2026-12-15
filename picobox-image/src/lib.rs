//! Our image format, its layout and its reader: each layer of a container
//! image is converted once on the host into its blocks and its changeset,
//! and the changesets are merged into the image's metadata, which the guest
//! kernel reads where it is mapped (`Meta`), with files' data in place in
//! the blocks. The layout is the contract between this `no_std` reader and
//! the writers, picobox-oci's (on the host, `std`).
//!
//! A layer's blocks:
//!
//! ```text
//! 0     a page of zeros
//! 4096  file data, each file from a page boundary
//! ```
//!
//! Each file's data starts at a page boundary and has its pages to itself,
//! so that the kernel can map them in place. A layer's changeset
//! (picobox-oci's `Changeset`) is its paths and what each is, in JSON, kept
//! apart from the blocks so that the metadata's format can change without
//! converting the layers again.
//!
//! The formats have no magic or version: only this build writes and reads
//! them.
//!
//! An image's metadata is the image as the guest sees it, its layers merged
//! as the OCI image spec merges them (a whiteout leaves no name). The
//! layers' blocks lie oldest first from `picobox_abi::LAYERS`, each from a
//! 2 MiB boundary; the metadata is at `picobox_abi::META`. Its parts are
//! views of the bytes, one cast each, on x86-64:
//!
//! ```text
//! Superblock
//! dirents   16 bytes each, names, each directory's children together
//!           (its inode says where they start and how many)
//! inodes    32 bytes each, what the dirents name, by their place, which
//!           is their inode number too: inode 0 is empty, as 0 is no
//!           inode, and the root is inode 1 (`ROOT`)
//! perms     12 bytes each, the distinct (mode, uid, gid) the inodes have
//! names     names and symlinks' targets, each once
//! ```

#![no_std]
// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use core::cmp::Ordering;
use core::mem::size_of;
use core::slice;

/// Our init's name (picobox-init's binary), a file in the root of our
/// layer over every image.
pub const INIT_NAME: &str = "pbox-init";

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFCHR: u32 = 0o020000;

/// A device number's low bits, its minor, under its major (`st_rdev`'s
/// encoding for small numbers, Linux's).
pub const MINOR_BITS: u32 = 8;

/// The number of the device `major`:`minor`.
pub const fn device(major: u32, minor: u32) -> u32 {
    (major << MINOR_BITS) | minor
}

/// The devices the kernel answers, by their numbers (Linux's).
pub const DEV_NULL: u32 = device(1, 3);
pub const DEV_ZERO: u32 = device(1, 5);
pub const DEV_RANDOM: u32 = device(1, 8);
pub const DEV_URANDOM: u32 = device(1, 9);
pub const DEV_TTY: u32 = device(5, 0);
pub const DEV_PTMX: u32 = device(5, 2);

/// The root directory's inode.
pub const ROOT: u32 = 1;

/// Symlinks one path may pass through, as Linux: the kernel's walks
/// (`fs::walk`) and the host's (`walk`, for `pbox build`'s COPY).
pub const MAX_SYMLINKS: u32 = 40;

/// At the metadata's start (a page boundary, so every part is aligned).
#[repr(C)]
struct Superblock {
    dirents: u32,
    inodes: u32,
    names: u32,
    perms: u32,
}

/// A name in a directory: 16 bytes, so a page holds 256.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Dirent {
    /// The name's first eight bytes (`key`): a search compares them
    /// before the name, which it reads only on a tie.
    pub key: u64,
    /// The name: its place in the names (the low 24 bits) and its length
    /// (the top 8), so that a search reads no name of up to eight bytes.
    name: u32,
    /// Its inode (the low 28 bits) and the inode's type (the top 4), so that
    /// a listing (getdents' `d_type`) reads dirents and names alone.
    ino_ty: u32,
}

/// The dirent's bits that hold its inode, and its name's place.
const INO_BITS: u32 = 28;
pub const NAME_BITS: u32 = 24;
/// Where a mode's type (`S_IFMT`) starts, shifted down to fit `ino_ty`'s top.
const TYPE_SHIFT: u32 = S_IFMT.trailing_zeros();

impl Dirent {
    pub fn new(key: u64, name: u32, name_len: usize, ino: u32, ty: u32) -> Dirent {
        assert!(ino < 1 << INO_BITS, "an image of 2^28 inodes or more");
        assert!(name < 1 << NAME_BITS, "an image's names past 16 MiB");
        assert!(name_len < 256, "a name past 255 bytes");
        let name = name | ((name_len as u32) << NAME_BITS);
        let ino_ty = ino | ((ty >> TYPE_SHIFT) << INO_BITS);
        Dirent { key, name, ino_ty }
    }

    pub fn name_len(&self) -> usize {
        (self.name >> NAME_BITS) as usize
    }

    pub fn ino(&self) -> u32 {
        self.ino_ty & ((1 << INO_BITS) - 1)
    }

    pub fn ty(&self) -> u32 {
        (self.ino_ty >> INO_BITS) << TYPE_SHIFT
    }
}

/// A file, symlink, directory, or character device: 32 bytes, so a page
/// holds 128.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Inode {
    /// What stat says of it, as the kernel's vnodes keep it too.
    pub stat: Stat,
    /// A file's first page in the image's layers, a symlink's target in
    /// the names, a directory's first child dirent, a device's number
    /// (`st_rdev`).
    pub off: u32,
    /// A directory's one parent (the root's is itself), by its place in
    /// the inodes; 0, no inode, for anything else. Only
    /// `walk`'s `..` reads it.
    pub parent: u32,
}

/// What stat(2) says of a file but its number and device: an image inode's,
/// and the kernel's vnodes'.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Stat {
    /// Its mode and owner, by their place in the perms: an image has few
    /// distinct ones, so each is stored once.
    pub perm_index: u32,
    /// A file's or symlink's names; a directory's 2 and one per
    /// subdirectory.
    pub nlink: u32,
    /// Its last change, in ns since 1970.
    pub mtime: i64,
    /// A file's or symlink's length; a directory's number of children.
    pub size: u64,
}

/// An inode's type and permissions, as in `st_mode`, and its owner.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
pub struct Perm {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

const _: () = assert!(size_of::<Dirent>() == 16 && size_of::<Inode>() == 32);

#[derive(Clone, Copy)]
pub struct Meta<'a> {
    pub dirents: &'a [Dirent],
    pub inodes: &'a [Inode],
    pub perms: &'a [Perm],
    pub names: &'a [u8],
}

impl Superblock {
    /// The length of the metadata it heads.
    fn len(&self) -> usize {
        size_of::<Superblock>()
            + self.dirents as usize * size_of::<Dirent>()
            + self.inodes as usize * size_of::<Inode>()
            + self.perms as usize * size_of::<Perm>()
            + self.names as usize
    }
}

impl Meta<'static> {
    /// No files: the kernel's metadata until boot reads the image's.
    pub const EMPTY: Meta<'static> = Meta { dirents: &[], inodes: &[], perms: &[], names: &[] };

    /// The metadata at `at`.
    ///
    /// # Safety
    /// Metadata is at `at`, from a page boundary, and stays there.
    pub unsafe fn at(at: *const u8) -> Meta<'static> {
        // SAFETY: the metadata starts with its Superblock (integers alone), at a
        // page boundary, so aligned.
        let len = unsafe { &*at.cast::<Superblock>() }.len();
        // SAFETY: the metadata is the `len` bytes its Superblock says, and stays.
        Meta::new(unsafe { slice::from_raw_parts(at, len) })
    }
}

impl<'a> Meta<'a> {
    /// Its superblock's bytes, which `tables` follow: as `new` reads them.
    pub fn superblock(&self) -> [u8; size_of::<Superblock>()] {
        let superblock = Superblock {
            dirents: fits(self.dirents.len()),
            inodes: fits(self.inodes.len()),
            names: fits(self.names.len()),
            perms: fits(self.perms.len()),
        };
        as_bytes(slice::from_ref(&superblock)).try_into().unwrap()
    }

    /// Its tables' bytes, in their order after the superblock.
    pub fn tables(&self) -> [&'a [u8]; 4] {
        [as_bytes(self.dirents), as_bytes(self.inodes), as_bytes(self.perms), self.names]
    }

    /// The metadata that `bytes` start with (from a page boundary).
    pub fn new(bytes: &'a [u8]) -> Meta<'a> {
        let mut rest = bytes;
        let sb = &table::<Superblock>(&mut rest, 1)[0];
        let dirents = table(&mut rest, sb.dirents);
        let inodes = table(&mut rest, sb.inodes);
        let perms = table(&mut rest, sb.perms);
        let names = table(&mut rest, sb.names);
        Meta { dirents, inodes, perms, names }
    }

    pub fn inode(&self, e: &Dirent) -> &'a Inode {
        &self.inodes[e.ino() as usize]
    }

    pub fn perm(&self, i: &Inode) -> &'a Perm {
        &self.perms[i.stat.perm_index as usize]
    }

    #[inline]
    pub fn name(&self, e: &Dirent) -> &'a [u8] {
        let at = e.name & ((1 << NAME_BITS) - 1);
        &self.names[at as usize..][..e.name_len()]
    }

    /// A symlink's target.
    pub fn target(&self, i: &Inode) -> &'a [u8] {
        &self.names[i.off as usize..][..i.stat.size as usize]
    }

    /// A directory's children: its `size` dirents from its `off`.
    #[inline]
    pub fn children(&self, dir: &Inode) -> &'a [Dirent] {
        &self.dirents[dir.off as usize..][..dir.stat.size as usize]
    }

    /// Where `name` is among a directory's `children` (sorted by name), or
    /// would be, by binary search, comparing keys before names.
    pub fn search(&self, children: &[Dirent], name: &[u8]) -> Result<usize, usize> {
        // No children (as every directory a program made has): no key to
        // make, which startup does often.
        if children.is_empty() {
            return Err(0);
        }
        let key = key(name);
        children.binary_search_by(|e| self.order(e, key, name))
    }

    /// How `e` orders against `name`, whose `key` is `key`: two names of at
    /// most eight bytes with one key are the same, unread.
    #[inline]
    pub fn order(&self, e: &Dirent, key: u64, name: &[u8]) -> Ordering {
        e.key.cmp(&key).then_with(|| {
            let both_in_key = name.len() <= 8 && e.name_len() <= 8;
            if both_in_key { Ordering::Equal } else { self.name(e).cmp(name) }
        })
    }

    /// Inode `ino`'s mode, its type and permissions.
    pub fn mode(&self, ino: u32) -> u32 {
        self.perm(&self.inodes[ino as usize]).mode
    }

    /// The inode `path` names from the directory `dir`, as the kernel's
    /// `fs::walk` finds it: symlinks followed, `MAX_SYMLINKS` at most; a
    /// name under a non-directory, or a trailing slash on one, names
    /// nothing. For the host, to find paths in an image.
    pub fn walk(&self, dir: u32, path: &[u8]) -> Option<u32> {
        self.walk_from(dir, path, &mut 0)
    }

    /// `walk`, `links` symlinks followed so far.
    fn walk_from(&self, mut dir: u32, path: &[u8], links: &mut u32) -> Option<u32> {
        if path.is_empty() {
            return None;
        }
        for name in path.split(|&b| b == b'/').filter(|name| !name.is_empty()) {
            if self.mode(dir) & S_IFMT != S_IFDIR {
                return None;
            }
            let inode = &self.inodes[dir as usize];
            dir = match name {
                b"." => dir,
                b".." => inode.parent,
                _ => {
                    let children = self.children(inode);
                    let found = children[self.search(children, name).ok()?];
                    if found.ty() != S_IFLNK {
                        found.ino()
                    } else if *links == MAX_SYMLINKS {
                        return None;
                    } else {
                        *links += 1;
                        let target = self.target(self.inode(&found));
                        let from = if target.starts_with(b"/") { ROOT } else { dir };
                        self.walk_from(from, target, links)?
                    }
                }
            };
        }
        let is_dir = self.mode(dir) & S_IFMT == S_IFDIR;
        (is_dir || !path.ends_with(b"/")).then_some(dir)
    }
}

/// The first `n` `T`s of `bytes`, cast in place; `bytes` goes on past them.
fn table<'a, T>(bytes: &mut &'a [u8], n: u32) -> &'a [T] {
    let (part, rest) = bytes.split_at(n as usize * size_of::<T>());
    *bytes = rest;
    assert!(part.as_ptr().cast::<T>().is_aligned());
    // SAFETY: `part` is `n` `T`s' bytes, aligned, and borrowed as long; `T`
    // is a superblock, dirent, inode, perm, or byte, integers alone, so any bytes
    // are one.
    unsafe { slice::from_raw_parts(part.as_ptr().cast(), n as usize) }
}

/// A name's first eight bytes as a number, in their order: a shorter name
/// is padded with zeros, which no name holds. A shorter one's bytes are
/// shifted in one at a time: copying them, a length not known until run
/// time, would be a call to memcpy, the most of a lookup.
#[inline]
pub fn key(name: &[u8]) -> u64 {
    if let Some(first) = name.first_chunk::<8>() {
        return u64::from_be_bytes(*first);
    }
    let bytes = name.iter().fold(0, |key, &b| key << 8 | b as u64);
    bytes.checked_shl(8 * (8 - name.len() as u32)).unwrap_or(0) // none: all zeros
}

/// `n` as the metadata's `u32`: an image too large for it fails its import.
pub fn fits(n: impl TryInto<u32>) -> u32 {
    n.try_into().ok().expect("an image larger than its metadata holds")
}

/// `values`' bytes, as the metadata lays them out: only for its `repr(C)`
/// structs, which have no implicit padding (uninitialized bytes otherwise).
fn as_bytes<T>(values: &[T]) -> &[u8] {
    // SAFETY: `values`' own bytes, borrowed as long, each initialized: `T` is
    // one of the metadata's structs, with no padding.
    unsafe { slice::from_raw_parts(values.as_ptr().cast(), size_of_val(values)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name's key is its first eight bytes, big-endian, zero-padded, at
    /// every length around eight.
    #[test]
    fn a_name_s_key_is_its_first_eight_bytes() {
        let name = b"abcdefghij";
        for len in 0..=9 {
            let mut padded = [0; 8];
            let n = len.min(8);
            padded[..n].copy_from_slice(&name[..n]);
            assert_eq!(key(&name[..len]), u64::from_be_bytes(padded), "a name of {len} bytes");
        }
        assert!(key(b"a") < key(b"a\x01"));
    }
}
