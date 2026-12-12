//! An image's layers merged, as the OCI image spec merges them, into its
//! metadata (`write_meta`): once, on the host, when the image is imported, from each
//! layer's changeset made a layer's metadata (`layer`).

use crate::builder::{Changeset, Kind, parent};
use crate::meta::{Inode, Meta, MetaBuilder, NAME_BITS, Perm, ROOT, Stat, fits};
use crate::{IMPLIED, OPAQUE, PAGE, S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use picobox_abi::HUGE_PAGE_SIZE;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::vec;
use std::vec::Vec;

/// An inode of an image: its layer (the oldest is 0) and its index there.
pub type LayerIno = (usize, u32);

/// A name in a directory of several layers: its inode in the newest layer
/// that has it, the inode whose metadata shows (an older layer's if that
/// one is only implied), and, for a directory, its inode in each layer
/// whose entries under it show, newest first (`merge` reads them).
pub struct Merged {
    pub at: LayerIno,
    pub shown: LayerIno,
    pub sources: Vec<LayerIno>,
    /// `at`'s mode, flags and all.
    mode: u32,
    /// Older layers' entries under it don't show (an opaque directory).
    opaque: bool,
    /// Nothing older shows: it, or an older layer's entry, isn't a directory.
    closed: bool,
}

fn inode<'a>(layers: &[Meta<'a>], (layer, ino): LayerIno) -> &'a Inode {
    &layers[layer].inodes[ino as usize]
}

/// The mode of inode `at`, flags and all.
fn mode(layers: &[Meta], at: LayerIno) -> u32 {
    layers[at.0].perm(inode(layers, at)).mode
}

impl Merged {
    fn new(at: LayerIno, mode: u32) -> Self {
        let dir = mode & S_IFMT == S_IFDIR;
        let sources = if dir { vec![at] } else { Vec::new() };
        Merged { at, shown: at, sources, mode, opaque: mode & OPAQUE != 0, closed: !dir }
    }

    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    fn is_whiteout(&self) -> bool {
        self.mode & S_IFMT == 0
    }

    /// Its metadata is still to come from an older layer.
    fn implied(&self) -> bool {
        self.shown == self.at && self.mode & IMPLIED != 0
    }

    /// The same name in an older layer: under a directory, its entries show
    /// too, unless one above hid them, and it gives an implied directory
    /// its metadata.
    fn under(&mut self, at: LayerIno, mode: u32) {
        if self.closed || mode & S_IFMT != S_IFDIR {
            self.closed = true;
            return;
        }
        if self.implied() && mode & IMPLIED == 0 {
            self.shown = at;
        }
        if !self.opaque {
            self.sources.push(at);
            self.opaque = mode & OPAQUE != 0;
        }
    }

    /// Whether older layers can add nothing: no entries, nor metadata.
    fn done(&self) -> bool {
        self.closed || (self.opaque && !self.implied())
    }
}

/// The root of `layers` (oldest first): what shows of it, its inode
/// (`ROOT`) in each layer, newest first.
pub fn root(layers: &[Meta]) -> Merged {
    let mut found =
        (0..layers.len()).rev().map(|layer| ((layer, ROOT), mode(layers, (layer, ROOT))));
    let (at, mode) = found.next().unwrap();
    let mut m = Merged::new(at, mode);
    while !m.done()
        && let Some((at, mode)) = found.next()
    {
        m.under(at, mode);
    }
    m
}

