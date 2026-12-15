//! `pbox build`'s layers, made into our format and stored: a RUN's
//! changes over its image, from what init's `dump --changed /` writes (the
//! file stream of every entry without NODUMP, and on stderr each changed
//! directory's names, `listings`), and a COPY's files.

use crate::builder::{Kind, LayerBuilder, Node};
use picobox_abi::init::{DIR, FILE, LINK, SYMLINK};
use picobox_abi::{HUGE_PAGE_SIZE, PAGE_SIZE};
use picobox_image::{Inode, Meta, ROOT, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use picobox_runtime::ImageFile;
use picobox_runtime::env::{Entry, Env, bytes, read_entry};
use picobox_runtime::oci::{
    blob, config_blob, edit_names, is_complete, lock_names, name, read_json,
};
use picobox_runtime::store::{self, write_aside};
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// A built layer's media type: ours, its blocks and then its changeset
/// (`store_layer`), not a tar, as no registry's layer is.
pub(crate) const LAYER_TYPE: &str = "application/vnd.picobox.layer.v1";

/// A second in ns, the format's times' unit (the dump's are seconds).
const SEC: i64 = 1_000_000_000;

/// A name in a changed directory, as `dump --changed` lists it.
#[derive(Clone)]
struct Named {
    name: String,
    ino: u32,
    /// NODUMP: the image's inode, unchanged (maybe renamed or moved).
    nodump: bool,
}

/// The changed directories (as layer paths, the root `""`) and each one's
/// names, from `dump --changed`'s stderr: NUL-ended records, a directory's
/// path (from `/`) and then one per name in it, `<ino> <d|-> <name>`, `d`
/// for NODUMP.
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

/// The image a run started from (`crate::layers`'s: its layers' blocks, ours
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
        let mut off = inode.off as usize * PAGE_SIZE as usize;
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

/// Makes the layer: the image's inodes a rename or move put at a new
/// path, and the whiteouts of the image's names gone.
struct Changes<'a, W: Write> {
    base: Base<'a>,
    changed: BTreeMap<String, Vec<Named>>,
    layer: &'a mut LayerBuilder<W>,
    /// The image's files copied so far, by inode, each as first made: a
    /// hard link's other names are its node again.
    copied: HashMap<u32, Node>,
    /// The directories left to walk (`directory`'s arguments).
    todo: Vec<(String, u32, Option<u32>)>,
}

impl<W: Write> Changes<'_, W> {
    /// Directory `path` of the run's tree, its inode `ino` (read only if it
    /// isn't listed, so the image's), and the image's inode at `path`,
    /// `below`, if a directory: the image's names it no longer has are
    /// whited out, and an image inode moved here is copied from the image
    /// (NODUMP keeps, so the dump has none of it), a directory with what is
    /// in it (`todo`).
    fn directory(&mut self, path: &str, ino: u32, below: Option<u32>) -> io::Result<()> {
        let names: Vec<Named> = if let Some(names) = self.changed.get(path) {
            names.clone()
        } else {
            let meta = &self.base.meta;
            let children = meta.children(&meta.inodes[ino as usize]);
            let name = |e| String::from_utf8_lossy(meta.name(e)).into_owned();
            children.iter().map(|e| Named { name: name(e), ino: e.ino(), nodump: true }).collect()
        };
        if let Some(below) = below {
            let meta = &self.base.meta;
            let now: BTreeSet<&str> = names.iter().map(|n| n.name.as_str()).collect();
            for e in meta.children(&meta.inodes[below as usize]) {
                let name = String::from_utf8_lossy(meta.name(e));
                if !now.contains(&*name) {
                    self.layer.whiteout(&join(path, &name));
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
                entry(&self.base, &mut self.copied, self.layer, &at, ino)?;
            }
            // A changed directory's names are listed; an image directory
            // moved is copied whole; one in place is walked only to the
            // changed directories under it.
            let image_dir = nodump && self.base.is_dir(ino);
            let walk_image = image_dir && (moved || self.has_changed_below(&at));
            if self.changed.contains_key(&at) || walk_image {
                self.todo.push((at, ino, below));
            }
        }
        Ok(())
    }

    /// Whether a changed directory is under `path`.
    fn has_changed_below(&self, path: &str) -> bool {
        let prefix = format!("{path}/");
        let first = self.changed.range(prefix.clone()..).next();
        first.is_some_and(|(p, _)| p.starts_with(&prefix))
    }
}

