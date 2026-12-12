//! `pbox image`: an environment's changes as a layer over its
//! image, from what init's `dump --changed /` writes (the file stream of every
//! entry without NODUMP, and on stderr each changed directory's names,
//! `listings`), and the new image named in the store.

use super::{blob, complete, edit_names, lock_names, name, sha256_hex};
use crate::ImageFile;
use crate::env::{Entry, bytes, read_entry};
use crate::store::{self, write_aside};
use picobox_abi::HUGE_PAGE_SIZE;
use picobox_image::meta::{Inode, Meta, Perm, ROOT};
use picobox_image::{PAGE, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use picobox_init::{DIR, FILE, LINK, SYMLINK};
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// A layer's media type, as `import::layer` reads it: a plain tar.
const TAR: &str = "application/vnd.oci.image.layer.v1.tar";

/// A name in a changed directory, as `dump --changed` lists it.
#[derive(Clone)]
struct Named {
    name: String,
    ino: u32,
    /// NODUMP: the image's inode, unchanged (maybe renamed or moved).
    nodump: bool,
}

/// The changed directories (their paths as a layer's: no leading `/`, the
/// root `""`) and each one's names, from `dump --changed`'s stderr: records
/// each ending in a NUL, a directory's path (from `/`) and then a record
/// per name in it, `<ino> <d|-> <name>`, `d` for NODUMP (as `lsattr` shows
/// chattr's `d`).
fn listings(bytes: &[u8]) -> Result<BTreeMap<String, Vec<Named>>, Box<dyn Error>> {
    let mut dirs: BTreeMap<String, Vec<Named>> = BTreeMap::new();
    let mut dir = None;
    for record in bytes.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let record = std::str::from_utf8(record).map_err(|_| "a listing's name not UTF-8")?;
        let bad = || format!("dump's listing: {record:?}");
        if let Some(path) = record.strip_prefix('/') {
            let path = path.trim_end_matches('/').to_owned();
            dirs.entry(path.clone()).or_default();
            dir = Some(path);
            continue;
        }
        let mut fields = record.splitn(3, ' ');
        let (ino, flag, name) = (fields.next(), fields.next(), fields.next());
        let ino = ino.and_then(|n| n.parse().ok()).ok_or_else(bad)?;
        let nodump = match flag {
            Some("d") => true,
            Some("-") => false,
            _ => return Err(bad().into()),
        };
        let name = name.filter(|n| !n.contains('/') && !["", ".", ".."].contains(n));
        let name = name.ok_or_else(bad)?.to_owned();
        let names = dir.as_ref().and_then(|d| dirs.get_mut(d)).ok_or_else(bad)?;
        names.push(Named { name, ino, nodump });
    }
    Ok(dirs)
}

/// The image a run started from (`store::layers`'s: its layers' blocks, ours
/// last, then its metadata), whose inode numbers are the guest's for what came
/// from it unchanged.
struct Base<'a> {
    meta: Meta<'a>,
    blocks: &'a [ImageFile],
}

impl Base<'_> {
    /// The inode `name` names in directory `dir`.
    fn child(&self, dir: u32, name: &str) -> Option<u32> {
        let children = self.meta.children(&self.meta.inodes[dir as usize]);
        Some(children[self.meta.search(children, name.as_bytes()).ok()?].ino())
    }

    fn is_dir(&self, ino: u32) -> bool {
        self.meta.mode(ino) & S_IFMT == S_IFDIR
    }

    /// A file's data, in the blocks: its first page counted from the first
    /// layer's start, each layer from a 2 MiB boundary.
    fn data(&self, inode: &Inode) -> &[u8] {
        let len = inode.stat.size as usize;
        let mut off = inode.off as usize * PAGE as usize;
        for layer in self.blocks {
            let span = layer.len().next_multiple_of(HUGE_PAGE_SIZE as usize);
            if off < span {
                return &layer[off..][..len];
            }
            off -= span;
        }
        &[] // an empty file's place may be past the last layer's end
    }
}

/// Writes the layer's tar: the image's inodes a rename or move put at a
/// new path, the dump's entries, then the whiteouts.
struct Writer<'a, W: Write> {
    base: Base<'a>,
    changed: BTreeMap<String, Vec<Named>>,
    tar: tar::Builder<W>,
    /// The image's files copied so far, by inode, to the path of the first:
    /// a hard link's other names link to it.
    copied: HashMap<u32, String>,
    whiteouts: Vec<String>,
    /// The directories left to walk (`directory`'s arguments).
    todo: Vec<(String, u32, Option<u32>)>,
}