/// A directory's entries, its `sources` (`Merged`'s) merged, as the OCI
/// image spec merges layers: a name is the newest layer's, a whiteout hides
/// it in the layers below, and a directory's entries are those of every
/// layer down to one that hides what is below it. `each` gets them in
/// order of name.
pub fn merge<'a>(
    layers: &[Meta<'a>],
    sources: &[LayerIno],
    mut each: impl FnMut(&'a [u8], Merged),
) {
    let dirents = |(layer, dir): LayerIno| {
        let meta = layers[layer];
        let dirents = meta.children(&meta.inodes[dir as usize]).iter();
        dirents.map(move |e| {
            let at = (layer, e.ino());
            (meta.name(e), Merged::new(at, mode(layers, at)))
        })
    };
    if let &[dir] = sources {
        // Most directories are in one layer: its dirents, as they are.
        for (name, m) in dirents(dir).filter(|(_, m)| !m.is_whiteout()) {
            each(name, m);
        }
        return;
    }
    // Each layer's dirents are sorted: merged in one pass a layer, newest
    // first, whiteouts kept until the end to hide names below them.
    let mut merged: Vec<(&[u8], Merged)> = Vec::new();
    for &dir in sources {
        let mut older = dirents(dir).peekable();
        let mut newer = core::mem::take(&mut merged).into_iter().peekable();
        merged.reserve(newer.len() + older.len());
        loop {
            match (newer.peek(), older.peek()) {
                (Some((above, _)), Some((name, _))) if above == name => {
                    // A whiteout above is closed: it hides this.
                    let (name, mut m) = newer.next().unwrap();
                    let (_, e) = older.next().unwrap();
                    m.under(e.at, e.mode);
                    merged.push((name, m));
                }
                (Some((above, _)), Some((name, _))) if above < name => {
                    merged.push(newer.next().unwrap());
                }
                (_, Some(_)) => merged.push(older.next().unwrap()),
                (Some(_), None) => merged.push(newer.next().unwrap()),
                (None, None) => break,
            }
        }
    }
    for (name, m) in merged.into_iter().filter(|(_, m)| !m.is_whiteout()) {
        each(name, m);
    }
}

/// A layer's metadata, made from its `changeset` (lib.rs says how it differs
/// from an image's), in memory: `MetaBuilder::meta` reads it. Breadth first, so
/// that each directory's children are contiguous; within a directory they
/// are sorted by name, since the changeset is sorted by path and they
/// share the prefix.
pub fn layer_meta(changeset: &Changeset) -> MetaBuilder<'_> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for path in changeset.keys().filter(|p| !p.is_empty()) {
        children.entry(parent(path)).or_default().push(path);
    }
    let mut order: Vec<&str> = vec![""];
    let mut first_child = Vec::new();
    let mut i = 0;
    while i < order.len() {
        let kids = children.get(order[i]).map_or(&[][..], |v| v);
        first_child.push(fits(order.len()));
        order.extend(kids);
        i += 1;
    }
    let mut t = MetaBuilder::new();
    // Hard links: each file's inode, by its blob.
    let mut inodes = HashMap::new();
    for (i, path) in order.iter().enumerate() {
        let node = &changeset[*path];
        let start = path.rfind('/').map_or(0, |slash| slash + 1);
        let name = &path.as_bytes()[start..];
        if let Kind::File(b) = node.kind
            && let Some(&ino) = inodes.get(&b.id)
        {
            t.inodes[ino as usize].stat.nlink += 1;
            t.dirent(name, ino);
            continue;
        }
        let (ty, size, off) = match &node.kind {
            Kind::Whiteout => (0, 0, 0),
            Kind::File(b) => (S_IFREG, b.len, fits(b.off / PAGE)),
            Kind::Symlink(target) => (S_IFLNK, target.len() as u64, t.name(target.as_bytes())),
            &Kind::Device(number) => (S_IFCHR, 0, number),
            Kind::Dir { .. } => {
                let n = children.get(path).map_or(0, |v| v.len());
                (S_IFDIR, n as u64, first_child[i])
            }
        };
        let (opaque, implied) = match node.kind {
            Kind::Dir { opaque, implied } => (opaque, implied),
            _ => (false, false),
        };
        let opaque = if opaque { OPAQUE } else { 0 };
        let implied = if implied { IMPLIED } else { 0 };
        let mode = ty | (node.mode & 0o7777) | opaque | implied;
        let perm_index = t.perm(Perm { mode, uid: node.uid, gid: node.gid });
        let stat = Stat { perm_index, nlink: 1, mtime: node.mtime, size };
        let ino = t.inode(Inode { stat, off, parent: 0 });
        if let Kind::File(b) = node.kind {
            inodes.insert(b.id, ino);
        }
        t.dirent(name, ino);
    }
    t
}