/// The image's inode `ino` at `path`, into `layer`: a file (its data from
/// the image's blocks, or the node `copied` says it was made as first, a
/// hard link), a symlink, or a directory (what is in it follows). It keeps
/// the inode's owner, mode and time.
fn entry(
    base: &Base,
    copied: &mut HashMap<u32, Node>,
    layer: &mut LayerBuilder<impl Write>,
    path: &str,
    ino: u32,
) -> io::Result<()> {
    let meta = &base.meta;
    let inode = &meta.inodes[ino as usize];
    let perm = meta.perm(inode);
    let mode = perm.mode & 0o7777;
    let node = |kind| Node { kind, mode, uid: perm.uid, gid: perm.gid, mtime: inode.stat.mtime };
    let node = match perm.mode & S_IFMT {
        S_IFREG => {
            if let Some(first) = copied.get(&ino) {
                first.clone()
            } else {
                let file = node(layer.file(base.data(inode))?);
                copied.insert(ino, file.clone());
                file
            }
        }
        S_IFLNK => node(Kind::Symlink(String::from_utf8_lossy(meta.target(inode)).into_owned())),
        S_IFDIR => node(Kind::Dir { opaque: false, implied: false }),
        _ => return Ok(()), // devices: our layer's alone, under /dev, which dump skips
    };
    layer.insert(path, node);
    Ok(())
}

