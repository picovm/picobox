//! The OCI image format's side of the store as `pbox` reads it: images as
//! their registries serve them, under the data directory's oci/ (`store`
//! has the layout), named in oci/names (`resolve`), each blob by its
//! digest; an image's config, how it says to start (`config`); and the
//! names' changes and checks that `pbox gc` needs. Pulls, loads, builds and
//! the conversion of their layers are picobox-oci's.

mod config;
mod reference;

pub use config::{Config, EARLIEST, config};
pub use reference::{DOCKER_HUB, Reference, Version};

use crate::store::{aside, if_there, layer_path};
use serde_json::Value;
use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// Name manifest `hex` `name`, in place of what had that name.
pub fn name(names: &mut Vec<(String, String)>, name: &str, hex: &str) {
    names.retain(|(n, _)| n != name);
    names.push((name.into(), hex.into()));
}

/// Forget the name `reference`, if it is one, and nothing else: its files
/// stay until a `pbox gc` (a test's cleanup can't run one, as it would
/// sweep what other tests stored but haven't named yet).
pub fn forget(data: &Path, reference: &str) -> Result<(), Box<dyn Error>> {
    let reference = qualified(reference)?;
    let _lock = lock_names(data)?;
    edit_names(data, |names| names.retain(|(n, _)| *n != reference))
}