/// Write the metadata of `layers` (oldest first: each its blocks' length, as
/// the VMM places them, each from a 2 MiB boundary, and its changeset) to
/// `out`: the metadata `merge` gives, breadth first, so that each directory's
/// children are contiguous, in order of name (`merge`'s).
pub fn write_meta(layers: &[(u64, &Changeset)], out: impl Write) -> io::Result<()> {
    // Every layer's names and symlink targets, each once, as the names
    // hold them: a dirent's place in them has 24 bits (`Dirent::new`), so
    // an image past that is refused here, before any metadata is made.
    let mut names = HashSet::new();
    for (_, changeset) in layers {
        for (path, node) in changeset.iter() {
            names.insert(path.rsplit('/').next().unwrap());
            if let Kind::Symlink(target) = &node.kind {
                names.insert(target);
            }
        }
    }
    let bytes: usize = names.iter().map(|name| name.len()).sum();
    if bytes > 1 << NAME_BITS {
        let why = std::format!("{bytes} bytes of names: an image's names past 16 MiB");
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    }
    // Where each layer starts, in pages from the first's start.
    let mut bases = Vec::new();
    let mut at = 0;
    for (blocks, _) in layers {
        bases.push(at / PAGE);
        at += blocks.next_multiple_of(HUGE_PAGE_SIZE);
    }
    let tables: Vec<MetaBuilder> =
        layers.iter().map(|(_, changeset)| layer_meta(changeset)).collect();
    let layers: Vec<Meta> = tables.iter().map(MetaBuilder::meta).collect();
    // Each name and what shows of it; each directory's children.
    let mut merged: Vec<(&[u8], Merged)> = vec![(b"", root(&layers))];
    let mut children = Vec::new();
    let mut i = 0;
    while i < merged.len() {
        let first = merged.len();
        let sources = core::mem::take(&mut merged[i].1.sources);
        merge(&layers, &sources, |name, m| merged.push((name, m)));
        children.push(first..merged.len());
        i += 1;
    }
    let mut t = MetaBuilder::new();
    // Each layer inode's inode in the metadata: a hard link's names, one
    // inode, counted as they show.
    let mut inodes = HashMap::new();
    // Each name's directory's inode, set as the directory's is made:
    // breadth first, before its children; the root's is itself.
    let mut parents = vec![0; merged.len()];
    parents[0] = ROOT;
    for (i, &(name, ref m)) in merged.iter().enumerate() {
        if let Some(&ino) = inodes.get(&m.at) {
            t.inodes[ino as usize].stat.nlink += 1;
            t.dirent(name, ino);
            continue;
        }
        let (own, shown) = (inode(&layers, m.at), inode(&layers, m.shown));
        let ino = fits(t.inodes.len());
        let perm = layers[m.shown.0].perm(shown);
        // A directory's parent alone is kept (0 for anything else's).
        let (nlink, off, size, parent) = match perm.mode & S_IFMT {
            // A device: its number, the kernel's.
            S_IFCHR => (1, own.off, 0, 0),
            S_IFDIR => {
                let kids = &merged[children[i].clone()];
                let dirs = kids.iter().filter(|(_, m)| m.is_dir()).count();
                parents[children[i].clone()].fill(ino);
                (2 + fits(dirs), fits(children[i].start), kids.len() as u64, parents[i])
            }
            S_IFLNK => (1, t.name(layers[m.at.0].target(own)), own.stat.size, 0),
            _ => (1, fits(bases[m.at.0] + own.off as u64), own.stat.size, 0),
        };
        let perm_index = t.perm(Perm { mode: perm.mode & !(OPAQUE | IMPLIED), ..*perm });
        let stat = Stat { perm_index, nlink, mtime: shown.stat.mtime, size };
        t.inode(Inode { stat, off, parent });
        inodes.insert(m.at, ino);
        t.dirent(name, ino);
    }
    write_tables(&t, out)
}

/// The metadata `t` to `out`, unless it has more inodes than the kernel's
/// table of them holds (abi's INODES_MAX): one past it is refused as it is
/// made, not at a run's boot.
fn write_tables(t: &MetaBuilder, mut out: impl Write) -> io::Result<()> {
    let inodes = t.inodes.len();
    if inodes as u64 > picobox_abi::INODES_MAX {
        let most = picobox_abi::INODES_MAX;
        let why = std::format!("{inodes} files: an image holds {most} at most");
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    }
    t.write(&mut out)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;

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
        use crate::builder::Node;
        let dir = || Node::new(Kind::Dir { opaque: false, implied: false }, 0o755);
        let mut changeset = Changeset::new();
        changeset.insert(std::string::String::new(), dir());
        for n in 0..(16 << 20) / 250 + 2 {
            changeset.insert(std::format!("{n:0>250}"), dir());
        }
        let why = write_meta(&[(0, &changeset)], io::sink()).unwrap_err().to_string();
        assert!(why.contains("names past 16 MiB"), "{why}");
    }
}