impl<W: Write> Writer<'_, W> {
    /// Directory `path` of the run's tree, its inode `ino` (read only if it
    /// isn't listed: then it is the image's, unchanged), and what the image
    /// has at `path`, `below` (its inode, if a directory): the image's names
    /// at `path` it no longer has go (whiteouts), and each image inode now
    /// at a path the image has another there is copied from the image (a
    /// rename or a move: NODUMP keeps, so the dump has none of it), a
    /// directory with what is in it (`todo`).
    fn directory(&mut self, path: &str, ino: u32, below: Option<u32>) -> io::Result<()> {
        let names: Vec<Named> = match self.changed.get(path) {
            Some(names) => names.clone(),
            None => {
                let meta = &self.base.meta;
                let children = meta.children(&meta.inodes[ino as usize]);
                let name = |e| String::from_utf8_lossy(meta.name(e)).into_owned();
                children
                    .iter()
                    .map(|e| Named { name: name(e), ino: e.ino(), nodump: true })
                    .collect()
            }
        };
        if let Some(below) = below {
            let meta = &self.base.meta;
            let now: BTreeSet<&str> = names.iter().map(|n| n.name.as_str()).collect();
            for e in meta.children(&meta.inodes[below as usize]) {
                let name = String::from_utf8_lossy(meta.name(e));
                if !now.contains(&*name) {
                    self.whiteouts.push(join(path, &format!(".wh.{name}")));
                }
            }
        }
        for Named { name, ino, nodump } in names {
            let at = join(path, &name);
            let there = below.and_then(|dir| self.base.child(dir, &name));
            let below = there.filter(|&ino| self.base.is_dir(ino));
            if nodump && ino as usize >= self.base.meta.inodes.len() {
                return Err(io::Error::other(format!("{at}: NODUMP on no image inode {ino}")));
            }
            let moved = nodump && there != Some(ino);
            if moved {
                entry(&self.base, &mut self.copied, &mut self.tar, &at, ino)?;
            }
            // A changed directory's names are listed; an image directory
            // moved is copied whole; one in place is walked only to the
            // changed directories under it.
            let image_dir = nodump && self.base.is_dir(ino);
            let walk_image = image_dir && (moved || self.changed_below(&at));
            if self.changed.contains_key(&at) || walk_image {
                self.todo.push((at, ino, below));
            }
        }
        Ok(())
    }

    /// Whether a changed directory is under `path`.
    fn changed_below(&self, path: &str) -> bool {
        let prefix = format!("{path}/");
        let first = self.changed.range(prefix.clone()..).next();
        first.is_some_and(|(p, _)| p.starts_with(&prefix))
    }
}

/// The image's inode `ino` at `path`, as a tar entry: a file (its data
/// from the image's blocks, or a hard link to where `copied` says it was
/// written first), a symlink, or a directory (what is in it follows).
/// The entry keeps the inode's owner, mode and time.
fn entry(
    base: &Base,
    copied: &mut HashMap<u32, String>,
    tar: &mut tar::Builder<impl Write>,
    path: &str,
    ino: u32,
) -> io::Result<()> {
    let meta = &base.meta;
    let inode = &meta.inodes[ino as usize];
    let perm = meta.perm(inode);
    let mut header = header(perm, inode.stat.mtime);
    match perm.mode & S_IFMT {
        S_IFREG => {
            if let Some(first) = copied.get(&ino) {
                header.set_entry_type(tar::EntryType::Link);
                return tar.append_link(&mut header, path, first);
            }
            copied.insert(ino, path.to_owned());
            let data = base.data(inode);
            header.set_size(data.len() as u64);
            tar.append_data(&mut header, path, data)
        }
        S_IFLNK => {
            header.set_entry_type(tar::EntryType::Symlink);
            let target = String::from_utf8_lossy(meta.target(inode)).into_owned();
            tar.append_link(&mut header, path, target)
        }
        S_IFDIR => {
            header.set_entry_type(tar::EntryType::Directory);
            tar.append_data(&mut header, path, io::empty())
        }
        _ => Ok(()), // devices: our layer's alone, under /dev, which dump skips
    }
}

/// Append to `tar` the files of `image` (`store::layers`'s) at `path` (a
/// layer path, its symlinks followed) as `name` (`pbox build`'s COPY
/// --from): a directory as what is in it, not itself (as `host_files`),
/// each entry as `entry` writes it, a hard link within the subtree a link.
pub(crate) fn image_files(
    image: &[ImageFile],
    path: &str,
    name: &str,
    tar: &mut tar::Builder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    let (meta, blocks) = image.split_last().ok_or("an image without metadata")?;
    let base = Base { meta: Meta::new(meta), blocks };
    let ino = base.meta.walk(ROOT, path.as_bytes()).ok_or(format!("/{path}: not found"))?;
    let mut copied = HashMap::new();
    // A worklist, as `layer`'s: each inode, its name, and whether it is
    // `path` itself.
    let mut todo = vec![(ino, name.to_owned(), true)];
    while let Some((ino, name, top)) = todo.pop() {
        let dir = base.is_dir(ino);
        if !(top && dir) {
            entry(&base, &mut copied, tar, &name, ino)?;
        }
        if dir {
            let children = base.meta.children(&base.meta.inodes[ino as usize]);
            for e in children.iter().rev() {
                let child = String::from_utf8_lossy(base.meta.name(e));
                todo.push((e.ino(), join(&name, &child), false));
            }
        }
    }
    Ok(())
}