/// Into `layer`, the files of `image` (`crate::layers`'s) at `path` (a
/// layer path, its symlinks followed) as `name` (`pbox build`'s COPY
/// --from): a directory as what is in it, not itself (as `host_files`),
/// each entry as `entry` makes it, a hard link within the subtree a link.
pub(crate) fn image_files(
    image: &[ImageFile],
    path: &str,
    name: &str,
    layer: &mut LayerBuilder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    let (meta, blocks) = image.split_last().unwrap();
    let base = Base { meta: Meta::new(meta), blocks };
    let ino = base.meta.walk(ROOT, path.as_bytes()).ok_or(format!("/{path}: not found"))?;
    let mut copied = HashMap::new();
    // A worklist, as `layer`'s: each inode, its name, and whether it is
    // `path` itself.
    let mut todo = vec![(ino, name.to_owned(), true)];
    while let Some((ino, name, top)) = todo.pop() {
        let dir = base.is_dir(ino);
        if !(top && dir) {
            entry(&base, &mut copied, layer, &name, ino)?;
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

/// `path`'s child `name`, as a layer's path.
pub(crate) fn join(path: &str, name: &str) -> String {
    if path.is_empty() { name.to_owned() } else { format!("{path}/{name}") }
}

/// Into `layer`, the host's file or directory `path` (followed, if a
/// symlink) as `name` (`pbox build`'s COPY), a directory as what is in it,
/// not itself. Entries are root's, of their file's mode and time (or
/// `mtime`, in ns, if given), by name; symlinks under a directory stay
/// symlinks; sockets, fifos and devices are left out.
pub(crate) fn host_files(
    path: &Path,
    name: &str,
    mtime: Option<i64>,
    layer: &mut LayerBuilder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    // A worklist, as `layer`'s: each host path, its metadata, its name, and
    // whether it is `path` itself.
    let mut todo = vec![(path.to_owned(), fs::metadata(path)?, name.to_owned(), true)];
    while let Some((path, meta, name, top)) = todo.pop() {
        let mtime = mtime.unwrap_or(meta.mtime() * SEC + meta.mtime_nsec());
        let node = |kind| Node { kind, mode: meta.mode() & 0o7777, uid: 0, gid: 0, mtime };
        if meta.is_dir() {
            if !top {
                layer.insert(&name, node(Kind::Dir { opaque: false, implied: false }));
            }
            let children = fs::read_dir(&path)?.map(|e| Ok(e?.file_name()));
            let mut children = children.collect::<io::Result<Vec<_>>>()?;
            children.sort();
            for child in children.into_iter().rev() {
                let at = path.join(&child);
                let child = child.into_string().map_err(|c| format!("{c:?}: a name not UTF-8"))?;
                let meta = fs::symlink_metadata(&at)?;
                todo.push((at, meta, join(&name, &child), false));
            }
        } else if meta.is_symlink() {
            let target = fs::read_link(&path)?.into_os_string().into_string();
            let target = target.map_err(|_| format!("{}: a link not UTF-8", path.display()))?;
            layer.insert(&name, node(Kind::Symlink(target)));
        } else if meta.is_file() {
            let file = layer.file(File::open(&path)?)?;
            layer.insert(&name, node(file));
        }
    }
    Ok(())
}

/// Make into `layer` the changes of a run over `image`: from the image,
/// what a rename or move put elsewhere and the whiteouts of what is gone
/// (`Changes::directory`); then `dump`'s entries, so a file changed in a
/// moved directory is the dump's.
pub(crate) fn run_changes(
    image: &[ImageFile],
    dump: impl Read,
    listing: &[u8],
    layer: &mut LayerBuilder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    let (meta, blocks) = image.split_last().unwrap();
    let base = Base { meta: Meta::new(meta), blocks };
    let changed = listings(listing)?;
    let todo = vec![(String::new(), ROOT, Some(ROOT))];
    let mut w = Changes { base, changed, layer, copied: HashMap::new(), todo };
    // A worklist, not recursion: the guest makes the tree's depth.
    while let Some((path, ino, below)) = w.todo.pop() {
        w.directory(&path, ino, below)?;
    }
    let mut dump = io::BufReader::new(dump);
    while let Some(Entry { head, path }) = read_entry(&mut dump)? {
        let path = path.into_os_string().into_string();
        let path = path.map_err(|p| format!("{p:?}: not UTF-8"))?;
        let kind = match head.kind {
            FILE => w.layer.file((&mut dump).take(head.len))?,
            DIR => Kind::Dir { opaque: false, implied: false },
            SYMLINK => Kind::Symlink(String::from_utf8(bytes(&mut dump, head.len)?)?),
            LINK => {
                // The same file as the dump's earlier entry it names.
                let first = String::from_utf8(bytes(&mut dump, head.len)?)?;
                let node = w
                    .layer
                    .get(&first)
                    .ok_or_else(|| format!("{path}: a link to {first}, not made"))?;
                let node = node.clone();
                w.layer.insert(&path, node);
                continue;
            }
            _ => continue, // a device or fifo: our layer has /dev's (`import::layer`)
        };
        let secs = i64::try_from(head.mtime).ok();
        let ns = secs.and_then(|secs| secs.checked_mul(SEC));
        let mtime = ns.ok_or_else(|| format!("{path}: an mtime past 2262"))?;
        let node = Node { kind, mode: head.mode, uid: head.uid, gid: head.gid, mtime };
        w.layer.insert(&path, node);
    }
    Ok(())
}

/// The layer of a run's changes over manifest `base` (`run_changes`), stored
/// (`store_layer`): its hex and size.
pub fn changes(
    data: &Path,
    base: &str,
    dump: impl Read,
    listing: &[u8],
) -> Result<(String, u64), Box<dyn Error>> {
    let image = crate::layers(data, base)?;
    store_layer(data, |layer| run_changes(&image, dump, listing, layer))
}

/// What `env`'s run changed (`Env::changed`), as a layer over manifest
/// `base` (`changes`), then the environment stopped.
pub(crate) fn changes_then_stop(
    data: &Path,
    env: &Env,
    base: &str,
) -> Result<(String, u64), Box<dyn Error>> {
    let aside = store::aside(&blob(data, "dump"));
    let dumped = File::create(&aside).map_err(Box::from).and_then(|mut out| env.changed(&mut out));
    let made = dumped.and_then(|listing| changes(data, base, File::open(&aside)?, &listing));
    let _ = fs::remove_file(&aside);
    let stopped = env.stop();
    let made = made?;
    stopped?;
    Ok(made)
}

/// The layer `fill` makes, its blocks written to `out`: its digest (the
/// sha256 of its blocks and then its changeset's JSON, as `store_layer`
/// stores them) and that JSON.
pub(crate) fn make_layer(
    out: impl Write,
    fill: impl FnOnce(&mut LayerBuilder<&mut dyn Write>) -> Result<(), Box<dyn Error>>,
) -> Result<(String, Vec<u8>), Box<dyn Error>> {
    let mut blocks = Hashing { hash: Context::new(&SHA256), out };
    let mut layer = LayerBuilder::new(&mut blocks as &mut dyn Write)?;
    fill(&mut layer)?;
    let changeset = serde_json::to_vec(&layer.finish()?)?;
    blocks.hash.update(&changeset);
    Ok((blocks.hex(), changeset))
}

/// The layer `fill` makes (`make_layer`) stored by its digest, so the same
/// layer stored twice is one: its hex and size (its blocks' and
/// changeset's bytes). A `fill` that fails leaves no file.
pub(crate) fn store_layer(
    data: &Path,
    fill: impl FnOnce(&mut LayerBuilder<&mut dyn Write>) -> Result<(), Box<dyn Error>>,
) -> Result<(String, u64), Box<dyn Error>> {
    let aside = store::aside(&store::layer_path(data, "new"));
    let stored = File::create(&aside).map_err(Box::from).and_then(|f| {
        let (hex, changeset) = make_layer(BufWriter::new(f), fill)?;
        let blocks = store::layer_path(data, &hex);
        write_aside(&store::changeset(&blocks), |f| Ok(f.write_all(&changeset)?))?;
        let size = fs::metadata(&aside)?.len() + changeset.len() as u64;
        store::install(&aside, &blocks)?;
        Ok((hex, size))
    });
    let _ = fs::remove_file(&aside); // left only by a failure: `install` moves it
    stored
}

/// An image as its manifest and config, read from the store and changed
/// (`pbox build`'s layers and config) before it is
/// stored as a new one.
pub(crate) struct Manifest {
    pub manifest: Value,
    pub config: Value,
}

impl Manifest {
    /// The image of manifest `hex`.
    pub fn read(data: &Path, hex: &str) -> Result<Manifest, Box<dyn Error>> {
        let manifest = read_json(data, hex)?;
        let config = config_blob(data, &manifest)?;
        Ok(Manifest { manifest, config })
    }

    /// One layer more, ours as `store_layer` gives it (its hex and size),
    /// its digest added to the config's `diff_ids` too.
    pub fn push(&mut self, (hex, size): (String, u64)) -> Result<(), Box<dyn Error>> {
        let digest = format!("sha256:{hex}");
        let diff_ids = self.config["rootfs"]["diff_ids"].as_array_mut();
        diff_ids.ok_or("a config without diff_ids")?.push(digest.clone().into());
        let layers = self.manifest["layers"].as_array_mut().ok_or("manifest without layers")?;
        layers.push(json!({ "mediaType": LAYER_TYPE, "digest": digest, "size": size }));
        Ok(())
    }

    /// Stored, its config and then its manifest, each by its digest, and
    /// converted, its metadata made, as a pull's are: its manifest's hex.
    pub fn store(&mut self, data: &Path) -> Result<String, Box<dyn Error>> {
        let hex = self.put(data)?;
        crate::layers(data, &hex)?;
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
    if !is_complete(data, hex)? {
        return Err(format!("{reference}: a blob of its image is gone: run it again").into());
    }
    edit_names(data, |names| name(names, reference, hex))
}

/// `value` stored as a blob, by its digest.
fn stored(data: &Path, value: &Value) -> Result<(), Box<dyn Error>> {
    let bytes = serde_json::to_vec(value)?;
    write_aside(&blob(data, &super::sha256(&bytes)), |f| Ok(f.write_all(&bytes)?))
}

/// A writer that hashes what it is given, sha256, and passes it on to `out`.
pub(crate) struct Hashing<W = io::Sink> {
    hash: Context,
    out: W,
}

impl Hashing {
    pub fn new() -> Hashing {
        Hashing { hash: Context::new(&SHA256), out: io::sink() }
    }
}

impl<W> Hashing<W> {
    /// The hex of what it was given.
    pub fn hex(self) -> String {
        super::hex(self.hash.finish())
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.out.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Images of fixtures, a dump's stream and listing as `dump --changed /`
/// writes them, over a base image of `BASE`, read back from the store.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha256;
    use picobox_abi::init::{END, ENTRY, Head, OTHER};
    use picobox_runtime::env;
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
                "layers": [{ "mediaType": "application/vnd.oci.image.layer.v1.tar",
                    "digest": format!("sha256:{layer}") }],
            });
            let base = put(&data, &serde_json::to_vec(&manifest).unwrap());
            let image = crate::layers(&data, &base).unwrap();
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
            let hex = layered(&self.data, &self.base, layer).unwrap();
            Image(crate::layers(&self.data, &hex).unwrap())
        }
    }

    /// The image of manifest `base` with `layer` over it, stored: its
    /// manifest's hex.
    fn layered(data: &Path, base: &str, layer: (String, u64)) -> Result<String, Box<dyn Error>> {
        let mut image = Manifest::read(data, base)?;
        image.push(layer)?;
        image.store(data)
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
            env::put(&mut self.0, kind, mode, 1000, path, data);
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
            layered(&store.data, &store.base, layer).unwrap()
        };
        assert_eq!(made(), made());
    }

    /// A subtree of an image written as another's layer (`image_files`):
    /// a directory's contents under the new name, each entry's owner, mode
    /// and time the image's, a hard link within it one inode, the top
    /// directory not written; a file as the name itself.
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
        let layer = store_layer(&store.data, |layer| {
            image_files(&source.0, "src", "dst", layer)?;
            image_files(&source.0, "src/d/g", "one", layer)
        });
        let hex = layered(&store.data, &store.base, layer.unwrap()).unwrap();
        let image = Image(crate::layers(&store.data, &hex).unwrap());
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
        let missing = make_layer(io::sink(), |layer| image_files(&source.0, "nowhere", "x", layer));
        assert!(missing.unwrap_err().to_string().contains("/nowhere: not found"));
    }

    /// The host's files as a COPY's layer (`host_files`): each root's, of
    /// its mode and its time to the ns (or `mtime`'s), a symlink kept.
    #[test]
    fn a_host_s_files_copied() {
        let store = Store::new("host-files");
        let dir = store.data.join("context");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("x"), b"x").unwrap();
        fs::set_permissions(dir.join("x"), std::os::unix::fs::PermissionsExt::from_mode(0o751))
            .unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::new(1000, 123_456_789);
        File::options().write(true).open(dir.join("x")).unwrap().set_modified(time).unwrap();
        std::os::unix::fs::symlink("x", dir.join("l")).unwrap();
        let copied = |mtime| {
            let layer = store_layer(&store.data, |layer| host_files(&dir, "c", mtime, layer));
            let hex = layered(&store.data, &store.base, layer.unwrap()).unwrap();
            Image(crate::layers(&store.data, &hex).unwrap())
        };
        let image = copied(None);
        let base = image.base();
        let inode = |path| &base.meta.inodes[image.ino(path).unwrap() as usize];
        let perm = base.meta.perm(inode("c/x"));
        assert_eq!((perm.uid, perm.gid, perm.mode & 0o7777), (0, 0, 0o751));
        assert_eq!(inode("c/x").stat.mtime, 1000 * SEC + 123_456_789);
        let link = base.meta.children(inode("c")).iter().find(|e| base.meta.name(e) == b"l");
        assert_eq!(base.meta.target(base.meta.inode(link.unwrap())), b"x", "a symlink kept");
        let image = copied(Some(0));
        let base = image.base();
        assert_eq!(base.meta.inodes[image.ino("c/x").unwrap() as usize].stat.mtime, 0);
    }

    /// A stored layer's digest is the sha256 of its blocks and then its
    /// changeset, as stored; its size, theirs.
    #[test]
    fn a_layer_s_digest_is_its_files() {
        let store = Store::new("digest");
        let mut t = dump();
        t.file("added", b"new");
        let (hex, size) = changes(&store.data, &store.base, &t.end()[..], &[]).unwrap();
        let blocks = store::layer_path(&store.data, &hex);
        let mut both = fs::read(&blocks).unwrap();
        both.extend(fs::read(store::changeset(&blocks)).unwrap());
        assert_eq!((sha256(&both), both.len() as u64), (hex, size));
    }

    /// A run's layer that can't be made (an mtime past 2262) fails its
    /// step at once, leaving no file.
    #[test]
    fn a_refused_layer_fails_leaving_nothing() {
        let store = Store::new("refused");
        let files = || {
            let dirs = [blob(&store.data, ""), store::layer_path(&store.data, "")];
            let names = dirs.iter().flat_map(|d| fs::read_dir(d).unwrap());
            names.map(|e| e.unwrap().file_name()).collect::<BTreeSet<_>>()
        };
        let before = files();
        let mut t = dump();
        t.file("ok", b"ok");
        let (mtime, path_len) = (u64::MAX, 5);
        let head = Head { kind: FILE, mode: 0o644, uid: 0, gid: 0, mtime, path_len, len: 0 };
        t.0.extend(head.bytes());
        t.0.extend(b"later");
        let error = changes(&store.data, &store.base, &t.end()[..], &[]).unwrap_err().to_string();
        assert!(error.contains("later: an mtime past 2262"), "{error}");
        assert_eq!(files(), before, "a refused layer left a file");
    }
}
