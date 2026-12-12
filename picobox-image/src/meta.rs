//! Metadata (lib.rs says what it is: a layer's metadata, or an image's),
//! read where it is mapped: its parts are views of the bytes as they lie,
//! one cast each, no field decoded. One build writes and reads it, on
//! x86-64 (little-endian).
//!
//! ```text
//! Superblock
//! dirents   16 bytes each, names, each directory's children together
//!           (its dinode says where they start and how many)
//! inodes    32 bytes each, what the dirents name, by their place, which
//!           is their inode number too: inode 0 is empty, as 0 is no
//!           inode, and the root is inode 1 (`ROOT`)
//! perms     12 bytes each, the distinct (mode, uid, gid) the inodes have
//! names     names and symlinks' targets, each once
//! ```

use crate::{S_IFDIR, S_IFLNK, S_IFMT};
use core::cmp::Ordering;
use core::mem::size_of;
use core::slice;

/// The root directory's inode.
pub const ROOT: u32 = 1;

/// Symlinks one path may pass through, as Linux: the kernel's walks
/// (`fs::walk`) and the host's search for the boot command (`picobox_host::program`).
pub const MAX_SYMLINKS: u32 = 40;

/// At the metadata's start (a page boundary, so every part is aligned).
#[repr(C)]
pub struct Superblock {
    pub dirents: u32,
    pub dinodes: u32,
    pub names: u32,
    pub perms: u32,
}

/// A name in a directory: 16 bytes, so a page holds 256.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Dirent {
    /// The name's first eight bytes, big-endian, zeros past its end
    /// (`key`): a search compares them before the name, which it reads
    /// only on a tie (bbtree's inline keys).
    pub key: u64,
    /// The name: its place in the names (the low 24 bits) and its length
    /// (the top 8), so that a search reads no name of up to eight bytes.
    name: u32,
    /// What it names, in the inodes (the low 28 bits: two dirents of one
    /// inode are hard links), and its inode's type (the top 4, the mode's
    /// `S_IFMT` bits), so that a listing (getdents' `d_type`) reads
    /// dirents and names alone.
    ino_ty: u32,
}

/// The dirent's bits that hold its inode, and its name's place.
const INO_BITS: u32 = 28;
const NAME_BITS: u32 = 24;
/// Where a mode's type (`S_IFMT`) starts, shifted down to fit `ino_ty`'s top.
const TYPE_SHIFT: u32 = crate::S_IFMT.trailing_zeros();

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
pub struct Dinode {
    /// What stat says of it, as the kernel's inodes keep it too.
    pub stat: Stat,
    /// A file's first page in the image's layers (a layer's: in the layer), a
    /// symlink's target in the names, a directory's first child dirent, a
    /// device's number (`st_rdev`).
    pub off: u32,
    /// A directory's one parent (the root's is itself), by its place in
    /// the inodes; 0, no inode, for anything else, and in a layer.
    pub parent: u32,
}

/// What stat(2) says of an inode but its number and device: a dinode's,
/// and the kernel's inodes'.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Stat {
    /// Its mode and owner, by their place in the perms: an image has
    /// few distinct ones (12 to 40 in the 64 stored on the test host),
    /// so each is stored once.
    pub perm: u32,
    /// A file's or symlink's names; a directory's 2 and one per
    /// subdirectory.
    pub nlink: u32,
    /// Its last change, in ns since 1970.
    pub mtime: i64,
    /// A file's or symlink's length; a directory's number of children.
    pub size: u64,
}

/// An inode's type and permissions, as in `st_mode` (a layer's: with
/// flags), and its owner.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
pub struct Perm {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

const _: () = assert!(size_of::<Dirent>() == 16 && size_of::<Dinode>() == 32);

#[derive(Clone, Copy)]
pub struct Meta<'a> {
    pub dirents: &'a [Dirent],
    pub dinodes: &'a [Dinode],
    pub perms: &'a [Perm],
    names: &'a [u8],
    /// Its length in bytes.
    len: usize,
}

impl Superblock {
    /// The length of the metadata it heads.
    fn len(&self) -> usize {
        size_of::<Superblock>()
            + self.dirents as usize * size_of::<Dirent>()
            + self.dinodes as usize * size_of::<Dinode>()
            + self.perms as usize * size_of::<Perm>()
            + self.names as usize
    }
}

