//! Build a layer from its file tree, writing as it goes: file contents as
//! they arrive, then, once the tree is final, the tree as metadata. Only
//! metadata stays in memory. Contents the layer later replaces stay in it,
//! unreferenced, and so does the padding that page-aligns every file (6%
//! of python:3-slim).

use crate::meta::{Dinode, Perm, Stat, Tables, fits};
use crate::{IMPLIED, OPAQUE, PAGE, S_IFCHR, S_IFDIR, S_IFLNK, S_IFREG};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::string::String;
use std::vec::Vec;
use std::{format, vec};

/// Where the layer's metadata starts, a u64 (lib.rs).
const HEADER: u64 = 8;

/// File contents, already written. Hard links share one: `id` tells them
/// from other files (empty ones may have the same `off`).
#[derive(Clone, Copy)]
pub struct Blob {
    off: u64,
    len: u64,
    id: u32,
}

#[derive(Clone)]
pub enum Kind {
    File(Blob),
    /// `OPAQUE` and `IMPLIED`, or-ed into its mode in the layer.
    Dir {
        flags: u32,
    },
    Symlink(Vec<u8>),
    /// A device the kernel answers, by its number (`DEV_NULL`, ...).
    Device(u32),
    /// The name is gone from older layers.
    Whiteout,
}

#[derive(Clone)]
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
        Self::new(Kind::Dir { flags: 0 }, mode)
    }

    fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir { .. })
    }
}

/// A file tree keyed by normalized path (no leading or trailing slash, the
/// root is ""), being written to `out`.
pub struct Builder<W: Write + Seek> {
    nodes: BTreeMap<String, Node>,
    out: W,
    end: u64,
    files: u32,
}

/// "./usr//bin/" -> "usr/bin"
fn normalize(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    parts.join("/")
}

fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

impl<W: Write + Seek> Builder<W> {
    pub fn new(mut out: W) -> io::Result<Self> {
        out.write_all(&[0; HEADER as usize])?; // filled in by `finish`
        let mut nodes = BTreeMap::new();
        nodes.insert(String::new(), Node::new(Kind::Dir { flags: IMPLIED }, 0o755));
        Ok(Builder { nodes, out, end: HEADER, files: 0 })
    }

    /// Write `data` out, for a file node.
    pub fn file(&mut self, mut data: impl Read) -> io::Result<Kind> {
        self.end = pad(&mut self.out, self.end)?;
        let off = self.end;
        let len = io::copy(&mut data, &mut self.out)?;
        self.end += len;
        self.files += 1;
        Ok(Kind::File(Blob { off, len, id: self.files }))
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
                let replaced = self.nodes.contains_key(p);
                let flags = if replaced { IMPLIED | OPAQUE } else { IMPLIED };
                self.nodes.insert(p.into(), Node::new(Kind::Dir { flags }, 0o755));
            }
        }
        if let Kind::Dir { flags } = &mut node.kind {
            match self.nodes.get(&path).map(|old| &old.kind) {
                Some(&Kind::Dir { flags: old }) => *flags |= old & OPAQUE,
                Some(_) => *flags |= OPAQUE,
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
            Some(Node { kind: Kind::Dir { flags }, .. }) => *flags |= OPAQUE,
            Some(_) => {}
            None => self.insert(path, Node::new(Kind::Whiteout, 0)),
        }
    }

    /// An opaque directory: what older layers have under `path` is hidden.
    pub fn opaque(&mut self, path: &str) {
        let path = normalize(path);
        if !self.nodes.get(&path).is_some_and(Node::is_dir) {
            self.insert(&path, Node::new(Kind::Dir { flags: IMPLIED }, 0o755));
        }
        let Some(Node { kind: Kind::Dir { flags }, .. }) = self.nodes.get_mut(&path) else {
            unreachable!("a directory now")
        };
        *flags |= OPAQUE;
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
        (self.nodes.range(prefix.clone()..))
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(&prefix))
            .filter(|k| !k.is_empty())
            .cloned()
            .collect()
    }

    /// Write the tree as metadata, put where it is at the start, and return
    /// `out`.
    pub fn finish(self) -> io::Result<W> {
        let Builder { nodes, mut out, end, .. } = self;
        // The last file's last page is its own too, and the metadata starts
        // on a page boundary.
        let end = pad(&mut out, end)?;

        // Lay out dentries breadth-first, so that each directory's children
        // are contiguous; within a directory they are sorted by name, since
        // the map is sorted by path and they share the prefix.
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for path in nodes.keys().filter(|p| !p.is_empty()) {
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

        let mut t = Tables::default();
        // Hard links: each file's inode, by its blob.
        let mut inodes = HashMap::new();
        for (i, path) in order.iter().enumerate() {
            let node = &nodes[*path];
            let name = &path.as_bytes()[path.rfind('/').map_or(0, |j| j + 1)..];
            if let Kind::File(b) = node.kind
                && let Some(&ino) = inodes.get(&b.id)
            {
                t.dinodes[ino as usize].stat.nlink += 1;
                t.dentry(name, ino);
                continue;
            }
            let (ty, size, off) = match &node.kind {
                Kind::Whiteout => (0, 0, 0),
                Kind::File(b) => (S_IFREG, b.len, fits(b.off / PAGE)),
                Kind::Symlink(target) => (S_IFLNK, target.len() as u64, t.name(target)),
                &Kind::Device(number) => (S_IFCHR, 0, number),
                Kind::Dir { .. } => {
                    let n = children.get(path).map_or(0, |v| v.len());
                    (S_IFDIR, n as u64, first_child[i])
                }
            };
            let flags = if let Kind::Dir { flags } = node.kind { flags } else { 0 };
            let mode = ty | node.mode & 0o7777 | flags;
            let perm = t.perm(Perm { mode, uid: node.uid, gid: node.gid });
            let mtime = node.mtime;
            let stat = Stat { perm, nlink: 1, mtime, size };
            let ino = t.inode(Dinode { stat, off, parent: 0 });
            if let Kind::File(b) = node.kind {
                inodes.insert(b.id, ino);
            }
            t.dentry(name, ino);
        }
        t.write(&mut out)?;
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&end.to_le_bytes())?;
        out.flush()?;
        Ok(out)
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