/// An empty tar entry's header, a regular file's (`set_entry_type` for
/// another), of `perm`'s mode and owner, its mtime `mtime` (ns).
fn header(perm: &Perm, mtime: i64) -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_mode(perm.mode & 0o7777);
    header.set_uid(perm.uid.into());
    header.set_gid(perm.gid.into());
    header.set_mtime((mtime / 1_000_000_000).max(0) as u64);
    header.set_size(0);
    header
}

/// `path`'s child `name`, as a layer's path.
pub(crate) fn join(path: &str, name: &str) -> String {
    if path.is_empty() { name.to_owned() } else { format!("{path}/{name}") }
}

/// Append to `tar` the host's file or directory `path` (followed,
/// if a symlink) as `name` (`pbox build`'s COPY), a directory as what is in
/// it, not itself (its place keeps the image's directory, or is made 0755).
/// Entries are root's, of their file's mode and time (`mtime`, in ns, in
/// place of each file's if given: `pbox build`'s cache key, 0), by name;
/// symlinks under a directory stay symlinks; sockets, fifos and devices are
/// left out.
pub(crate) fn host_files(
    path: &Path,
    name: &str,
    mtime: Option<i64>,
    tar: &mut tar::Builder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    // A worklist, as `layer`'s: each host path, its metadata, its name, and
    // whether it is `path` itself.
    let mut todo = vec![(path.to_owned(), fs::metadata(path)?, name.to_owned(), true)];
    while let Some((path, meta, name, top)) = todo.pop() {
        let perm = Perm { mode: meta.mode(), uid: 0, gid: 0 };
        let own = meta.mtime() * 1_000_000_000; // seconds: ustar's
        let mut header = header(&perm, mtime.unwrap_or(own));
        if meta.is_dir() {
            if !top {
                header.set_entry_type(tar::EntryType::Directory);
                tar.append_data(&mut header, format!("{name}/"), io::empty())?;
            }
            let children = fs::read_dir(&path)?.map(|e| Ok(e?.file_name()));
            let mut children = children.collect::<io::Result<Vec<_>>>()?;
            children.sort();
            for child in children.into_iter().rev() {
                let at = path.join(&child);
                let meta = fs::symlink_metadata(&at)?;
                todo.push((at, meta, join(&name, &child.to_string_lossy()), false));
            }
        } else if meta.is_symlink() {
            header.set_entry_type(tar::EntryType::Symlink);
            tar.append_link(&mut header, &name, fs::read_link(&path)?)?;
        } else if meta.is_file() {
            header.set_size(meta.len());
            tar.append_data(&mut header, &name, File::open(&path)?)?;
        }
    }
    Ok(())
}

/// Write to `out` the layer of a run's changes over `image` (its files, as
/// `store::layers` maps them), as a tar `import::layer` reads: from the
/// image, what a rename or move put elsewhere (`Writer::directory`); then
/// `dump`'s entries, so a file changed in a moved directory is the dump's;
/// then a whiteout for each of the image's names gone.
pub(crate) fn layer(
    image: &[ImageFile],
    dump: impl Read,
    listing: &[u8],
    out: impl Write,
) -> Result<(), Box<dyn Error>> {
    let (meta, blocks) = image.split_last().ok_or("an image without metadata")?;
    let base = Base { meta: Meta::new(meta), blocks };
    let changed = listings(listing)?;
    let tar = tar::Builder::new(out);
    let todo = vec![(String::new(), ROOT, Some(ROOT))];
    let copied = HashMap::new();
    let whiteouts = Vec::new();
    let mut w = Writer { base, changed, tar, copied, whiteouts, todo };
    // A worklist, not recursion: the guest makes the tree's depth.
    while let Some((path, ino, below)) = w.todo.pop() {
        w.directory(&path, ino, below)?;
    }
    let mut dump = io::BufReader::new(dump);
    while let Some(Entry { head, path }) = read_entry(&mut dump)? {
        let ty = match head.kind {
            FILE => tar::EntryType::Regular,
            DIR => tar::EntryType::Directory,
            SYMLINK => tar::EntryType::Symlink,
            LINK => tar::EntryType::Link,
            _ => continue, // a device or fifo: our layer has /dev's (`import::layer`)
        };
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(ty);
        header.set_mode(head.mode);
        header.set_uid(head.uid.into());
        header.set_gid(head.gid.into());
        header.set_mtime(head.mtime);
        header.set_size(0);
        match head.kind {
            FILE => {
                header.set_size(head.len);
                w.tar.append_data(&mut header, path, (&mut dump).take(head.len))?;
            }
            DIR => w.tar.append_data(&mut header, path, io::empty())?,
            _ => {
                let target = OsString::from_vec(bytes(&mut dump, head.len)?);
                w.tar.append_link(&mut header, path, target)?;
            }
        }
    }
    for path in &w.whiteouts {
        let mut header = header(&Perm::default(), 0);
        w.tar.append_data(&mut header, path, io::empty())?;
    }
    w.tar.into_inner()?.flush()?;
    Ok(())
}