impl Meta<'static> {
    /// No files: the kernel's metadata until boot reads the image's.
    pub const EMPTY: Meta<'static> =
        Meta { dirents: &[], dinodes: &[], perms: &[], names: &[], len: 0 };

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
    /// The metadata that `bytes` start with (from a page boundary).
    pub fn new(bytes: &'a [u8]) -> Meta<'a> {
        let mut rest = bytes;
        let sb = &table::<Superblock>(&mut rest, 1)[0];
        let dirents = table(&mut rest, sb.dirents);
        let dinodes = table(&mut rest, sb.dinodes);
        let perms = table(&mut rest, sb.perms);
        let names = table(&mut rest, sb.names);
        Meta { dirents, dinodes, perms, names, len: sb.len() }
    }

    /// Its length to its last page's end.
    pub fn span(&self) -> usize {
        self.len.next_multiple_of(crate::PAGE as usize)
    }

    pub fn inode(&self, e: &Dirent) -> &'a Dinode {
        &self.dinodes[e.ino() as usize]
    }

    pub fn perm(&self, i: &Dinode) -> &'a Perm {
        &self.perms[i.stat.perm as usize]
    }

    #[inline]
    pub fn name(&self, e: &Dirent) -> &'a [u8] {
        let at = e.name & ((1 << NAME_BITS) - 1);
        &self.names[at as usize..][..e.name_len()]
    }

    /// A symlink's target.
    pub fn target(&self, i: &Dinode) -> &'a [u8] {
        &self.names[i.off as usize..][..i.stat.size as usize]
    }

    #[inline]
    pub fn children(&self, dir: &Dinode) -> &'a [Dirent] {
        self.children_at(dir.off, dir.stat.size)
    }

    /// The `len` dirents from `first`: a directory's children (`children`,
    /// and the kernel's directory inodes, which keep where theirs start).
    #[inline]
    pub fn children_at(&self, first: u32, len: u64) -> &'a [Dirent] {
        &self.dirents[first as usize..][..len as usize]
    }

    /// Where `name` is among a directory's `children` (sorted by name), or
    /// would be, by binary search, comparing keys before names.
    pub fn search(&self, children: &[Dirent], name: &[u8]) -> Result<usize, usize> {
        // No children (as every directory a program made has): no key to
        // make (startup -1.6% of guest instructions).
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
        self.perm(&self.dinodes[ino as usize]).mode
    }

    /// The inode `path` names from the directory `dir`, as the kernel's
    /// `fs::walk` finds it in the image: empty names none; `.` is the
    /// directory, `..` its parent (the root's is the root); each symlink
    /// is followed, its target from the root if absolute, else from its
    /// directory, `MAX_SYMLINKS` in all at most; a name in what is no
    /// directory, or a trailing slash on what is none, names nothing.
    /// For the host (`picobox_host::program`), which finds the boot command.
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
            let inode = &self.dinodes[dir as usize];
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
    // is a superblock, dirent, dinode, perm, or byte, integers alone, so any bytes
    // are one.
    unsafe { slice::from_raw_parts(part.as_ptr().cast(), n as usize) }
}

/// A name's first eight bytes as a number, in their order: a shorter name
/// is padded with zeros, which no name holds. A shorter one's bytes are
/// shifted in one at a time: copying them, a length not known until run
/// time, was a call to memcpy, the most of a lookup (23% of resolve_depth
/// on django's walk).
#[inline]
pub fn key(name: &[u8]) -> u64 {
    if let Some(first) = name.first_chunk::<8>() {
        return u64::from_be_bytes(*first);
    }
    let bytes = name.iter().fold(0, |key, &b| key << 8 | b as u64);
    bytes.checked_shl(8 * (8 - name.len() as u32)).unwrap_or(0) // none: all zeros
}

/// Metadata being made: its tables in memory, names each stored once,
/// written out whole (`write`).
#[cfg(feature = "std")]
#[derive(Default)]
pub struct Tables<'a> {
    pub dirents: std::vec::Vec<Dirent>,
    pub dinodes: std::vec::Vec<Dinode>,
    pub perms: std::vec::Vec<Perm>,
    perm_of: std::collections::HashMap<Perm, u32>,
    names: std::vec::Vec<u8>,
    name_of: std::collections::HashMap<&'a [u8], u32>,
}

#[cfg(feature = "std")]
impl<'a> Tables<'a> {
    /// No tables but the empty inode 0, so the first added is 1 (`ROOT`).
    pub fn new() -> Self {
        let mut t = Tables::default();
        t.dinodes.push(Dinode::default());
        t
    }

    /// Where `bytes` are in the names.
    pub fn name(&mut self, bytes: &'a [u8]) -> u32 {
        *self.name_of.entry(bytes).or_insert_with(|| {
            self.names.extend(bytes);
            fits(self.names.len() - bytes.len())
        })
    }

    /// A dirent `name` for inode `ino`, which is added first: its type
    /// comes from it.
    pub fn dirent(&mut self, name: &'a [u8], ino: u32) {
        let at = self.name(name);
        let ty = self.perms[self.dinodes[ino as usize].stat.perm as usize].mode & crate::S_IFMT;
        self.dirents.push(Dirent::new(key(name), at, name.len(), ino, ty));
    }

    /// Where `perm` is in the perms, added if new.
    pub fn perm(&mut self, perm: Perm) -> u32 {
        *self.perm_of.entry(perm).or_insert_with(|| {
            self.perms.push(perm);
            fits(self.perms.len() - 1)
        })
    }

