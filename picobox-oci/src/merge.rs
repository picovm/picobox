//! An image's layers merged into its metadata, as the OCI image spec merges
//! them: once, on the host, when the image is imported; the metadata's
//! tables made in memory and written out (`MetaBuilder`).

use crate::builder::{Changeset, Kind, parent};
use picobox_abi::{HUGE_PAGE_SIZE, PAGE_SIZE};
use picobox_image::meta::{Dirent, Inode, Meta, NAME_BITS, Perm, ROOT, Stat, fits, key};
use picobox_image::{IMPLIED, OPAQUE, S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};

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

    /// Them, read as mapped metadata is (a layer's, for `merge`).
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

/// An inode of an image: its layer (the oldest is 0) and its index there.
pub type LayerIno = (usize, u32);

/// A name in a directory of several layers: its inode in the newest layer
/// that has it, the inode whose metadata shows (an older layer's if that
/// one is only implied), and, for a directory, its inode in each layer
/// whose entries under it show, newest first.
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
    fn is_implied(&self) -> bool {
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
        if self.is_implied() && mode & IMPLIED == 0 {
            self.shown = at;
        }
        if !self.opaque {
            self.sources.push(at);
            self.opaque = mode & OPAQUE != 0;
        }
    }

    /// Whether older layers can add nothing: no entries, nor metadata.
    fn is_done(&self) -> bool {
        self.closed || (self.opaque && !self.is_implied())
    }
}

/// The root of `layers` (oldest first): what shows of it, its inode
/// (`ROOT`) in each layer, newest first.
pub fn root(layers: &[Meta]) -> Merged {
    let mut found =
        (0..layers.len()).rev().map(|layer| ((layer, ROOT), mode(layers, (layer, ROOT))));
    let (at, mode) = found.next().unwrap();
    let mut m = Merged::new(at, mode);
    while !m.is_done()
        && let Some((at, mode)) = found.next()
    {
        m.under(at, mode);
    }
    m
}

/// A directory's entries, its `sources` merged: a name is the newest
/// layer's, a whiteout hides it below, and a directory's entries are those
/// of every layer down to an opaque one. `each` gets them in order of name.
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
        let mut newer = std::mem::take(&mut merged).into_iter().peekable();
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

/// A layer's metadata, made from its `changeset` in memory (picobox-image's
/// lib.rs says how it differs from an image's). Breadth first, so that each directory's
/// children are contiguous and, as the changeset is sorted by path, sorted
/// by name.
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
            Kind::File(b) => (S_IFREG, b.len, fits(b.off / PAGE_SIZE)),
            Kind::Symlink(target) => (S_IFLNK, target.len() as u64, t.name(target.as_bytes())),
            &Kind::Device(number) => (S_IFCHR, 0, number),
            &Kind::Dir { opaque, implied } => {
                let n = children.get(path).map_or(0, |v| v.len());
                let opaque = if opaque { OPAQUE } else { 0 };
                let implied = if implied { IMPLIED } else { 0 };
                (S_IFDIR | opaque | implied, n as u64, first_child[i])
            }
        };
        let mode = ty | (node.mode & 0o7777);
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

/// Write the metadata of `layers` (oldest first: each its blocks' length and
/// its changeset) to `out`, breadth first, so that each directory's
/// children are contiguous, in order of name.
pub fn write(layers: &[(u64, &Changeset)], out: impl Write) -> io::Result<()> {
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
    let tables: Vec<MetaBuilder> =
        layers.iter().map(|(_, changeset)| layer_meta(changeset)).collect();
    let layers: Vec<Meta> = tables.iter().map(MetaBuilder::meta).collect();
    // Each name and what shows of it; each directory's children.
    let mut merged: Vec<(&[u8], Merged)> = vec![(b"", root(&layers))];
    let mut children = Vec::new();
    let mut i = 0;
    while i < merged.len() {
        let first = merged.len();
        let sources = std::mem::take(&mut merged[i].1.sources);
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
