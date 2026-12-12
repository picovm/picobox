//! An image's layers merged, as the OCI image spec merges them, into its
//! index (`index`): once, on the host, when the image is imported.

use crate::builder::push;
use crate::index::{self, Header, Link, Meta};
use crate::{Entry, IMPLIED, Image, OPAQUE, S_IFDIR, S_IFLNK, S_IFMT, hash};
use core::slice;
use std::collections::HashMap;
use std::io::{self, Write};
use std::vec;
use std::vec::Vec;

const PAGE: u64 = 4096;

/// An entry of an image: its layer (the oldest is 0) and its index there.
pub type At = (usize, u32);

/// A name in a directory of several layers: the newest layer that has it,
/// its entry there (with a lower layer's metadata if that one is only
/// implied), and, for a directory, its entry in each layer whose entries
/// under it show, newest first (`merge` reads them).
pub struct Merged {
    pub layer: usize,
    pub entry: Entry,
    pub sources: Vec<At>,
    /// Lower layers' entries under it don't show (an opaque directory).
    opaque: bool,
    /// Nothing lower shows: it, or a lower layer's entry, isn't a directory.
    closed: bool,
}

impl Merged {
    fn new(layer: usize, entry: Entry) -> Self {
        let dir = entry.is_dir();
        let sources = if dir { vec![(layer, entry.index)] } else { Vec::new() };
        Merged { layer, entry, sources, opaque: entry.flags & OPAQUE != 0, closed: !dir }
    }

    /// The same name in a lower layer: under a directory, its entries show
    /// too, unless one above hid them, and it gives an implied directory
    /// its metadata.
    fn lower(&mut self, layer: usize, e: Entry) {
        if self.closed || !e.is_dir() {
            self.closed = true;
            return;
        }
        if self.entry.flags & IMPLIED != 0 && e.flags & IMPLIED == 0 {
            let Entry { mode, uid, gid, mtime, .. } = e;
            self.entry =
                Entry { mode, uid, gid, mtime, flags: self.entry.flags & !IMPLIED, ..self.entry };
        }
        if !self.opaque {
            self.sources.push((layer, e.index));
            self.opaque = e.flags & OPAQUE != 0;
        }
    }

    /// Whether lower layers can add nothing: no entries, nor metadata.
    fn done(&self) -> bool {
        self.closed || self.opaque && self.entry.flags & IMPLIED == 0
    }
}

/// What shows of one name, given its entry in each layer that has it,
/// newest first: nothing under a whiteout.
fn fold(mut found: impl Iterator<Item = (usize, Entry)>) -> Option<Merged> {
    let (layer, e) = found.next()?;
    if e.is_whiteout() {
        return None;
    }
    let mut m = Merged::new(layer, e);
    while !m.done()
        && let Some((layer, e)) = found.next()
    {
        m.lower(layer, e);
    }
    Some(m)
}

/// The root of `layers` (oldest first).
pub fn root(layers: &[Image]) -> Merged {
    fold((0..layers.len()).rev().map(|layer| (layer, layers[layer].root()))).unwrap()
}

/// A directory's entries, its `sources` (`Merged`'s) merged, as the OCI
/// image spec merges layers: a name is the newest layer's, a whiteout hides
/// it in the layers below, and a directory's entries are those of every
/// layer down to one that hides what is below it. `each` gets them in
/// order of name.
pub fn merge<'a>(layers: &[Image<'a>], sources: &[At], mut each: impl FnMut(&'a [u8], Merged)) {
    if let &[(layer, index)] = sources {
        // Most directories are in one layer: its entries, as they are.
        let img = layers[layer];
        for e in img.children(&img.entry(index)).filter(|e| !e.is_whiteout()) {
            each(img.name(&e), Merged::new(layer, e));
        }
        return;
    }
    // Each layer's entries are sorted: merged in one pass a layer, newest
    // first, whiteouts kept until the end to hide names below them.
    let mut merged: Vec<(&[u8], Merged)> = Vec::new();
    for &(layer, index) in sources {
        let img = layers[layer];
        let dir = img.entry(index);
        let mut lower = img.children(&dir).map(|e| (img.name(&e), e)).peekable();
        let mut upper = core::mem::take(&mut merged).into_iter().peekable();
        merged.reserve(upper.len() + dir.size as usize);
        loop {
            match (upper.peek(), lower.peek()) {
                (Some((above, _)), Some((name, _))) if above == name => {
                    // A whiteout above is closed: it hides this.
                    let (name, mut m) = upper.next().unwrap();
                    let (_, e) = lower.next().unwrap();
                    m.lower(layer, e);
                    merged.push((name, m));
                }
                (Some((above, _)), Some((name, _))) if above < name => {
                    merged.push(upper.next().unwrap());
                }
                (_, Some(_)) => {
                    let (name, e) = lower.next().unwrap();
                    merged.push((name, Merged::new(layer, e)));
                }
                (Some(_), None) => merged.push(upper.next().unwrap()),
                (None, None) => break,
            }
        }
    }
    for (name, m) in merged.into_iter().filter(|(_, m)| !m.entry.is_whiteout()) {
        each(name, m);
    }
}

