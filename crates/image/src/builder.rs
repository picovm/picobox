//! Build a layer from its file tree, writing as it goes: file contents as
//! they arrive, then, once the tree is final, names and the entries. Only
//! metadata stays in memory. Contents the layer later replaces stay in it,
//! unreferenced, and so does the padding that page-aligns every file (6%
//! of python:3-slim).

use crate::{ENTRY, IMPLIED, OPAQUE, S_IFDIR, S_IFLNK, S_IFREG};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::string::String;
use std::vec::Vec;
use std::{format, vec};

const HEADER: u64 = 16;
const PAGE: u64 = 4096;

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
    Dir,
    Symlink(Vec<u8>),
    /// The name is gone from lower layers.
    Whiteout,
}

#[derive(Clone)]
pub struct Node {
    pub kind: Kind,
    /// Permission bits; the type comes from `kind`.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: i64,
    /// `OPAQUE` and `IMPLIED`, for a directory.
    pub flags: u32,
}

impl Node {
    pub fn new(kind: Kind, mode: u32) -> Self {
        Node { kind, mode, uid: 0, gid: 0, mtime: 0, flags: 0 }
    }

    pub fn dir(mode: u32) -> Self {
        Self::new(Kind::Dir, mode)
    }

    pub fn symlink(target: &str) -> Self {
        Self::new(Kind::Symlink(target.into()), 0o777)
    }

    fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir)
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
        nodes.insert(String::new(), Node { flags: IMPLIED, ..Node::dir(0o755) });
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
    /// replacing anything else (a whiteout, a file) hides what lower layers
    /// have under it.
    pub fn insert(&mut self, path: &str, mut node: Node) {
        let path = normalize(path);
        // From the top down: making a directory clears what is under its
        // path, so bottom up it would take the directories made below it.
        let ancestors = path.match_indices('/').map(|(i, _)| &path[..i]);
        for p in ancestors {
            if !self.nodes.get(p).is_some_and(Node::is_dir) {
                // In place of what isn't a directory (a whiteout, a file),
                // lower layers' entries stay hidden.
                let replaced = self.nodes.contains_key(p);
                let flags = if replaced { IMPLIED | OPAQUE } else { IMPLIED };
                self.remove(p);
                self.nodes.insert(p.into(), Node { flags, ..Node::dir(0o755) });
            }
        }
        match self.nodes.get(&path) {
            Some(old) if old.is_dir() && node.is_dir() => node.flags |= old.flags & OPAQUE,
            Some(_) if node.is_dir() => node.flags |= OPAQUE,
            _ => {}
        }
        if !node.is_dir() {
            self.clear_dir(&path);
        }
        self.nodes.insert(path, node);
    }

    /// A whiteout: `path` goes from lower layers. What this layer has there
    /// stays (OCI image spec), and a directory's entries from lower layers
    /// stay hidden.
    pub fn whiteout(&mut self, path: &str) {
        match self.nodes.get_mut(&normalize(path)) {
            Some(node) if node.is_dir() => node.flags |= OPAQUE,
            Some(_) => {}
            None => self.insert(path, Node::new(Kind::Whiteout, 0)),
        }
    }

    /// An opaque directory: what lower layers have under `path` is hidden.
    pub fn opaque(&mut self, path: &str) {
        let path = normalize(path);
        if !self.nodes.get(&path).is_some_and(Node::is_dir) {
            self.insert(&path, Node { flags: IMPLIED, ..Node::dir(0o755) });
        }
        self.nodes.get_mut(&path).unwrap().flags |= OPAQUE;
    }

    /// Remove `path` and everything under it.
    fn remove(&mut self, path: &str) {
        let path = normalize(path);
        self.clear_dir(&path);
        if !path.is_empty() {
            self.nodes.remove(&path);
        }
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

    /// Write names and the entries, fill in the header, and return `out`.
    pub fn finish(self) -> io::Result<W> {
        let Builder { nodes, mut out, end, .. } = self;
        // The last file's last page is its own too.
        let mut end = pad(&mut out, end)?;

        // Lay out entries breadth-first, so that each directory's children
        // are contiguous; within a directory they are sorted by name, since
        // the map is sorted by path and they share the prefix.
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for path in nodes.keys().filter(|p| !p.is_empty()) {
            children.entry(parent(path)).or_default().push(path);
        }
        let mut order: Vec<&str> = vec![""];
        let mut parents: Vec<u32> = vec![0];
        let mut first_child = Vec::new();
        let mut i = 0;
        while i < order.len() {
            let kids = children.get(order[i]).map_or(&[][..], |v| v);
            first_child.push(order.len() as u64);
            for kid in kids {
                order.push(kid);
                parents.push(i as u32);
            }
            i += 1;
        }

        // Hard links: each file's first entry (its inode) and link count.
        let mut inodes: HashMap<u32, (u32, u32)> = HashMap::new();
        for (i, path) in order.iter().enumerate() {
            if let Kind::File(b) = nodes[*path].kind {
                inodes.entry(b.id).or_insert((i as u32, 0)).1 += 1;
            }
        }

        // Names and symlink targets, identical ones stored once.
        let mut stored = HashMap::new();
        let mut push = |bytes| push(&mut stored, &mut out, &mut end, bytes);
        let mut entries = Vec::with_capacity(order.len() * ENTRY);
        for (i, path) in order.iter().enumerate() {
            let node = &nodes[*path];
            let name = &path[path.rfind('/').map_or(0, |j| j + 1)..];
            let name_off = push(name.as_bytes())?;
            let (ino, nlink) = match &node.kind {
                Kind::File(b) => inodes[&b.id],
                _ => (i as u32, 1),
            };
            let (ty, size, off) = match &node.kind {
                Kind::Whiteout => (0, 0, 0),
                Kind::File(b) => (S_IFREG, b.len, b.off),
                Kind::Symlink(t) => (S_IFLNK, t.len() as u64, push(t)?),
                Kind::Dir => {
                    let n = children.get(path).map_or(0, |v| v.len());
                    (S_IFDIR, n as u64, first_child[i])
                }
            };
            entries.extend((ty | node.mode & 0o7777).to_le_bytes());
            entries.extend(node.uid.to_le_bytes());
            entries.extend(node.gid.to_le_bytes());
            entries.extend(parents[i].to_le_bytes());
            entries.extend(name_off.to_le_bytes());
            entries.extend((name.len() as u32).to_le_bytes());
            entries.extend(nlink.to_le_bytes());
            entries.extend(node.mtime.to_le_bytes());
            entries.extend(size.to_le_bytes());
            entries.extend(off.to_le_bytes());
            entries.extend(ino.to_le_bytes());
            entries.extend(node.flags.to_le_bytes());
        }
        drop(push);
        let table = end;
        out.write_all(&entries)?;

        out.seek(SeekFrom::Start(0))?;
        out.write_all(&(order.len() as u64).to_le_bytes())?;
        out.write_all(&table.to_le_bytes())?;
        out.flush()?;
        Ok(out)
    }
}

/// Zeros from `end` to the next page boundary, where a file starts: each
/// file's pages are its own, so the kernel maps them in place and writes
/// the file there (the rest of its last page is zeros, as a file's page
/// past its end must be).
fn pad(out: &mut impl Write, end: u64) -> io::Result<u64> {
    let to = end.next_multiple_of(PAGE);
    io::copy(&mut io::repeat(0).take(to - end), out)?;
    Ok(to)
}

/// Write `bytes` at `end`, unless already written; return their offset.
fn push<'a>(
    stored: &mut HashMap<&'a [u8], u64>,
    out: &mut impl Write,
    end: &mut u64,
    bytes: &'a [u8],
) -> io::Result<u64> {
    if let Some(&off) = stored.get(bytes) {
        return Ok(off);
    }
    out.write_all(bytes)?;
    stored.insert(bytes, *end);
    *end += bytes.len() as u64;
    Ok(*end - bytes.len() as u64)
}
