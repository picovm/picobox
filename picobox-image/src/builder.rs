//! Build a layer as it is read: its blocks, file contents written as they
//! arrive, and its changeset, kept in memory and returned once final.
//! Contents the layer later replaces stay in its blocks, unreferenced, and
//! so does the padding that page-aligns every file (6% of python:3-slim).

use crate::PAGE;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::format;
use std::io::{self, Read, Write};
use std::string::String;
use std::vec::Vec;

/// A layer's changeset: each path's node (normalized: no leading or
/// trailing slash, the root is ""), the directories a layer only implies
/// among them. Kept as JSON (serde's form of these types), so the image's
/// metadata is made from it without the layer's blob.
pub type Changeset = BTreeMap<String, Node>;

/// File contents, already written: from byte `off` of the blocks, `len`
/// bytes. Hard links share one: `id` tells them from other files (empty
/// ones may have the same `off`).
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Extent {
    pub(crate) off: u64,
    pub(crate) len: u64,
    pub(crate) id: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Kind {
    File(Extent),
    /// Older layers' entries under it are hidden (`opaque`); the layer has
    /// it only as the parent of its entries, so its metadata is an older
    /// layer's (`implied`).
    Dir {
        opaque: bool,
        implied: bool,
    },
    Symlink(String),
    /// A device the kernel answers, by its number (`DEV_NULL`, ...).
    Device(u32),
    /// The name is gone from older layers.
    Whiteout,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Node {
    pub kind: Kind,
    /// Permission bits; the type comes from `kind`.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// In ns since 1970.
    pub mtime: i64,
}

impl Node {
    pub fn new(kind: Kind, mode: u32) -> Self {
        Node { kind, mode, uid: 0, gid: 0, mtime: 0 }
    }

    pub fn dir(mode: u32) -> Self {
        Self::new(Kind::Dir { opaque: false, implied: false }, mode)
    }

    fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir { .. })
    }
}

/// A layer being written: its changeset, and its blocks to `out`.
pub struct LayerBuilder<W: Write> {
    nodes: Changeset,
    out: W,
    end: u64,
    files: u32,
}

/// "./usr//bin/" -> "usr/bin"
fn normalize(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    parts.join("/")
}

pub(crate) fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

impl<W: Write> LayerBuilder<W> {
    pub fn new(mut out: W) -> io::Result<Self> {
        // The first page is empty: a layer's blocks are never empty, as a
        // VM maps each (and mmap maps no empty file).
        out.write_all(&[0; PAGE as usize])?;
        let mut nodes = BTreeMap::new();
        nodes.insert(String::new(), Node::new(Kind::Dir { opaque: false, implied: true }, 0o755));
        Ok(LayerBuilder { nodes, out, end: PAGE, files: 0 })
    }

    /// Write `data` out, for a file node.
    pub fn file(&mut self, mut data: impl Read) -> io::Result<Kind> {
        self.end = pad(&mut self.out, self.end)?;
        let off = self.end;
        let len = io::copy(&mut data, &mut self.out)?;
        self.end += len;
        self.files += 1;
        Ok(Kind::File(Extent { off, len, id: self.files }))
    }

    pub fn get(&self, path: &str) -> Option<&Node> {
        self.nodes.get(&normalize(path))
    }

    /// Add or replace `path`, implying missing parent directories. A
    /// directory replacing a directory keeps its children, and one
    /// replacing anything else (a whiteout, a file) hides what older layers
    /// have under it.
    pub fn insert(&mut self, path: &str, mut node: Node) {
        let path = normalize(path);
        // From the top down: making a directory clears what is under its
        // path, so bottom up it would take the directories made below it.
        let ancestors = path.match_indices('/').map(|(i, _)| &path[..i]);
        for p in ancestors {
            if !self.nodes.get(p).is_some_and(Node::is_dir) {
                // In place of what isn't a directory (a whiteout, a file),
                // older layers' entries stay hidden.
                let opaque = self.nodes.contains_key(p);
                self.nodes.insert(p.into(), Node::new(Kind::Dir { opaque, implied: true }, 0o755));
            }
        }
        if let Kind::Dir { opaque, .. } = &mut node.kind {
            match self.nodes.get(&path).map(|old| &old.kind) {
                Some(&Kind::Dir { opaque: old, .. }) => *opaque |= old,
                Some(_) => *opaque = true,
                None => {}
            }
        }
        if !node.is_dir() {
            self.clear_dir(&path);
        }
        self.nodes.insert(path, node);
    }

    /// A whiteout: `path` goes from older layers. What this layer has there
    /// stays (OCI image spec), and a directory's entries from older layers
    /// stay hidden.
    pub fn whiteout(&mut self, path: &str) {
        match self.nodes.get_mut(&normalize(path)) {
            Some(Node { kind: Kind::Dir { opaque, .. }, .. }) => *opaque = true,
            Some(_) => {}
            None => self.insert(path, Node::new(Kind::Whiteout, 0)),
        }
    }

    /// An opaque directory: what older layers have under `path` is hidden.
    pub fn opaque(&mut self, path: &str) {
        let path = normalize(path);
        if !self.nodes.get(&path).is_some_and(Node::is_dir) {
            self.insert(&path, Node::new(Kind::Dir { opaque: false, implied: true }, 0o755));
        }
        let Some(Node { kind: Kind::Dir { opaque, .. }, .. }) = self.nodes.get_mut(&path) else {
            unreachable!("a directory now")
        };
        *opaque = true;
    }

    /// Remove everything under `path` (normalized), keeping `path` itself.
    fn clear_dir(&mut self, path: &str) {
        for k in self.under(path) {
            self.nodes.remove(&k);
        }
    }

    /// The paths under `path` (normalized), not `path` itself.
    fn under(&self, path: &str) -> Vec<String> {
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
        self.nodes
            .range(prefix.clone()..)
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(&prefix))
            .filter(|k| !k.is_empty())
            .cloned()
            .collect()
    }

    /// The blocks' last page written out, and the changeset.
    pub fn finish(mut self) -> io::Result<Changeset> {
        // The last file's last page is its own too.
        pad(&mut self.out, self.end)?;
        self.out.flush()?;
        Ok(self.nodes)
    }
}

/// Zeros from `end` to the next page boundary, where a file starts: each
/// file's pages are its own, so the kernel maps them in place (the rest of
/// its last page is zeros, as a file's page past its end must be).
fn pad(out: &mut impl Write, end: u64) -> io::Result<u64> {
    let to = end.next_multiple_of(PAGE);
    io::copy(&mut io::repeat(0).take(to - end), out)?;
    Ok(to)
}
