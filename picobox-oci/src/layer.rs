//! `pbox build`'s layers, made into our format and stored: a RUN's or a
//! COPY's changes over its image, from what init's `dump --changed` writes.

use crate::builder::LayerBuilder;
use picobox_runtime::env::{Env, Source};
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

/// The layer of a run's changes, the tar init's `dump --changed` writes
/// (each entry, and a whiteout for each name gone), read as a pulled
/// layer is (`import::entries`) and stored (`store_layer`): its hex and
/// size.
fn changes(data: &Path, dump: impl Read) -> Result<(String, u64), Box<dyn Error>> {
    store_layer(data, |layer| crate::import::entries(io::BufReader::new(dump), layer))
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

/// A run's layers, tars as `dump --changed` writes them, over a base
/// image of `BASE` (what is in them, `import`'s tests).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{TAR, file, header, plain_layer, put_image, store};
    use crate::sha256;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    /// The base image's one layer.
    const BASE: [(&str, &[u8]); 2] = [("etc/passwd", b"root"), ("keep", b"keep")];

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
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.data);
        }
    }

    /// The image of manifest `base` with `layer` over it, stored: its
    /// manifest's hex.
    fn layered(data: &Path, base: &str, layer: (String, u64)) -> Result<String, Box<dyn Error>> {
        let mut image = Manifest::read(data, base)?;
        image.push(layer)?;
        Ok(image.store(data)?.0)
    }

    /// The same changes made into an image twice are one layer, one image.
    #[test]
    fn the_same_changes_once() {
        let store = Store::new("twice");
        let made = || {
            let dump = plain_layer(|t| {
                file(t, ".wh.keep", b"");
                file(t, "added", b"new");
            });
            let layer = changes(&store.data, &dump[..]).unwrap();
            layered(&store.data, &store.base, layer).unwrap()
        };
        assert_eq!(made(), made());
    }

    #[test]
    fn a_layer_s_digest_is_its_files() {
        let store = Store::new("digest");
        let dump = plain_layer(|t| file(t, "added", b"new"));
        let (hex, size) = changes(&store.data, &dump[..]).unwrap();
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
        let dump = plain_layer(|t| {
            file(t, "ok", b"ok");
            let mut later = header(tar::EntryType::Regular, 0, 0o644);
            later.set_mtime(u64::MAX >> 1);
            t.append_data(&mut later, "later", &[][..]).unwrap();
        });
        let error = changes(&store.data, &dump[..]).unwrap_err().to_string();
        assert!(error.contains("later: an mtime past 2262"), "{error}");
        assert_eq!(files(), before, "a refused layer left a file");
    }
}
