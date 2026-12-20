//! An image's layers merged into its metadata, as the OCI image spec merges
//! them: once, on the host, when the image is imported; the metadata's
//! tables made in memory and written out (`MetaBuilder`).

use crate::builder::{Changeset, Kind, Node, parent, remove_under};
use picobox_abi::image::{
    Dirent, Inode, Meta, NAME_BITS, Perm, S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Stat, fits,
    key,
};
use picobox_abi::{HUGE_PAGE_SIZE, PAGE_SIZE};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};

/// Metadata being made: its tables in memory, names each stored once,
/// written out whole (`write_tables`).
#[derive(Default)]
struct MetaBuilder<'a> {
    dirents: Vec<Dirent>,
    inodes: Vec<Inode>,
    perms: Vec<Perm>,
    perm_of: HashMap<Perm, u32>,
    names: Vec<u8>,
    name_of: HashMap<&'a [u8], u32>,
}

impl<'a> MetaBuilder<'a> {
    /// No tables but the empty inode 0, so the first added is 1 (`ROOT`).
    fn new() -> Self {
        let mut t = MetaBuilder::default();
        t.inodes.push(Inode::default());
        t
    }

    /// Where `bytes` are in the names: a dirent's place in them has 24 bits
    /// (`Dirent::new`), so an image past that is refused.
    fn name(&mut self, bytes: &'a [u8]) -> io::Result<u32> {
        if let Some(&at) = self.name_of.get(bytes) {
            return Ok(at);
        }
        let at = fits(self.names.len());
        self.names.extend(bytes);
        if self.names.len() > 1 << NAME_BITS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "an image's names past 16 MiB"));
        }
        self.name_of.insert(bytes, at);
        Ok(at)
    }

    /// A dirent `name` for inode `ino`, which is added first: its type
    /// comes from it.
    fn dirent(&mut self, name: &'a [u8], ino: u32) -> io::Result<()> {
        let at = self.name(name)?;
        let ty = self.perms[self.inodes[ino as usize].stat.perm_index as usize].mode & S_IFMT;
        self.dirents.push(Dirent::new(key(name), at, name.len(), ino, ty));
        Ok(())
    }

    /// Where `perm` is in the perms, added if new.
    fn perm(&mut self, perm: Perm) -> u32 {
        *self.perm_of.entry(perm).or_insert_with(|| {
            self.perms.push(perm);
            fits(self.perms.len() - 1)
        })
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
            let was_dir = image.get(path).is_some_and(|(_, old)| old.is_dir());
            // Anything but a directory not opaque hides what was under its name.
            let hides = !matches!(node.kind, Kind::Dir { opaque: false, .. });
            if was_dir && hides {
                remove_under(&mut image, path);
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
    // The paths breadth first: a directory's children follow, together
    // and in order of name, so its dirents are a range.
    let mut order = vec![("", image[""])];
    let mut i = 0;
    while let Some(&(path, (layer, node))) = order.get(i) {
        i += 1;
        let name = name_of(path).as_bytes();
        if let Kind::File(b) = node.kind
            && let Some(&ino) = inodes.get(&(layer, b.id))
        {
            t.inodes[ino as usize].stat.nlink += 1;
            t.dirent(name, ino)?;
            continue;
        }
        let ino = fits(t.inodes.len());
        let (ty, nlink, off, size) = match &node.kind {
            Kind::File(b) => {
                inodes.insert((layer, b.id), ino);
                (S_IFREG, 1, fits(bases[layer] + b.off / PAGE_SIZE), b.len)
            }
            Kind::Symlink(target) => (S_IFLNK, 1, t.name(target.as_bytes())?, target.len() as u64),
            // A device: its number, the kernel's.
            &Kind::Device(number) => (S_IFCHR, 1, number, 0),
            Kind::Dir { .. } => {
                let under = children.remove(path).unwrap_or_default();
                let dirs = under.iter().filter(|(_, (_, node))| node.is_dir()).count();
                let first = order.len();
                order.extend(under.iter().copied());
                (S_IFDIR, 2 + fits(dirs), fits(first), under.len() as u64)
            }
            Kind::Whiteout => unreachable!("a whiteout shows"),
        };
        let mode = ty | (node.mode & 0o7777);
        let perm_index = t.perm(Perm { mode, uid: node.uid, gid: node.gid });
        let stat = Stat { perm_index, nlink, mtime: node.mtime, size };
        t.inodes.push(Inode { stat, off, pad: 0 });
        t.dirent(name, ino)?;
    }
    write_tables(&t, out)
}

/// The last name of `path`.
fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap()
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
    let meta = Meta { dirents: &t.dirents, inodes: &t.inodes, perms: &t.perms, names: &t.names };
    out.write_all(&meta.superblock())?;
    for table in meta.tables() {
        out.write_all(table)?;
    }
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
        let dir = || Node::dir(0o755);
        let mut changeset = Changeset::new();
        changeset.insert(String::new(), dir());
        for n in 0..(16 << 20) / 250 + 2 {
            changeset.insert(format!("{n:0>250}"), dir());
        }
        let why = write(&[(0, &changeset)], io::sink()).unwrap_err().to_string();
        assert!(why.contains("names past 16 MiB"), "{why}");
    }

    /// Only the names that show count: a layer's 12 MiB of them hidden by
    /// the next layer, which has another 12 MiB.
    #[test]
    fn hidden_names_do_not_count() {
        let layer = |fill: char, opaque: bool| {
            let root = Node::new(Kind::Dir { opaque, implied: false }, 0o755);
            let mut changeset = Changeset::from([(String::new(), root)]);
            for n in 0..(12 << 20) / 250 {
                changeset.insert(format!("{n:0>249}{fill}"), Node::dir(0o755));
            }
            changeset
        };
        let (lower, upper) = (layer('a', false), layer('b', true));
        write(&[(0, &lower), (0, &upper)], io::sink()).unwrap();
    }
}