/// Name `reference` (in full) the image of manifest `base` with `layer`
/// (`store_tar`'s) over it, its config the base's: the new manifest's hex.
pub fn layered(
    data: &Path,
    base: &str,
    reference: &str,
    layer: (String, u64),
) -> Result<String, Box<dyn Error>> {
    let mut image = Manifest::read(data, base)?;
    image.push(layer)?;
    let hex = image.store(data)?;
    name_stored(data, reference, &hex)?;
    Ok(hex)
}

/// The layer of a run's changes over manifest `base` (`layer`), stored
/// (`store_tar`): its hex and size.
pub fn changes(
    data: &Path,
    base: &str,
    dump: impl Read,
    listing: &[u8],
) -> Result<(String, u64), Box<dyn Error>> {
    let image = store::layers(data, base)?;
    store_tar(data, |out| layer(&image, dump, listing, out))
}

/// A layer, the plain tar `write` writes, stored by its digest, so the
/// same layer stored twice is one: its hex and size, the tar's. It is kept
/// converted, its tar removed once read (as a pulled or loaded
/// layer's is); a tar the converter refuses fails here, kept for nothing: it is
/// ours (a dump's or the context's), not a registry's.
pub(crate) fn store_tar(
    data: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> Result<(), Box<dyn Error>>,
) -> Result<(String, u64), Box<dyn Error>> {
    let aside = store::aside(&blob(data, "layer"));
    let stored = File::create(&aside).map_err(Box::from).and_then(|f| {
        let mut out = BufWriter::new(f);
        write(&mut out)?;
        out.flush()?;
        let mut hash = Hashing::new();
        io::copy(&mut File::open(&aside)?, &mut hash)?;
        let (hex, size) = (hash.hex(), fs::metadata(&aside)?.len());
        store::convert(&store::layer_path(data, &hex), |f| super::import::layer(&aside, TAR, f))?;
        Ok((hex, size))
    });
    // Not checked: a gc may have taken the tar, young no more, as it was
    // converted (`store::GRACE`); the layer is whole all the same.
    let _ = fs::remove_file(&aside);
    stored
}

/// An image as its manifest and config, read from the store and changed
/// (`pbox image`'s layer, `pbox build`'s layers and config) before it is
/// stored as a new one.
pub(crate) struct Manifest {
    pub manifest: Value,
    pub config: Value,
}

impl Manifest {
    /// The image of manifest `hex`.
    pub fn read(data: &Path, hex: &str) -> Result<Manifest, Box<dyn Error>> {
        let read = |hex: &str| -> Result<Value, Box<dyn Error>> {
            Ok(serde_json::from_slice(&fs::read(blob(data, hex))?)?)
        };
        let manifest = read(hex)?;
        let config = read(sha256_hex(super::digest(&manifest["config"])?)?)?;
        Ok(Manifest { manifest, config })
    }

    /// One layer more, a plain tar as `store_tar` gives it (its hex
    /// and size), its digest added to the config's `diff_ids` too.
    pub fn push(&mut self, (hex, size): (String, u64)) -> Result<(), Box<dyn Error>> {
        let digest = format!("sha256:{hex}");
        let diff_ids = self.config["rootfs"]["diff_ids"].as_array_mut();
        diff_ids.ok_or("a config without diff_ids")?.push(digest.clone().into());
        let layers = self.manifest["layers"].as_array_mut().ok_or("manifest without layers")?;
        layers.push(json!({ "mediaType": TAR, "digest": digest, "size": size }));
        Ok(())
    }

    /// Stored, its config and then its manifest, each by its digest, and
    /// converted, its metadata made, as a pull's are: its manifest's hex.
    pub fn store(&mut self, data: &Path) -> Result<String, Box<dyn Error>> {
        let hex = self.put(data)?;
        store::layers(data, &hex)?;
        Ok(hex)
    }

    /// Its config and manifest stored, each by its digest, its layers not
    /// converted: its manifest's hex.
    pub fn put(&mut self, data: &Path) -> Result<String, Box<dyn Error>> {
        stored(data, &self.config)?;
        let hex = self.hex()?;
        stored(data, &self.manifest)?;
        Ok(hex)
    }

