//! Build an image from a file tree. File contents go to a temporary spool
//! file as they arrive, so only metadata stays in memory.

use crate::{ENTRY, HEADER, MAGIC, S_IFDIR, S_IFLNK, S_IFREG};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::string::String;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::vec::Vec;
use std::{env, format, process, vec};

/// File contents: a range of the builder's spool. Hard links share one.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Blob {
    off: u64,
    len: u64,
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

/// A file tree keyed by normalized path: no leading or trailing slash, the
/// root is "".
pub struct Builder {
    nodes: BTreeMap<String, Node>,
    spool: File,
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
    pub fn new() -> io::Result<Self> {
        // Private to us, and unlinked right away: it lives as long as the
        // open file.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("wl-spool-{}-{n}", process::id()));
        let spool = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        fs::remove_file(&path)?;
        let mut nodes = BTreeMap::new();
        nodes.insert(String::new(), Node::dir(0o755));
        Ok(Builder { nodes, spool })
    }

    /// Copy `data` to the spool, for a file node.
    pub fn file(&mut self, mut data: impl Read) -> io::Result<Kind> {
        let off = self.spool.seek(SeekFrom::End(0))?;
        let len = io::copy(&mut data, &mut self.spool)?;
        Ok(Kind::File(Blob { off, len }))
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

    pub fn build(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        self.write_to(&mut out)?;
        Ok(out)
    }

    pub fn write_to<'a>(&'a self, out: &mut impl Write) -> io::Result<()> {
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

        // After the entries: file contents, copied from the spool (only
        // blobs still in the tree, each once), then names and symlink
        // targets, identical ones stored once.
        let base = (HEADER + order.len() * ENTRY) as u64;
        let mut placed: HashMap<Blob, u64> = HashMap::new();
        let mut blobs = Vec::new();
        let mut end = base;
        for path in &order {
            if let Kind::File(b) = self.nodes[*path].kind {
                placed.entry(b).or_insert_with(|| {
                    blobs.push(b);
                    end += b.len;
                    end - b.len
                });
            }
        }
        let mut small = Vec::new();
        let mut stored: HashMap<&'a [u8], u64> = HashMap::new();
        let mut push = |bytes: &'a [u8]| {
            *stored.entry(bytes).or_insert_with(|| {
                small.extend_from_slice(bytes);
                end + (small.len() - bytes.len()) as u64
            })
        };

        out.write_all(&MAGIC)?;
        out.write_all(&(order.len() as u64).to_le_bytes())?;
        for (i, path) in order.iter().enumerate() {
            let node = &self.nodes[*path];
            let name = &path[path.rfind('/').map_or(0, |j| j + 1)..];
            let name_off = push(name.as_bytes());
            let (ty, size, off) = match &node.kind {
                Kind::File(b) => (S_IFREG, b.len, placed[b]),
                Kind::Symlink(target) => (S_IFLNK, target.len() as u64, push(target)),
                Kind::Dir => {
                    let n = children.get(path).map_or(0, |v| v.len());
                    (S_IFDIR, n as u64, first_child[i])
                }
            };
            let mut e = Vec::with_capacity(ENTRY);
            e.extend((ty | node.mode & 0o7777).to_le_bytes());
            e.extend(node.uid.to_le_bytes());
            e.extend(node.gid.to_le_bytes());
            e.extend(parents[i].to_le_bytes());
            e.extend(name_off.to_le_bytes());
            e.extend((name.len() as u32).to_le_bytes());
            e.extend(0u32.to_le_bytes());
            e.extend(node.mtime.to_le_bytes());
            e.extend(size.to_le_bytes());
            e.extend(off.to_le_bytes());
            out.write_all(&e)?;
        }
        let mut spool = &self.spool;
        for b in blobs {
            spool.seek(SeekFrom::Start(b.off))?;
            io::copy(&mut spool.take(b.len), out)?;
        }
        out.write_all(&small)
    }
}
