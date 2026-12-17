//! `pbox build`'s layers, made into our format and stored: a RUN's or a
//! COPY's changes over its image, from what init's `dump --changed` writes.

use crate::builder::{Kind, LayerBuilder, Node};
use picobox_abi::transfer::{DELETED, DIR, FILE, LINK, SYMLINK};
use picobox_runtime::env::{Env, Named, bytes, read_entry};
use picobox_runtime::oci::{
    blob, config_blob, edit_names, is_complete, lock_names, name, read_json,
};
use picobox_runtime::store::{self, Stored, write_aside};
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

/// A built layer's media type: ours, its blocks and then its changeset
/// (`store_layer`), not a tar, as no registry's layer is.
const LAYER_TYPE: &str = "application/vnd.picobox.layer.v1";

/// A second in ns, the format's times' unit (the dump's are seconds).
const SEC: i64 = 1_000_000_000;

/// The layer of a run's changes, the stream init's `dump --changed`
/// writes (each entry, and a whiteout for each name gone), stored
/// (`store_layer`): its hex and size.
fn changes(data: &Path, dump: impl Read) -> Result<(String, u64), Box<dyn Error>> {
    store_layer(data, |layer| {
        let mut dump = io::BufReader::new(dump);
        while let Some(Named { entry, path }) = read_entry(&mut dump)? {
            let path = path.into_os_string().into_string();
            let path = path.map_err(|p| format!("{p:?}: not UTF-8"))?;
            let kind = match entry.kind {
                DELETED => {
                    layer.whiteout(&path);
                    continue;
                }
                FILE => layer.file((&mut dump).take(entry.len))?,
                DIR => Kind::Dir { opaque: false, implied: false },
                SYMLINK => Kind::Symlink(String::from_utf8(bytes(&mut dump, entry.len)?)?),
                LINK => {
                    // The same file as the dump's earlier entry it names.
                    let first = String::from_utf8(bytes(&mut dump, entry.len)?)?;
                    let node = layer
                        .get(&first)
                        .ok_or_else(|| format!("{path}: a link to {first}, not made"))?;
                    let node = node.clone();
                    layer.insert(&path, node);
                    continue;
                }
                _ => continue, // a device or fifo: our layer has /dev's (`import::layer`)
            };
            let secs = i64::try_from(entry.mtime).ok();
            let ns = secs.and_then(|secs| secs.checked_mul(SEC));
            let mtime = ns.ok_or_else(|| format!("{path}: an mtime past 2262"))?;
            let node = Node { kind, mode: entry.mode, uid: entry.uid, gid: entry.gid, mtime };
            layer.insert(&path, node);
        }
        Ok(())
    })
}