/// The names' lock, held until dropped: for each change to them, and for
/// `gc`.
pub fn lock_names(data: &Path) -> io::Result<File> {
    let lock = File::create(data.join("oci/names.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// The names, each a reference and its manifest's hex (none before the
/// first pull).
pub(crate) fn names(data: &Path) -> io::Result<Vec<(String, String)>> {
    let text = if_there(fs::read_to_string(data.join("oci/names")))?.unwrap_or_default();
    let split = |line: &str| line.split_once(' ').map(|(n, h)| (n.into(), h.into())).unwrap();
    Ok(text.lines().map(split).collect())
}

/// Change the names with `edit` (their lock held).
pub fn edit_names(
    data: &Path,
    edit: impl FnOnce(&mut Vec<(String, String)>),
) -> Result<(), Box<dyn Error>> {
    let mut names = names(data)?;
    edit(&mut names);
    write_names(data, &names)
}

/// Write `names` in place of the names (their lock held): aside and
/// renamed over them, the one file of the store that changes.
pub(crate) fn write_names(data: &Path, names: &[(String, String)]) -> Result<(), Box<dyn Error>> {
    let text: String = names.iter().map(|(name, hex)| format!("{name} {hex}\n")).collect();
    let path = data.join("oci/names");
    let tmp = aside(&path);
    fs::write(&tmp, text)?;
    Ok(fs::rename(&tmp, path)?)
}

/// The blobs (hex) manifest `hex` names, its config and layers; None if
/// the manifest isn't here.
pub(crate) fn named(data: &Path, hex: &str) -> Result<Option<Vec<String>>, Box<dyn Error>> {
    let Some(bytes) = if_there(fs::read(blob(data, hex)))? else { return Ok(None) };
    let manifest: Value = serde_json::from_slice(&bytes)?;
    Ok(Some(hexes(&manifest)?.into_iter().map(str::to_owned).collect()))
}

/// The blobs (hex) `manifest` names, its layers and config.
pub fn hexes(manifest: &Value) -> Result<Vec<&str>, Box<dyn Error>> {
    let layers = manifest["layers"].as_array().ok_or("manifest without layers")?;
    layers.iter().chain([&manifest["config"]]).map(|d| sha256_hex(digest(d)?)).collect()
}

/// A descriptor's digest, checked: a manifest is the registry's, or a
/// loaded one's (`load`), as docker wrote it.
pub fn digest(descriptor: &Value) -> Result<&str, Box<dyn Error>> {
    Ok(descriptor["digest"].as_str().ok_or("manifest without a config or a layer's digest")?)
}

/// Whether manifest `hex` and all it names are here.
pub fn is_complete(data: &Path, hex: &str) -> Result<bool, Box<dyn Error>> {
    let named = named(data, hex)?;
    Ok(named.is_some_and(|hexes| hexes.iter().all(|h| is_here(data, h))))
}

/// Whether `hex` is here: a blob as pulled, or a layer as we converted it.
pub fn is_here(data: &Path, hex: &str) -> bool {
    blob(data, hex).exists() || layer_path(data, hex).exists()
}

/// The hex of a sha256 digest (`sha256:<hex>`), which names its blob.
pub fn sha256_hex(digest: &str) -> Result<&str, Box<dyn Error>> {
    let hex = digest.strip_prefix("sha256:").filter(|h| {
        h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    hex.ok_or_else(|| format!("not a sha256 digest: {digest}").into())
}

/// `reference` in full (`docker.io/library/busybox:musl`), as the names have it.
pub fn qualified(reference: &str) -> Result<String, Box<dyn Error>> {
    Ok(Reference::parse(reference)?.qualified())
}

/// Where the blob of sha256 digest `hex` is kept.
pub fn blob(data: &Path, hex: &str) -> PathBuf {
    data.join("oci/blobs/sha256").join(hex)
}

/// The manifest digest of `reference`, if pulled: its line found in the
/// names' text, faster than parsing every line (`names`).
pub fn resolve(data: &Path, reference: &str) -> Result<Option<String>, Box<dyn Error>> {
    let name = Reference::parse(reference)?.qualified();
    let text = if_there(fs::read_to_string(data.join("oci/names")))?.unwrap_or_default();
    let hex = text.lines().find_map(|line| line.strip_prefix(name.as_str())?.strip_prefix(' '));
    Ok(hex.map(str::to_owned))
}

/// Blob `hex` (a manifest or a config) as JSON.
pub fn read_json(data: &Path, hex: &str) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&fs::read(blob(data, hex))?)?)
}

/// The config blob `manifest` names, as JSON.
pub fn config_blob<T: serde::de::DeserializeOwned>(
    data: &Path,
    manifest: &Value,
) -> Result<T, Box<dyn Error>> {
    let hex = sha256_hex(digest(&manifest["config"])?)?;
    Ok(serde_json::from_slice(&fs::read(blob(data, hex))?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process, thread};

    /// `resolve` finds a name's own line, not one whose name it begins.
    #[test]
    fn resolve_finds_the_whole_name() {
        let data = std::env::temp_dir().join(format!("pbox-resolve-{}", process::id()));
        fs::create_dir_all(data.join("oci")).unwrap();
        let latest = "docker.io/library/busybox:latest";
        let names = [(format!("{latest}2"), "b".into()), (latest.into(), "a".into())];
        write_names(&data, &names).unwrap();
        assert_eq!(resolve(&data, "busybox").unwrap().as_deref(), Some("a"));
        assert_eq!(resolve(&data, "busybox:latest2").unwrap().as_deref(), Some("b"));
        assert_eq!(resolve(&data, "busybox:musl").unwrap(), None);
        fs::remove_dir_all(&data).unwrap();
    }

    /// Pulls at once each name their image, and none is lost
    /// (it is changed under a lock).
    #[test]
    fn names_at_once_all_land() {
        let data = std::env::temp_dir().join(format!("pbox-index-{}", process::id()));
        fs::create_dir_all(data.join("oci")).unwrap();
        let hex = |i: usize| format!("{i:064x}");
        thread::scope(|s| {
            for i in 0..32 {
                let data = &data;
                s.spawn(move || {
                    let name_it = |m: &mut Vec<(String, String)>| {
                        name(m, &qualified(&format!("busybox:{i}")).unwrap(), &hex(i));
                    };
                    let _lock = lock_names(data).unwrap();
                    edit_names(data, name_it).unwrap();
                });
            }
        });
        for i in 0..32 {
            assert_eq!(
                resolve(&data, &format!("busybox:{i}")).unwrap(),
                Some(hex(i)),
                "busybox:{i}"
            );
        }
        fs::remove_dir_all(&data).unwrap();
    }

    /// Among many images of one repository, each name finds its own digest: not
    /// one whose name begins with it, nor one it was named before.
    #[test]
    fn a_name_among_many_finds_its_own() {
        let data = std::env::temp_dir().join(format!("pbox-many-{}", process::id()));
        fs::create_dir_all(data.join("oci")).unwrap();
        let hex = |i: usize| format!("{i:064x}");
        let n = 2500;
        edit_names(&data, |m| {
            for i in 0..n {
                name(m, &qualified(&format!("sweb.eval:{i}")).unwrap(), &hex(i));
            }
            name(m, &qualified("sweb.eval:7").unwrap(), &hex(n));
        })
        .unwrap();
        for i in [0, 1, 7, 10, 70, 1234, n - 1] {
            let found = resolve(&data, &format!("sweb.eval:{i}")).unwrap();
            assert_eq!(found, Some(hex(if i == 7 { n } else { i })), "sweb.eval:{i}");
        }
        assert_eq!(resolve(&data, &format!("sweb.eval:{n}")).unwrap(), None);
        assert_eq!(resolve(&data, "sweb.eval").unwrap(), None);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn digests() {
        let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_hex(&format!("sha256:{hex}")).unwrap(), hex);
        assert!(sha256_hex(&format!("sha512:{hex}")).is_err());
        assert!(sha256_hex(&format!("sha256:{}", hex.to_uppercase())).is_err());
        assert!(sha256_hex(&format!("sha256:{}", &hex[1..])).is_err());
    }
}