    /// Its manifest's hex, as `store` would store it, nothing stored: its
    /// config's digest and size set in the manifest.
    pub fn hex(&mut self) -> Result<String, Box<dyn Error>> {
        let config = serde_json::to_vec(&self.config)?;
        self.manifest["config"]["digest"] = format!("sha256:{}", super::sha256(&config)).into();
        self.manifest["config"]["size"] = config.len().into();
        Ok(super::sha256(&serde_json::to_vec(&self.manifest)?))
    }
}

/// Name `reference` (in full) the stored manifest `hex`, once all it names
/// is here (a `gc` at once may have taken a blob before it was named).
pub(crate) fn name_stored(data: &Path, reference: &str, hex: &str) -> Result<(), Box<dyn Error>> {
    let _lock = lock_names(data)?;
    if !complete(data, hex)? {
        return Err(format!("{reference}: a blob of its image is gone: run it again").into());
    }
    edit_names(data, |names| name(names, reference, hex))
}

/// `value` stored as a blob, by its digest.
fn stored(data: &Path, value: &Value) -> Result<(), Box<dyn Error>> {
    let bytes = serde_json::to_vec(value)?;
    write_aside(&blob(data, &super::sha256(&bytes)), |f| Ok(f.write_all(&bytes)?))
}

/// A writer that hashes what it is given, sha256.
pub(crate) struct Hashing(Context);

impl Hashing {
    pub fn new() -> Hashing {
        Hashing(Context::new(&SHA256))
    }

    /// The hex of what it was given.
    pub fn hex(self) -> String {
        super::hex(self.0.finish())
    }
}