/// What `env`'s run changed (`Env::changed`), as a layer (`changes`), then
/// the environment stopped.
pub(crate) fn changes_then_stop(data: &Path, env: &Env) -> Result<(String, u64), Box<dyn Error>> {
    let aside = store::aside(&blob(data, "dump"));
    let dumped = File::create(&aside).map_err(Box::from).and_then(|mut out| env.changed(&mut out));
    let made = dumped.and_then(|()| changes(data, File::open(&aside)?));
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
    Ok((super::hex(blocks.hash.finish()), changeset))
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
    /// converted, its metadata made, as a pull's are: its manifest's hex
    /// and its files, mapped.
    pub fn store(&mut self, data: &Path) -> Result<Stored, Box<dyn Error>> {
        let hex = self.put(data)?;
        let layers = crate::layers(data, &hex)?;
        Ok((hex, layers))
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
struct Hashing<W> {
    hash: Context,
    out: W,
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

/// Images of fixtures, a dump's stream as `dump --changed` writes it, over
/// a base image of `BASE`, read back from the store.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Mapped, TAR, file, plain_layer, put_image, store};
    use crate::sha256;
    use picobox_abi::image::ROOT;
    use picobox_abi::transfer::{END, Entry, OTHER};
    use picobox_runtime::ImageFile;
    use picobox_runtime::env;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    /// The base image's one layer.
    const BASE: [(&str, &[u8]); 6] = [
        ("etc/passwd", b"root"),
        ("etc/gone", b"x"),
        ("keep", b"keep"),
        ("tree/x", b"x"),
        ("tree/z", b"z"),
        ("hl", b"hl"),
    ];

    /// A store holding the base image.
    struct Store {
        data: PathBuf,
        base: String,
    }

    impl Store {
        fn new(test: &str) -> Store {
            let data = store(&format!("layer-{test}"));
            let layer = plain_layer(|t| BASE.iter().for_each(|(path, data)| file(t, path, data)));
            let base = put_image(&data, &[layer], TAR);
            // Converted, as a build's image is before a step runs on it.
            crate::layers(&data, &base).unwrap();
            Store { data, base }
        }

        /// The image made of `dump`, its files mapped.
        fn image(&self, dump: Dump) -> Image {
            let layer = changes(&self.data, &dump.end()[..]).unwrap();
            let hex = layered(&self.data, &self.base, layer).unwrap();
            Image(crate::layers(&self.data, &hex).unwrap())
        }
    }

    /// The image of manifest `base` with `layer` over it, stored: its
    /// manifest's hex.
    fn layered(data: &Path, base: &str, layer: (String, u64)) -> Result<String, Box<dyn Error>> {
        let mut image = Manifest::read(data, base)?;
        image.push(layer)?;
        Ok(image.store(data)?.0)
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.data);
        }
    }

    struct Image(Vec<ImageFile>);

    impl Image {
        fn base(&self) -> Mapped<'_> {
            Mapped::new(&self.0)
        }

        /// The inode at `path`, name by name: no test's path crosses a
        /// symlink.
        fn ino(&self, path: &str) -> Option<u32> {
            let mut names = path.split('/').filter(|name| !name.is_empty());
            names.try_fold(ROOT, |dir, name| self.base().child(dir, name))
        }

        /// The file at `path`'s data, if there is one.
        fn read(&self, path: &str) -> Option<Vec<u8>> {
            let base = self.base();
            Some(base.data(&base.meta.inodes[self.ino(path)? as usize]).to_vec())
        }
    }

    /// A stream as `dump --changed` writes it: each entry root's, of mtime 1000.
    struct Dump(Vec<u8>);

    impl Dump {
        fn entry(&mut self, kind: u8, path: &str, mode: u32, data: &[u8]) {
            env::put(&mut self.0, kind, mode, 1000, path.as_bytes(), data);
        }

        fn file(&mut self, path: &str, data: &[u8]) {
            self.entry(FILE, path, 0o644, data);
        }

        fn dir(&mut self, path: &str) {
            self.entry(DIR, path, 0o755, b"");
        }

        fn gone(&mut self, path: &str) {
            self.entry(DELETED, path, 0, b"");
        }

        fn end(mut self) -> Vec<u8> {
            self.0.extend([END; Entry::LEN]);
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
        let mut tar = dump();
        tar.file("added", b"new");
        let image = store.image(tar);
        assert_eq!(image.read("added"), some(b"new"));
        assert_eq!(image.read("keep"), some(b"keep"));
    }

    /// A file changed in place: the dump's, the rest the image's.
    #[test]
    fn a_changed_file() {
        let store = Store::new("changed");
        let mut tar = dump();
        tar.file("etc/passwd", b"root2");
        let image = store.image(tar);
        assert_eq!(image.read("etc/passwd"), some(b"root2"));
        assert_eq!(image.read("etc/gone"), some(b"x"));
    }

    /// A name gone is whited out, a directory with all in it.
    #[test]
    fn a_name_gone() {
        let store = Store::new("gone");
        let mut tar = dump();
        tar.gone("etc/gone");
        tar.gone("tree");
        let image = store.image(tar);
        assert_eq!(image.read("etc/gone"), None);
        assert_eq!(image.ino("tree"), None);
        assert_eq!(image.read("etc/passwd"), some(b"root"));
        assert_eq!(image.read("keep"), some(b"keep"));
    }

    /// A directory gone and made again: what the image had in it is
    /// hidden, what the dump has in it is there.
    #[test]
    fn a_directory_made_again() {
        let store = Store::new("again");
        let mut tar = dump();
        tar.gone("tree");
        tar.dir("tree");
        tar.file("tree/x", b"again");
        let image = store.image(tar);
        assert_eq!(image.read("tree/x"), some(b"again"));
        assert_eq!(image.ino("tree/z"), None);
    }

    /// What a tar's header can't hold whole reaches the layer, a name past
    /// 100 bytes and a uid past 2,097,151; a device or fifo doesn't (our
    /// layer has /dev's).
    #[test]
    fn a_long_name_and_a_large_uid() {
        let store = Store::new("kinds");
        let long = "l".repeat(120);
        let mut tar = dump();
        tar.entry(OTHER, "p", 0o644, b"");
        let (path_len, len) = (long.len() as u32, 1);
        let head =
            Entry { kind: FILE, mode: 0o600, uid: 3_000_000, gid: 7, mtime: 1000, path_len, len };
        tar.0.extend(head.bytes());
        tar.0.extend(long.as_bytes());
        tar.0.extend(b"x");
        let image = store.image(tar);
        assert_eq!(image.read(&long), some(b"x"));
        let base = image.base();
        let inode = |path: &str| &base.meta.inodes[image.ino(path).unwrap() as usize];
        let perm = base.meta.perm(inode(&long));
        assert_eq!((perm.uid, perm.gid), (3_000_000, 7));
        assert_eq!(image.ino("p"), None);
    }

    /// A hard link, a later name a link to the first: one inode in the
    /// new image.
    #[test]
    fn a_hard_link() {
        let store = Store::new("link");
        let mut tar = dump();
        tar.file("hl", b"hl");
        tar.entry(LINK, "hl2", 0o644, b"hl");
        let image = store.image(tar);
        assert_eq!(image.read("hl2"), some(b"hl"));
        assert_eq!(image.ino("hl2"), image.ino("hl"));
    }

    /// The same changes made into an image twice are one layer, one image.
    #[test]
    fn the_same_changes_once() {
        let store = Store::new("twice");
        let dump = || {
            let mut tar = dump();
            tar.gone("keep");
            tar.file("added", b"new");
            tar.end()
        };
        let made = || {
            let layer = changes(&store.data, &dump()[..]).unwrap();
            layered(&store.data, &store.base, layer).unwrap()
        };
        assert_eq!(made(), made());
    }

    #[test]
    fn a_layer_s_digest_is_its_files() {
        let store = Store::new("digest");
        let mut t = dump();
        t.file("added", b"new");
        let (hex, size) = changes(&store.data, &t.end()[..]).unwrap();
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
        let head = Entry { kind: FILE, mode: 0o644, uid: 0, gid: 0, mtime, path_len, len: 0 };
        t.0.extend(head.bytes());
        t.0.extend(b"later");
        let error = changes(&store.data, &t.end()[..]).unwrap_err().to_string();
        assert!(error.contains("later: an mtime past 2262"), "{error}");
        assert_eq!(files(), before, "a refused layer left a file");
    }
}
