//! Build an image from a file tree, writing as it goes: file contents as
//! they arrive, then, once the tree is final, names and the entries. Only
//! metadata stays in memory. Contents later replaced or removed stay in the
//! image, unreferenced (3% of python:3-slim), and so does the padding that
//! page-aligns large files (another 3%).

use crate::{ENTRY, MAGIC, S_IFDIR, S_IFLNK, S_IFREG};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::string::String;
use std::vec::Vec;
use std::{format, vec};

const HEADER: u64 = 24;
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
}

#[derive(Clone)]
pub struct Node {
    pub kind: Kind,
    /// Permission bits; the type comes from `kind`.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: i64,
}

impl Node {
    pub fn new(kind: Kind, mode: u32) -> Self {
        Node {
            kind,
            mode,
            uid: 0,
            gid: 0,
            mtime: 0,
        }
    }

    pub fn dir(mode: u32) -> Self {
        Self::new(Kind::Dir, mode)
    }

    pub fn symlink(target: &str) -> Self {
        Self::new(Kind::Symlink(target.into()), 0o777)
    }
}

/// A file tree keyed by normalized path (no leading or trailing slash, the
/// root is ""), being written to `out`.
pub struct Builder<W: Write + Seek> {
    nodes: BTreeMap<String, Node>,
    out: W,
    end: u64,
    files: u32,
    /// Paths the current layer added: its whiteouts don't hide them.
    layer: BTreeSet<String>,
}

/// "./usr//bin/" -> "usr/bin"
fn normalize(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    parts.join("/")
}

fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

impl<W: Write + Seek> Builder<W> {
    pub fn new(mut out: W) -> io::Result<Self> {
        out.write_all(&[0; HEADER as usize])?; // filled in by `finish`
        let mut nodes = BTreeMap::new();
        nodes.insert(String::new(), Node::dir(0o755));
        Ok(Builder {
            nodes,
            out,
            end: HEADER,
            files: 0,
            layer: BTreeSet::new(),
        })
    }

    /// Write `data` out, for a file node.
    pub fn file(&mut self, mut data: impl Read) -> io::Result<Kind> {
        // A file of a page or more starts on a page boundary, so that the
        // kernel can map its pages in place; smaller ones stay packed.
        let mut head = Vec::with_capacity(PAGE as usize);
        (&mut data).take(PAGE).read_to_end(&mut head)?;
        if head.len() as u64 == PAGE {
            let pad = self.end.next_multiple_of(PAGE) - self.end;
            io::copy(&mut io::repeat(0).take(pad), &mut self.out)?;
            self.end += pad;
        }
        let off = self.end;
        self.out.write_all(&head)?;
        let len = head.len() as u64 + io::copy(&mut data, &mut self.out)?;
        self.end += len;
        self.files += 1;
        Ok(Kind::File(Blob {
            off,
            len,
            id: self.files,
        }))
    }

    pub fn get(&self, path: &str) -> Option<&Node> {
        self.nodes.get(&normalize(path))
    }

    /// Add or replace `path`, creating missing parent directories. A
    /// directory replacing a directory keeps its children.
    pub fn insert(&mut self, path: &str, node: Node) {
        let path = normalize(path);
        if path.is_empty() {
            self.nodes.insert(path, node);
            return;
        }
        let mut p = parent(&path);
        loop {
            match self.nodes.get(p) {
                Some(n) if matches!(n.kind, Kind::Dir) => {}
                _ => {
                    self.remove(p);
                    self.nodes.insert(p.into(), Node::dir(0o755));
                    self.layer.insert(p.into());
                }
            }
            if p.is_empty() {
                break;
            }
            p = parent(p);
        }
        if !matches!(node.kind, Kind::Dir) {
            self.clear_dir(&path);
        }
        self.layer.insert(path.clone());
        self.nodes.insert(path, node);
    }

    /// Start applying another layer. Whiteouts hide only what lower layers
    /// have, as the OCI image spec says, wherever they come in the layer.
    pub fn new_layer(&mut self) {
        self.layer.clear();
    }

    /// A whiteout: `path` and everything under it go, unless this layer
    /// added it.
    pub fn whiteout(&mut self, path: &str) {
        if !self.layer.contains(&normalize(path)) {
            self.remove(path);
        }
    }

    /// An opaque directory: what lower layers put under `path` goes; what
    /// this layer added stays, with the directories leading to it.
    pub fn opaque(&mut self, path: &str) {
        let path = normalize(path);
        let prefix = if path.is_empty() { path } else { path + "/" };
        let layer = &self.layer;
        let kept = |k: &String| {
            let under = format!("{k}/");
            layer.contains(k)
                || layer
                    .range(under.clone()..)
                    .next()
                    .is_some_and(|l| l.starts_with(&under))
        };
        let lower: Vec<String> = (self.nodes.range(prefix.clone()..))
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(&prefix))
            .filter(|k| !k.is_empty() && !kept(k))
            .cloned()
            .collect();
        for k in lower {
            self.nodes.remove(&k);
        }
    }

    /// Remove `path` and everything under it.
    fn remove(&mut self, path: &str) {
        let path = normalize(path);
        self.clear_dir(&path);
        if !path.is_empty() {
            self.nodes.remove(&path);
        }
    }

    /// Remove everything under `path`, keeping `path` itself.
    fn clear_dir(&mut self, path: &str) {
        let path = normalize(path);
        let prefix = if path.is_empty() { path } else { path + "/" };
        let under: Vec<String> = self
            .nodes
            .range(prefix.clone()..)
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(&prefix))
            .filter(|k| !k.is_empty())
            .cloned()
            .collect();
        for k in under {
            self.nodes.remove(&k);
        }
    }

    /// Write names and the entries, fill in the header, and return `out`.
    pub fn finish(self) -> io::Result<W> {
        let Builder {
            nodes,
            mut out,
            mut end,
            ..
        } = self;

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
            entries.extend(0u32.to_le_bytes());
        }
        drop(push);
        let table = end;
        out.write_all(&entries)?;

        out.seek(SeekFrom::Start(0))?;
        out.write_all(&MAGIC)?;
        out.write_all(&(order.len() as u64).to_le_bytes())?;
        out.write_all(&table.to_le_bytes())?;
        out.flush()?;
        Ok(out)
    }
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