impl Write for Hashing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Images of fixtures, a dump's stream and listing as `dump --changed /`
/// writes them, over a base image of `BASE`, read back from the store.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::env;
    use crate::oci::sha256;
    use picobox_init::{END, ENTRY, Head, OTHER};
    use std::path::PathBuf;

    /// The base image's one layer.
    const BASE: [(&str, &[u8]); 9] = [
        ("etc/passwd", b"root"),
        ("etc/gone", b"x"),
        ("keep", b"keep"),
        ("old/dir/a", b"a"),
        ("old/dir/sub/b", b"b"),
        ("old/dir/sub/d", b"d"),
        ("tree/x", b"x"),
        ("tree/z", b"z"),
        ("hl", b"hl"),
    ];

    /// Inode numbers the run gave what it made: past any of the image's.
    const NEW: u32 = 1 << 20;

    /// A store holding the base image.
    struct Store {
        data: PathBuf,
        base: String,
        image: Vec<ImageFile>,
    }

    fn put(data: &Path, bytes: &[u8]) -> String {
        let hex = sha256(bytes);
        fs::write(blob(data, &hex), bytes).unwrap();
        hex
    }

    impl Store {
        fn new(test: &str) -> Store {
            let data =
                std::env::temp_dir().join(format!("pbox-layer-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&data);
            fs::create_dir_all(blob(&data, "")).unwrap();
            let mut t = tar::Builder::new(Vec::new());
            BASE.iter().for_each(|(path, data)| file(&mut t, path, data));
            let layer = put(&data, &t.into_inner().unwrap());
            let config =
                json!({ "rootfs": { "type": "layers", "diff_ids": [format!("sha256:{layer}")] } });
            let config = put(&data, &serde_json::to_vec(&config).unwrap());
            let manifest = json!({
                "schemaVersion": 2,
                "config": { "digest": format!("sha256:{config}") },
                "layers": [{ "mediaType": TAR, "digest": format!("sha256:{layer}") }],
            });
            let base = put(&data, &serde_json::to_vec(&manifest).unwrap());
            let image = store::layers(&data, &base).unwrap();
            Store { data, base, image }
        }

        fn meta(&self) -> Meta<'_> {
            Meta::new(self.image.last().unwrap())
        }

        /// The base image's inode at `path`, as the guest numbers it.
        fn ino(&self, path: &str) -> u32 {
            self.meta().walk(ROOT, path.as_bytes()).unwrap()
        }

        /// Into `out`, the listing of changed directory `dir`: the names of
        /// the image's directory `was` (none for one the run made) but
        /// `gone`, each NODUMP, then `added` (name, inode, NODUMP).
        fn list(
            &self,
            out: &mut Vec<u8>,
            dir: &str,
            was: Option<&str>,
            gone: &[&str],
            added: &[(&str, u32, bool)],
        ) {
            out.extend(format!("/{dir}\0").as_bytes());
            let meta = self.meta();
            let kept = was.map(|was| meta.children(&meta.inodes[self.ino(was) as usize]));
            for e in kept.unwrap_or_default() {
                let name = std::str::from_utf8(meta.name(e)).unwrap();
                if !gone.contains(&name) {
                    out.extend(format!("{} d {name}\0", e.ino()).as_bytes());
                }
            }
            for (name, ino, nodump) in added {
                let flag = if *nodump { "d" } else { "-" };
                out.extend(format!("{ino} {flag} {name}\0").as_bytes());
            }
        }

        /// The image made of `dump` and `listing`, its files mapped.
        fn image(&self, dump: Dump, listing: &[u8]) -> Image {
            let dump = dump.end();
            let layer = changes(&self.data, &self.base, &dump[..], listing).unwrap();
            let hex = layered(&self.data, &self.base, "layer-test", layer).unwrap();
            Image(store::layers(&self.data, &hex).unwrap())
        }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.data);
        }
    }

    struct Image(Vec<ImageFile>);

    impl Image {
        fn base(&self) -> Base<'_> {
            let (meta, blocks) = self.0.split_last().unwrap();
            Base { meta: Meta::new(meta), blocks }
        }

        fn ino(&self, path: &str) -> Option<u32> {
            self.base().meta.walk(ROOT, path.as_bytes())
        }

        /// The file at `path`'s data, if there is one.
        fn read(&self, path: &str) -> Option<Vec<u8>> {
            let base = self.base();
            Some(base.data(&base.meta.inodes[self.ino(path)? as usize]).to_vec())
        }
    }

    fn header(ty: tar::EntryType, size: usize, mode: u32) -> tar::Header {
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(ty);
        h.set_size(size as u64);
        h.set_mode(mode);
        h.set_mtime(1000);
        h.set_uid(0);
        h.set_gid(0);
        h
    }

    fn file(t: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
        let mut h = header(tar::EntryType::Regular, data.len(), 0o644);
        t.append_data(&mut h, path, data).unwrap();
    }

    /// A stream as `dump --changed` writes it: each entry root's, of mtime 1000.
    struct Dump(Vec<u8>);

    impl Dump {
        fn entry(&mut self, kind: u8, path: &str, mode: u32, data: &[u8]) {
            let path = path.trim_end_matches('/').as_bytes();
            env::dump::put(&mut self.0, kind, mode, 1000, path, data);
        }

        fn file(&mut self, path: &str, data: &[u8]) {
            self.entry(FILE, path, 0o644, data);
        }

        fn dir(&mut self, path: &str) {
            self.entry(DIR, path, 0o755, b"");
        }

        fn end(mut self) -> Vec<u8> {
            self.0.extend([END; ENTRY]);
            self.0
        }
    }

    fn dump() -> Dump {
        Dump(Vec::new())
    }

    fn some(data: &[u8]) -> Option<Vec<u8>> {
        Some(data.to_vec())
    }

    /// A file the run made is in the layer, beside the image's.
    #[test]
    fn a_new_file() {
        let store = Store::new("new");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &[], &[("added", NEW, false)]);
        let mut tar = dump();
        tar.file("added", b"new");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("added"), some(b"new"));
        assert_eq!(image.read("keep"), some(b"keep"));
    }

    /// A file changed in an unchanged directory: no listing, only the dump.
    #[test]
    fn a_changed_file() {
        let store = Store::new("changed");
        let mut tar = dump();
        tar.file("etc/passwd", b"root2");
        let image = store.image(tar, &[]);
        assert_eq!(image.read("etc/passwd"), some(b"root2"));
        assert_eq!(image.read("etc/gone"), some(b"x"));
    }

    /// A file deleted from the image is whited out.
    #[test]
    fn a_deleted_file() {
        let store = Store::new("deleted");
        let mut listing = Vec::new();
        store.list(&mut listing, "etc", Some("etc"), &["gone"], &[]);
        let mut tar = dump();
        tar.dir("etc/");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("etc/gone"), None);
        assert_eq!(image.read("etc/passwd"), some(b"root"));
    }

    /// A directory deleted from the image goes with all in it.
    #[test]
    fn a_deleted_directory() {
        let store = Store::new("deleted-dir");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &["tree"], &[]);
        let image = store.image(dump(), &listing);
        assert_eq!(image.ino("tree"), None);
        assert_eq!(image.read("keep"), some(b"keep"));
    }

    /// A renamed image file keeps NODUMP, so the dump has none of it: its
    /// data comes from the image.
    #[test]
    fn a_renamed_file() {
        let store = Store::new("renamed");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &["keep"], &[("kept", store.ino("keep"), true)]);
        let image = store.image(dump(), &listing);
        assert_eq!(image.read("kept"), some(b"keep"));
        assert_eq!(image.ino("keep"), None);
    }

    /// A moved image directory: its whole subtree from the image.
    #[test]
    fn a_moved_directory() {
        let store = Store::new("moved");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &[], &[("new", NEW, false)]);
        store.list(&mut listing, "old", Some("old"), &["dir"], &[]);
        store.list(&mut listing, "new", None, &[], &[("dir", store.ino("old/dir"), true)]);
        let mut tar = dump();
        tar.dir("new/");
        tar.dir("old/");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("new/dir/a"), some(b"a"));
        assert_eq!(image.read("new/dir/sub/b"), some(b"b"));
        assert_eq!(image.ino("old/dir"), None);
        assert!(image.ino("old").is_some());
    }

    /// In a moved image directory, a file changed is the dump's, and a
    /// directory whose names changed has its listing's names: one deleted
    /// is gone, one made is the dump's.
    #[test]
    fn changes_in_a_moved_directory() {
        let store = Store::new("moved-changed");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &["old"], &[("dir", store.ino("old/dir"), true)]);
        store.list(&mut listing, "dir/sub", Some("old/dir/sub"), &["b"], &[("c", NEW, false)]);
        let mut tar = dump();
        tar.file("dir/a", b"a2");
        tar.dir("dir/sub/");
        tar.file("dir/sub/c", b"c");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("dir/a"), some(b"a2"));
        assert_eq!(image.read("dir/sub/b"), None);
        assert_eq!(image.read("dir/sub/c"), some(b"c"));
        assert_eq!(image.read("dir/sub/d"), some(b"d"));
        assert_eq!(image.ino("old"), None);
    }

    /// A file deleted deep in unchanged image directories: only its own
    /// directory is listed, and the walk reaches it through theirs.
    #[test]
    fn a_file_deleted_deep() {
        let store = Store::new("deep");
        let mut listing = Vec::new();
        store.list(&mut listing, "old/dir/sub", Some("old/dir/sub"), &["b"], &[]);
        let mut tar = dump();
        tar.dir("old/dir/sub/");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("old/dir/sub/b"), None);
        assert_eq!(image.read("old/dir/sub/d"), some(b"d"));
    }

    /// What a tar's header can't hold whole reaches the layer, a name past
    /// 100 bytes and a uid past 2,097,151; a device or fifo doesn't (our
    /// layer has /dev's).
    #[test]
    fn a_long_name_and_a_large_uid() {
        let store = Store::new("kinds");
        let long = "l".repeat(120);
        let mut listing = Vec::new();
        let added = [("p", NEW, false), (long.as_str(), NEW, false)];
        store.list(&mut listing, "", Some("/"), &[], &added);
        let mut tar = dump();
        tar.entry(OTHER, "p", 0o644, b"");
        let (path_len, len) = (long.len() as u32, 1);
        let head =
            Head { kind: FILE, mode: 0o600, uid: 3_000_000, gid: 7, mtime: 1000, path_len, len };
        tar.0.extend(head.bytes());
        tar.0.extend(long.as_bytes());
        tar.0.extend(b"x");
        let image = store.image(tar, &listing);
        assert_eq!(image.read(&long), some(b"x"));
        let base = image.base();
        let inode = |path: &str| &base.meta.inodes[image.ino(path).unwrap() as usize];
        let perm = base.meta.perm(inode(&long));
        assert_eq!((perm.uid, perm.gid), (3_000_000, 7));
        assert_eq!(image.ino("p"), None);
    }

    /// A hard link to an image file changes its link count, so both names
    /// (its image inode, without NODUMP) are the dump's, one inode in the
    /// new image.
    #[test]
    fn a_hard_link_to_an_image_file() {
        let store = Store::new("link");
        let mut listing = Vec::new();
        let hl = store.ino("hl");
        store.list(&mut listing, "", Some("/"), &["hl"], &[("hl", hl, false), ("hl2", hl, false)]);
        let mut tar = dump();
        tar.file("hl", b"hl");
        tar.entry(LINK, "hl2", 0o644, b"hl");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("hl2"), some(b"hl"));
        assert_eq!(image.ino("hl2"), image.ino("hl"));
    }

    /// A directory deleted and made again: the image's names in it are
    /// whited out, one made again under an old name is the dump's.
    #[test]
    fn a_directory_made_again() {
        let store = Store::new("again");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &["tree"], &[("tree", NEW, false)]);
        store.list(&mut listing, "tree", None, &[], &[("x", NEW + 1, false)]);
        let mut tar = dump();
        tar.dir("tree/");
        tar.file("tree/x", b"again");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("tree/x"), some(b"again"));
        assert_eq!(image.ino("tree/z"), None);
    }

    /// An image directory moved where the image had another: what that one
    /// had is whited out, the moved one's names from the image.
    #[test]
    fn a_directory_moved_over_another() {
        let store = Store::new("over");
        let mut listing = Vec::new();
        let moved = store.ino("old/dir");
        store.list(&mut listing, "", Some("/"), &["tree"], &[("tree", moved, true)]);
        store.list(&mut listing, "old", Some("old"), &["dir"], &[]);
        let mut tar = dump();
        tar.dir("old/");
        let image = store.image(tar, &listing);
        assert_eq!(image.read("tree/a"), some(b"a"));
        assert_eq!(image.read("tree/sub/b"), some(b"b"));
        assert_eq!(image.ino("tree/x"), None);
        assert_eq!(image.ino("tree/z"), None);
        assert_eq!(image.ino("old/dir"), None);
    }

    /// The same changes made into an image twice are one layer, one image.
    #[test]
    fn the_same_changes_once() {
        let store = Store::new("twice");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &["keep"], &[("added", NEW, false)]);
        let dump = || {
            let mut tar = dump();
            tar.file("added", b"new");
            tar.end()
        };
        let made = || {
            let layer = changes(&store.data, &store.base, &dump()[..], &listing).unwrap();
            layered(&store.data, &store.base, "layer-test", layer).unwrap()
        };
        assert_eq!(made(), made());
    }

    /// A subtree of an image written as another's layer (`image_files`):
    /// a directory's contents under the new name, each entry's owner,
    /// mode and time the image's, a hard link within it one inode, a
    /// symlink as it is, the top directory not written; a file as the name
    /// itself.
    #[test]
    fn an_image_s_files_copied() {
        let store = Store::new("image-files");
        let mut listing = Vec::new();
        store.list(&mut listing, "", Some("/"), &[], &[("src", NEW, false)]);
        let mut t = dump();
        // Its own mode, which the copy's top directory doesn't take.
        t.entry(DIR, "src", 0o700, b"");
        let f = Head {
            kind: FILE,
            mode: 0o640,
            uid: 1000,
            gid: 1000,
            mtime: 1000,
            path_len: 5,
            len: 1,
        };
        t.0.extend(f.bytes());
        t.0.extend(b"src/f");
        t.0.extend(b"f");
        t.entry(LINK, "src/h", 0o640, b"src/f");
        t.entry(SYMLINK, "src/l", 0o777, b"f");
        t.dir("src/d");
        t.file("src/d/g", b"g");
        let source = store.image(t, &listing);
        let layer = store_tar(&store.data, |out| {
            let mut tar = tar::Builder::new(out);
            image_files(&source.0, "src", "dst", &mut tar)?;
            image_files(&source.0, "src/d/g", "one", &mut tar)?;
            Ok(tar.finish()?)
        });
        let hex = layered(&store.data, &store.base, "layer-test", layer.unwrap()).unwrap();
        let image = Image(store::layers(&store.data, &hex).unwrap());
        assert_eq!(image.read("dst/f"), some(b"f"));
        assert_eq!(image.read("dst/d/g"), some(b"g"));
        assert_eq!(image.read("one"), some(b"g"));
        assert_eq!(image.ino("dst/h"), image.ino("dst/f"), "a hard link, one inode");
        let base = image.base();
        let inode = |path| &base.meta.inodes[image.ino(path).unwrap() as usize];
        let perm = base.meta.perm(inode("dst/f"));
        assert_eq!((perm.uid, perm.gid, perm.mode & 0o7777), (1000, 1000, 0o640));
        assert_eq!(inode("dst/f").stat.mtime, 1000 * 1_000_000_000);
        assert_eq!(base.meta.perm(inode("dst")).mode & 0o7777, 0o755, "the converter's, not src's");
        let link = base.meta.children(inode("dst")).iter().find(|e| base.meta.name(e) == b"l");
        let link = base.meta.inode(link.unwrap());
        assert_eq!(base.meta.target(link), b"f", "a symlink as it is");
        let missing = image_files(&source.0, "nowhere", "x", &mut tar::Builder::new(Vec::new()));
        assert!(missing.unwrap_err().to_string().contains("/nowhere: not found"));
    }

    /// A tar the converter refuses (a sparse file) fails its step at once,
    /// leaving neither a tar nor a layer: ours, it is never kept for later.
    #[test]
    fn a_refused_tar_fails_leaving_nothing() {
        let store = Store::new("refused");
        let files = || {
            let dirs = [blob(&store.data, ""), store::layer_path(&store.data, "")];
            let names = dirs.iter().flat_map(|d| fs::read_dir(d).unwrap());
            names.map(|e| e.unwrap().file_name()).collect::<BTreeSet<_>>()
        };
        let before = files();
        let error = store_tar(&store.data, |out| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::GNUSparse);
            h.set_size(512);
            let gnu = h.as_gnu_mut().unwrap();
            gnu.sparse[0].set_length(512);
            gnu.set_real_size(512);
            h.set_cksum();
            let mut tar = tar::Builder::new(out);
            tar.append_data(&mut h, "s", &[b'x'; 512][..])?;
            Ok(tar.finish()?)
        });
        let error = error.unwrap_err().to_string();
        assert!(error.contains("sparse"), "{error}");
        assert_eq!(files(), before, "a refused tar left a file");
    }
}