/// Write the index of `layers` (each a layer's whole file, oldest first,
/// as they lie on the disk) to `out`: the tree `merge` gives, breadth
/// first, so that each directory's children are contiguous, in order of
/// hash and name.
pub fn write_index(layers: &[Image], mut out: impl Write) -> io::Result<()> {
    // Where each layer starts on the disk.
    let mut bases = Vec::new();
    let mut at = 0;
    for layer in layers {
        bases.push(at);
        at += layer.span() as u64;
    }
    // Each name's hash, the name, and what shows of it; each directory's
    // children.
    let mut tree: Vec<(u32, &[u8], Merged)> = vec![(hash(b""), b"", root(layers))];
    let mut children = Vec::new();
    let mut i = 0;
    while i < tree.len() {
        let first = tree.len();
        let sources = core::mem::take(&mut tree[i].2.sources);
        merge(layers, &sources, |name, m| tree.push((hash(name), name, m)));
        tree[first..].sort_unstable_by_key(|&(hash, name, _)| (hash, name));
        children.push(first..tree.len());
        i += 1;
    }
    let mut names = Vec::new();
    let mut end = 0;
    let mut stored = HashMap::new();
    let mut name =
        |bytes| Ok::<u32, io::Error>(fits(push(&mut stored, &mut names, &mut end, bytes)?));
    let mut metas: Vec<Meta> = Vec::new();
    let mut meta_of = HashMap::new();
    // Hard links' inodes: their first entry, by layer and the layer's inode.
    let mut inodes = HashMap::new();
    let mut links = Vec::new();
    let mut entries = Vec::with_capacity(tree.len());
    for (i, &(hash, bytes, ref m)) in tree.iter().enumerate() {
        let e = m.entry;
        let (size, off) = match e.mode & S_IFMT {
            S_IFDIR => {
                let kids = &tree[children[i].clone()];
                let dirs = kids.iter().filter(|(_, _, m)| m.entry.is_dir()).count() as u64;
                ((2 + dirs) << 32 | kids.len() as u64, children[i].start as u32)
            }
            S_IFLNK => (e.size, name(layers[m.layer].data(&e))?),
            _ => {
                if e.nlink > 1 {
                    let ino = *inodes.entry((m.layer, e.ino)).or_insert(i as u32);
                    links.push(Link { entry: i as u32, ino, nlink: e.nlink });
                }
                (e.size, fits((bases[m.layer] + e.off) / PAGE))
            }
        };
        let meta = *meta_of.entry((e.mode, e.uid, e.gid)).or_insert_with(|| {
            metas.push(Meta { mode: e.mode, uid: e.uid, gid: e.gid });
            u16::try_from(metas.len() - 1).expect("more modes, uids, and gids than an index holds")
        });
        let name_len = u16::try_from(bytes.len()).expect("a name longer than an index holds");
        entries.push(index::Entry {
            hash,
            name: name(bytes)?,
            name_len,
            meta,
            off,
            mtime: e.mtime,
            size,
        });
    }
    drop(name);
    let header = Header {
        entries: entries.len() as u32,
        metas: metas.len() as u32,
        links: links.len() as u32,
        names: fits(names.len() as u64),
    };
    out.write_all(as_bytes(slice::from_ref(&header)))?;
    out.write_all(as_bytes(&entries))?;
    out.write_all(as_bytes(&metas))?;
    out.write_all(as_bytes(&links))?;
    out.write_all(&names)?;
    out.flush()
}

/// `n` as the index's `u32`: an image too large for it fails its import.
fn fits(n: u64) -> u32 {
    u32::try_from(n).expect("an image larger than an index holds")
}

/// `values`' bytes, as the index lays them out: only for its `repr(C)`
/// structs, which have no padding (uninitialized bytes otherwise).
fn as_bytes<T>(values: &[T]) -> &[u8] {
    unsafe { slice::from_raw_parts(values.as_ptr().cast(), size_of_val(values)) }
}