    /// Add `inode`: where it is.
    pub fn inode(&mut self, inode: Dinode) -> u32 {
        self.dinodes.push(inode);
        fits(self.dinodes.len() - 1)
    }

    /// Them, read as mapped metadata is (a layer's, for `merge`: never
    /// mapped, so no length).
    pub fn meta(&self) -> Meta<'_> {
        Meta {
            dirents: &self.dirents,
            dinodes: &self.dinodes,
            perms: &self.perms,
            names: &self.names,
            len: 0,
        }
    }

    pub fn write(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let superblock = Superblock {
            dirents: fits(self.dirents.len()),
            dinodes: fits(self.dinodes.len()),
            names: fits(self.names.len()),
            perms: fits(self.perms.len()),
        };
        out.write_all(as_bytes(slice::from_ref(&superblock)))?;
        out.write_all(as_bytes(&self.dirents))?;
        out.write_all(as_bytes(&self.dinodes))?;
        out.write_all(as_bytes(&self.perms))?;
        out.write_all(&self.names)
    }
}

/// `n` as the metadata's `u32`: an image too large for it fails its import.
#[cfg(feature = "std")]
pub(crate) fn fits(n: impl TryInto<u32>) -> u32 {
    n.try_into().ok().expect("an image larger than its metadata holds")
}

/// `values`' bytes, as the metadata lays them out: only for its `repr(C)`
/// structs, which have no implicit padding (uninitialized bytes otherwise).
#[cfg(feature = "std")]
fn as_bytes<T>(values: &[T]) -> &[u8] {
    // SAFETY: `values`' own bytes, borrowed as long, each initialized: `T` is
    // one of the metadata's structs, with no padding.
    unsafe { slice::from_raw_parts(values.as_ptr().cast(), size_of_val(values)) }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::S_IFREG;

    /// `walk`'s rules, on a tree of `/bin/sh` and, in the root, a file, a
    /// symlink to `bin` (relative), one to `/bin/sh` (absolute), one to
    /// itself, and one to the file with a trailing slash.
    #[test]
    fn a_walk_s_rules() {
        let mut t = Tables::new();
        let mut perm = |mode| t.perm(Perm { mode, uid: 0, gid: 0 });
        let (dir, file, link) =
            (perm(S_IFDIR | 0o755), perm(S_IFREG | 0o755), perm(S_IFLNK | 0o777));
        let node = |perm, off, size, parent| {
            let stat = Stat { perm, nlink: 1, mtime: 0, size };
            Dinode { stat, off, parent }
        };
        // The root's six names, then bin's one, each directory's in order.
        let root_names: [(&[u8], &[u8]); 6] = [
            (b"abs", b"/bin/sh"),
            (b"bin", b""),
            (b"file", b""),
            (b"link", b"bin"),
            (b"loop", b"loop"),
            (b"slash", b"file/"),
        ];
        assert_eq!(t.inode(node(dir, 0, 6, ROOT)), ROOT);
        let mut inos = std::vec::Vec::new();
        for (name, target) in root_names {
            let inode = match name {
                b"bin" => node(dir, 6, 1, ROOT),
                b"file" => node(file, 0, 0, 0),
                _ => node(link, t.name(target), target.len() as u64, 0),
            };
            inos.push((name, t.inode(inode)));
        }
        let sh = t.inode(node(file, 0, 0, 0));
        inos.iter().for_each(|&(name, ino)| t.dirent(name, ino));
        t.dirent(b"sh", sh);
        let meta = t.meta();
        let bin = inos[1].1;
        let walk = |dir, path: &str| meta.walk(dir, path.as_bytes());

        assert_eq!(walk(ROOT, "/bin/sh"), Some(sh));
        assert_eq!(walk(ROOT, "//bin//./sh"), Some(sh));
        assert_eq!(walk(ROOT, ".."), Some(ROOT)); // the root's parent is the root
        assert_eq!(walk(bin, "../bin/sh"), Some(sh)); // relative, from `dir`
        assert_eq!(walk(ROOT, "link/sh"), Some(sh)); // a symlink on the way
        assert_eq!(walk(bin, "../abs"), Some(sh)); // and at the end, absolute
        assert_eq!(walk(ROOT, "link/../file"), Some(inos[2].1)); // `..` of where it led
        assert_eq!(walk(ROOT, "bin/"), Some(bin));
        assert_eq!(walk(ROOT, ""), None);
        assert_eq!(walk(ROOT, "nothing"), None);
        assert_eq!(walk(ROOT, "file/sh"), None); // no directory
        assert_eq!(walk(ROOT, "file/"), None); // a trailing slash wants one
        assert_eq!(walk(ROOT, "slash"), None); // in a symlink's target too
        assert_eq!(walk(ROOT, "loop"), None); // MAX_SYMLINKS
    }
}
