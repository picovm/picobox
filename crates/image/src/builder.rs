//! Build an image from a file tree in memory.

use crate::{ENTRY, HEADER, MAGIC, S_IFDIR, S_IFLNK, S_IFREG};
use std::collections::{BTreeMap, HashMap};
use std::string::String;
use std::vec;
use std::vec::Vec;

#[derive(Clone)]
pub enum Kind {
    File(Vec<u8>),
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
    pub fn file(data: &[u8], mode: u32) -> Self {
        Self::new(Kind::File(data.into()), mode)
    }

    pub fn dir(mode: u32) -> Self {
        Self::new(Kind::Dir, mode)
    }

    pub fn symlink(target: &str) -> Self {
        Self::new(Kind::Symlink(target.into()), 0o777)
    }

    fn new(kind: Kind, mode: u32) -> Self {
        Node {
            kind,
            mode,
            uid: 0,
            gid: 0,
            mtime: 0,
        }
    }
}

/// A file tree keyed by normalized path: no leading or trailing slash, the
/// root is "".
pub struct Builder {
    nodes: BTreeMap<String, Node>,
}

impl Default for Builder {
    fn default() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(String::new(), Node::dir(0o755));
        Builder { nodes }
    }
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

impl Builder {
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
        self.nodes.insert(path, node);
    }

    /// Remove `path` and everything under it.
    pub fn remove(&mut self, path: &str) {
        let path = normalize(path);
        self.clear_dir(&path);
        if !path.is_empty() {
            self.nodes.remove(&path);
        }
    }

    /// Remove everything under `path`, keeping `path` itself.
    pub fn clear_dir(&mut self, path: &str) {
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

    pub fn build<'a>(&'a self) -> Vec<u8> {
        // Lay out entries breadth-first, so that each directory's children
        // are contiguous; within a directory they are sorted by name, since
        // the map is sorted by path and they share the prefix.
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for path in self.nodes.keys().filter(|p| !p.is_empty()) {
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

        let mut out = MAGIC.to_vec();
        out.extend((order.len() as u64).to_le_bytes());
        // Identical contents (e.g. hard links) are stored once.
        let mut data = Vec::new();
        let mut stored: HashMap<&'a [u8], u64> = HashMap::new();
        let base = (HEADER + order.len() * ENTRY) as u64;
        let mut push = |bytes: &'a [u8]| {
            *stored.entry(bytes).or_insert_with(|| {
                data.extend_from_slice(bytes);
                base + (data.len() - bytes.len()) as u64
            })
        };
        for (i, path) in order.iter().enumerate() {
            let node = &self.nodes[*path];
            let name = &path[path.rfind('/').map_or(0, |j| j + 1)..];
            let name_off = push(name.as_bytes());
            let (ty, size, off) = match &node.kind {
                Kind::File(bytes) => (S_IFREG, bytes.len() as u64, push(&bytes[..])),
                Kind::Symlink(target) => (S_IFLNK, target.len() as u64, push(&target[..])),
                Kind::Dir => {
                    let n = children.get(path).map_or(0, |v| v.len());
                    (S_IFDIR, n as u64, first_child[i])
                }
            };
            out.extend((ty | node.mode & 0o7777).to_le_bytes());
            out.extend(node.uid.to_le_bytes());
            out.extend(node.gid.to_le_bytes());
            out.extend(parents[i].to_le_bytes());
            out.extend(name_off.to_le_bytes());
            out.extend((name.len() as u32).to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend(node.mtime.to_le_bytes());
            out.extend(size.to_le_bytes());
            out.extend(off.to_le_bytes());
        }
        out.extend(data);
        out
    }
}
