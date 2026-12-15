//! An image's layers merged into its metadata, as the OCI image spec merges
//! them: once, on the host, when the image is imported; the metadata's
//! tables made in memory and written out (`MetaBuilder`).

use crate::builder::{Changeset, Kind, Node, parent};
use picobox_abi::{HUGE_PAGE_SIZE, PAGE_SIZE};
use picobox_image::meta::{Dirent, Inode, Meta, NAME_BITS, Perm, ROOT, Stat, fits, key};
use picobox_image::{S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::ops::Bound;

/// Metadata being made: its tables in memory, names each stored once,
/// written out whole (`write`).
#[derive(Default)]
pub struct MetaBuilder<'a> {
    pub dirents: Vec<Dirent>,
    pub inodes: Vec<Inode>,
    pub perms: Vec<Perm>,
    perm_of: HashMap<Perm, u32>,
    names: Vec<u8>,
    name_of: HashMap<&'a [u8], u32>,
}

impl<'a> MetaBuilder<'a> {
    /// No tables but the empty inode 0, so the first added is 1 (`ROOT`).
    pub fn new() -> Self {
        let mut t = MetaBuilder::default();
        t.inodes.push(Inode::default());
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
        let ty = self.perms[self.inodes[ino as usize].stat.perm_index as usize].mode & S_IFMT;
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
    pub fn inode(&mut self, inode: Inode) -> u32 {
        self.inodes.push(inode);
        fits(self.inodes.len() - 1)
    }

    /// Them, read as mapped metadata is.
    pub fn meta(&self) -> Meta<'_> {
        Meta {
            dirents: &self.dirents,
            inodes: &self.inodes,
            perms: &self.perms,
            names: &self.names,
        }
    }

    /// Them, as `Meta::new` reads them.
    pub fn write(&self, out: &mut impl Write) -> io::Result<()> {
        let meta = self.meta();
        out.write_all(&meta.superblock())?;
        for table in meta.tables() {
            out.write_all(table)?;
        }
        Ok(())
    }
}

/// What shows at a path of an image: the layer it is from (the oldest is
/// 0) and its node there.
type Shown<'a> = (usize, &'a Node);

/// Write the metadata of `layers` (oldest first: each its blocks' length and
/// its changeset) to `out`. They are applied in that order, as the OCI
/// image spec applies them, into one map of what shows at each path, then
/// written breadth first, so that each directory's children are
/// contiguous, in order of name.
pub fn write(layers: &[(u64, &Changeset)], out: impl Write) -> io::Result<()> {
    // Every layer's names and symlink targets, each once, as the names
    // hold them: a dirent's place in them has 24 bits (`Dirent::new`), so
    // an image past that is refused here, before any metadata is made.
    let mut names = HashSet::new();
    for (_, changeset) in layers {
        for (path, node) in changeset.iter() {
            names.insert(name_of(path));
            if let Kind::Symlink(target) = &node.kind {
                names.insert(target);
            }
        }
    }
    let bytes: usize = names.iter().map(|name| name.len()).sum();
    if bytes > 1 << NAME_BITS {
        let why = format!("{bytes} bytes of names: an image's names past 16 MiB");
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    }
    // Where each layer starts, in pages from the first's start.
    let mut bases = Vec::new();
    let mut at = 0;
    for (blocks, _) in layers {
        bases.push(at / PAGE_SIZE);
        at += blocks.next_multiple_of(HUGE_PAGE_SIZE);
    }
    let mut image: BTreeMap<&str, Shown> = BTreeMap::new();
    for (layer, (_, changeset)) in layers.iter().enumerate() {
        for (path, node) in changeset.iter() {
            let path = path.as_str();
            // Only a directory has anything under it.
            let was_dir = image.get(path).is_some_and(|(_, old)| is_dir(old));
            // Anything but a directory not opaque hides what was under its name.
            let hides = !matches!(node.kind, Kind::Dir { opaque: false, .. });
            if was_dir && hides {
                hide_under(&mut image, path);
            }
            match node.kind {
                Kind::Whiteout => _ = image.remove(path),
                // An implied directory's metadata is the older one's (an
                // older implied one's is the same: `LayerBuilder`'s default).
                Kind::Dir { implied: true, .. } if was_dir => {}
                _ => _ = image.insert(path, (layer, node)),
            }
        }
    }
    let mut children: HashMap<&str, Vec<(&str, Shown)>> = HashMap::new();
    for (&path, &shown) in image.iter().filter(|(path, _)| !path.is_empty()) {
        children.entry(parent(path)).or_default().push((path, shown));
    }
    let mut t = MetaBuilder::new();
    // Each file's inode, by its layer and blob: a hard link's names, one
    // inode, counted as they show.
    let mut inodes = HashMap::new();
    // The paths breadth first, each with its directory's inode (the root's
    // is itself): a directory's children follow, together and in order of
    // name, so its dirents are a range.
    let mut order = vec![("", image[""], ROOT)];
    let mut i = 0;
    while let Some(&(path, (layer, node), parent)) = order.get(i) {
        i += 1;
        let name = name_of(path).as_bytes();
        if let Kind::File(b) = node.kind
            && let Some(&ino) = inodes.get(&(layer, b.id))
        {
            t.inodes[ino as usize].stat.nlink += 1;
            t.dirent(name, ino);
            continue;
        }
        let ino = fits(t.inodes.len());
        // A directory's parent alone is kept (0 for anything else's).
        let (ty, nlink, off, size, parent) = match &node.kind {
            Kind::File(b) => {
                inodes.insert((layer, b.id), ino);
                (S_IFREG, 1, fits(bases[layer] + b.off / PAGE_SIZE), b.len, 0)
            }
            Kind::Symlink(target) => {
                (S_IFLNK, 1, t.name(target.as_bytes()), target.len() as u64, 0)
            }
            // A device: its number, the kernel's.
            &Kind::Device(number) => (S_IFCHR, 1, number, 0, 0),
            Kind::Dir { .. } => {
                let under = children.remove(path).unwrap_or_default();
                let dirs = under.iter().filter(|(_, (_, node))| is_dir(node)).count();
                let first = order.len();
                order.extend(under.iter().map(|&(path, shown)| (path, shown, ino)));
                (S_IFDIR, 2 + fits(dirs), fits(first), under.len() as u64, parent)
            }
            Kind::Whiteout => unreachable!("a whiteout shows"),
        };
        let mode = ty | (node.mode & 0o7777);
        let perm_index = t.perm(Perm { mode, uid: node.uid, gid: node.gid });
        let stat = Stat { perm_index, nlink, mtime: node.mtime, size };
        t.inode(Inode { stat, off, parent });
        t.dirent(name, ino);
    }
    write_tables(&t, out)
}

/// The last name of `path`.
fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap()
}

fn is_dir(node: &Node) -> bool {
    matches!(node.kind, Kind::Dir { .. })
}

/// Take every path under directory `dir` from `image`, not `dir` itself.
fn hide_under(image: &mut BTreeMap<&str, Shown>, dir: &str) {
    let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
    let from = (Bound::Included(prefix.as_str()), Bound::Unbounded);
    let paths = image.range::<str, _>(from).map(|(&path, _)| path);
    let under: Vec<&str> = paths.take_while(|path| path.starts_with(&prefix)).collect();
    for path in under.into_iter().filter(|path| !path.is_empty()) {
        image.remove(path);
    }
}

/// The metadata `t` to `out`, unless it has more inodes than the kernel's
/// table holds (abi's INODES_MAX), refused here rather than at boot.
fn write_tables(t: &MetaBuilder, mut out: impl Write) -> io::Result<()> {
    let inodes = t.inodes.len();
    if inodes as u64 > picobox_abi::INODES_MAX {
        let most = picobox_abi::INODES_MAX;
        let why = format!("{inodes} files: an image holds {most} at most");
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    }
    t.write(&mut out)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::Node;

    /// An image's metadata of the most inodes is written; one of one
    /// more is refused, saying why.
    #[test]
    fn an_image_past_the_inodes_the_kernel_holds_is_refused() {
        let most = picobox_abi::INODES_MAX as usize;
        let mut t = MetaBuilder::new();
        t.inodes.reserve_exact(most + 1);
        t.inodes.resize(most, Inode::default());
        assert!(write_tables(&t, io::sink()).is_ok());
        t.inodes.push(Inode::default());
        let why = write_tables(&t, io::sink()).unwrap_err().to_string();
        assert!(why.contains("an image holds 4194304 at most"), "{why}");
    }

    /// An image whose names, each held once, are past what a dirent's
    /// place in them reaches (16 MiB) is refused, saying why, not a panic.
    #[test]
    fn an_image_past_16_mib_of_names_is_refused() {
        let dir = || Node::new(Kind::Dir { opaque: false, implied: false }, 0o755);
        let mut changeset = Changeset::new();
        changeset.insert(String::new(), dir());
        for n in 0..(16 << 20) / 250 + 2 {
            changeset.insert(format!("{n:0>250}"), dir());
        }
        let why = write(&[(0, &changeset)], io::sink()).unwrap_err().to_string();
        assert!(why.contains("names past 16 MiB"), "{why}");
    }

    /// `walk`'s rules (picobox-image's reader, here for `MetaBuilder`), on a tree of `/bin/sh` and, in the root, a file, a
    /// symlink to `bin` (relative), one to `/bin/sh` (absolute), one to
    /// itself, and one to the file with a trailing slash.
    #[test]
    fn a_walk_s_rules() {
        let mut t = MetaBuilder::new();
        let mut perm = |mode| t.perm(Perm { mode, uid: 0, gid: 0 });
        let (dir, file, link) =
            (perm(S_IFDIR | 0o755), perm(S_IFREG | 0o755), perm(S_IFLNK | 0o777));
        let node = |perm, off, size, parent| {
            let stat = Stat { perm_index: perm, nlink: 1, mtime: 0, size };
            Inode { stat, off, parent }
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
        let mut inos = Vec::new();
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
