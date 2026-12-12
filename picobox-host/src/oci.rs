//! The OCI image format's side of the store: images as their registries
//! serve them, under the data directory's oci/ (`store` has the layout),
//! written by a pull (`registry`) or a `docker save` (`load`); the
//! conversion of a layer to our format (`import`); an image built from a
//! Dockerfile (`dockerfile`); and an image's config,
//! how it says to start (`config`).

mod config;
pub mod dockerfile;
pub(crate) mod import;
mod layer;
mod registry;

pub use config::{Config, EARLIEST, config};
pub(crate) use layer::{
    Hashing, Manifest, changes, host_files, image_files, join, name_stored, store_tar,
};
pub use picobox_init::DEFAULT_PATH;

use crate::store::{aside, convert, create_aside, if_there, install, layer_path};
use registry::{Reference, Version, fetch};
use ring::digest::SHA256;
use serde_json::Value;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Fetch `reference` (e.g. `busybox:musl`, or pinned: `busybox@sha256:...`)
/// for linux/amd64, and return its manifest digest.
pub fn pull(data: &Path, reference: &str) -> Result<String, Box<dyn Error>> {
    let reference = Reference::parse(reference)?;
    eprintln!("pbox: pulling {}", reference.qualified());
    fs::create_dir_all(data.join("oci/blobs/sha256"))?;
    loop {
        let hex = fetch(data, &reference)?;
        // A gc at once may have taken a layer the fetch
        // found here: then it fetches again.
        let _lock = lock_names(data)?;
        if is_complete(data, &hex)? {
            edit_names(data, |manifests| name(manifests, &reference.qualified(), &hex))?;
            return Ok(hex);
        }
    }
}

/// Name manifest `hex` `name`, in place of what had that name.
fn name(names: &mut Vec<(String, String)>, name: &str, hex: &str) {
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
pub(crate) fn lock_names(data: &Path) -> io::Result<File> {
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
fn edit_names(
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

/// `pbox load`: the image `docker save` writes to `save` (an OCI layout
/// as a tar, its one manifest the image's, or an index of it and buildx's
/// attestation: `amd64`), its blobs that aren't here stored as they come
/// (`store_blob`), each checked against its digest (a stream cut short
/// ends in a short entry, not an error), and its manifest named
/// `reference`, as a pull names it (a reference with a digest must be what
/// index.json names), once all it names is here (a `gc` at once may have
/// taken a blob: then it fails, to be loaded again).
pub fn load(data: &Path, save: impl Read, reference: &str) -> Result<(), Box<dyn Error>> {
    let parsed = Reference::parse(reference)?;
    let reference = parsed.qualified();
    fs::create_dir_all(data.join("oci/blobs/sha256"))?;
    let mut index = None;
    for entry in tar::Archive::new(save).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_str().ok_or("non-UTF-8 path")?.to_owned();
        if path == "index.json" {
            index = Some(serde_json::from_reader::<_, Value>(&mut entry)?);
        } else if let Some(name) = path.strip_prefix("blobs/sha256/")
            && entry.header().entry_type().is_file()
        {
            let digest = format!("sha256:{name}");
            let hex = sha256_hex(&digest)?;
            if !is_here(data, hex) {
                store_blob(data, hex, &mut entry, "docker save wrote")?;
            }
        }
    }
    let index = index.ok_or("no index.json: not what docker save writes")?;
    let digest = index["manifests"][0]["digest"].as_str().ok_or("a manifest without a digest")?;
    let hex = sha256_hex(digest)?;
    if let Version::Digest(pinned) = &parsed.version
        && pinned != hex
    {
        return Err(format!("{reference}: what was loaded is {digest}").into());
    }
    let _lock = lock_names(data)?;
    let gone = format!("{reference}: a blob it names is gone: load it again");
    let Some(saved) = if_there(fs::read(blob(data, hex)))? else { return Err(gone.into()) };
    let saved: Value = serde_json::from_slice(&saved)?;
    let hex = match amd64(&saved)? {
        Some(image) => sha256_hex(image)?,
        None => hex,
    };
    if !is_complete(data, hex)? {
        return Err(gone.into());
    }
    edit_names(data, |manifests| name(manifests, &reference, hex))
}

/// The linux/amd64 manifest's digest if `manifest` is an index: a
/// registry's of platforms, or what `docker save` writes without
/// `--platform` of an image buildx built (beside it an attestation, of
/// platform unknown/unknown, which docker's own load skips by platform).
pub(crate) fn amd64(manifest: &Value) -> Result<Option<&str>, Box<dyn Error>> {
    let Some(platforms) = manifest["manifests"].as_array() else { return Ok(None) };
    let amd64 = platforms
        .iter()
        .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == "amd64");
    Ok(Some(amd64.and_then(|m| m["digest"].as_str()).ok_or("no linux/amd64 image")?))
}

/// Blob `hex` into the store from `body`, if it is what its digest says
/// (else an error: `from` other bytes). One that looks like a layer (gzip,
/// or a tar: its media type may come after it) is converted as it is read,
/// its blob kept only if the converter refuses it; anything else is kept
/// as a blob, a layer to convert at its first run.
pub(crate) fn store_blob(
    data: &Path,
    hex: &str,
    mut body: impl Read,
    from: &str,
) -> Result<(), Box<dyn Error>> {
    let mut head = Vec::new();
    (&mut body).take(512).read_to_end(&mut head)?;
    let gzip = head.starts_with(&[0x1f, 0x8b]);
    let tar = head.get(257..262) == Some(b"ustar");
    let whole = io::Cursor::new(head).chain(body);
    let blocks = layer_path(data, hex);
    fs::create_dir_all(blocks.parent().unwrap())?;
    // The blob is written aside as it is read, and put in place
    // unless it is a layer converted.
    let (raw, file) = create_aside(&blob(data, hex))?;
    // Its lock held until it is installed or removed, though `read` goes first.
    let _locked = file.try_clone()?;
    let mut read = Tee { body: whole, hash: layer::Hashing::new(), raw: file };
    let keep = if gzip || tar {
        // Set once the whole blob is read and is its digest's: an error
        // after it (the converter's, or a write of our layer) keeps the blob.
        let mut digest_checked = false;
        let conversion = convert(&blocks, |f| {
            let changeset = import::layer_from(&mut read, gzip, f);
            read.rest_checked(hex, from)?;
            digest_checked = true;
            changeset
        });
        match conversion {
            Ok(()) => Ok(false),
            Err(refused) if digest_checked => {
                eprintln!("pbox: a layer kept as it came, to convert at its first run: {refused}");
                Ok(true)
            }
            Err(e) => Err(e),
        }
    } else {
        read.rest_checked(hex, from).map(|()| true)
    };
    match keep {
        Ok(true) => Ok(install(&raw, &blob(data, hex))?),
        not_kept => {
            let removed = fs::remove_file(&raw);
            not_kept?;
            Ok(removed?)
        }
    }
}

/// What a blob's reader reads, hashed and written to `raw` as it passes.
struct Tee<R> {
    body: R,
    hash: layer::Hashing,
    raw: File,
}

impl<R: Read> Tee<R> {
    /// Read what is left (all of it, or what a converter left unread: tar's
    /// end blocks, gzip's trailer), and check the whole is blob `hex`.
    fn rest_checked(mut self, hex: &str, from: &str) -> Result<(), Box<dyn Error>> {
        io::copy(&mut self, &mut io::sink())?;
        if self.hash.hex() != hex {
            return Err(format!("sha256:{hex}: {from} other bytes").into());
        }
        Ok(())
    }
}

impl<R: Read> Read for Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.body.read(buf)?;
        self.hash.write_all(&buf[..n])?;
        self.raw.write_all(&buf[..n])?;
        Ok(n)
    }
}

/// The blobs (hex) manifest `hex` names, its config and layers; None if
/// the manifest isn't here.
pub(crate) fn named(data: &Path, hex: &str) -> Result<Option<Vec<String>>, Box<dyn Error>> {
    let Some(bytes) = if_there(fs::read(blob(data, hex)))? else { return Ok(None) };
    let manifest: Value = serde_json::from_slice(&bytes)?;
    Ok(Some(hexes(&manifest)?.into_iter().map(str::to_owned).collect()))
}

/// The blobs (hex) `manifest` names, its layers and config.
pub(crate) fn hexes(manifest: &Value) -> Result<Vec<&str>, Box<dyn Error>> {
    let layers = manifest["layers"].as_array().ok_or("manifest without layers")?;
    layers.iter().chain([&manifest["config"]]).map(|d| sha256_hex(digest(d)?)).collect()
}

/// A descriptor's digest, checked: a manifest is the registry's, or a
/// loaded one's (`load`), as docker wrote it.
pub(crate) fn digest(descriptor: &Value) -> Result<&str, Box<dyn Error>> {
    Ok(descriptor["digest"].as_str().ok_or("manifest without a config or a layer's digest")?)
}

/// Whether manifest `hex` and all it names are here.
pub(crate) fn is_complete(data: &Path, hex: &str) -> Result<bool, Box<dyn Error>> {
    let named = named(data, hex)?;
    Ok(named.is_some_and(|hexes| hexes.iter().all(|h| is_here(data, h))))
}

/// Whether blob `hex` is here: as pulled, or, a layer, as we converted it.
pub(crate) fn is_here(data: &Path, hex: &str) -> bool {
    blob(data, hex).exists() || layer_path(data, hex).exists()
}

/// The hex of the sha256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&SHA256, bytes))
}

pub(crate) fn hex(digest: ring::digest::Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The hex of a sha256 digest (`sha256:<hex>`), which names its blob.
pub(crate) fn sha256_hex(digest: &str) -> Result<&str, Box<dyn Error>> {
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

    /// What `docker save` writes: an OCI layout as a tar, `files` its
    /// blobs (each its bytes, at `blobs/sha256/<its digest>`) and its index
    /// naming the last of them, the manifest.
    fn docker_save(files: &[&[u8]]) -> Vec<u8> {
        let manifest = files.last().unwrap();
        let descriptor = serde_json::json!({
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": format!("sha256:{}", sha256(manifest)),
            "size": manifest.len(),
        });
        let index = serde_json::json!({"manifests": [descriptor]}).to_string();
        let blobs = files.iter().map(|bytes| (format!("blobs/sha256/{}", sha256(bytes)), *bytes));
        let mut save = tar::Builder::new(Vec::new());
        for (path, bytes) in blobs.chain([("index.json".into(), index.as_bytes())]) {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            save.append_data(&mut header, path, bytes).unwrap();
        }
        save.into_inner().unwrap()
    }

    /// A loaded image's manifest is checked as a pull checks one: one
    /// without layers or a config (here `{}`) fails the load with a
    /// message, and names nothing.
    #[test]
    fn a_bad_manifest_fails_the_load() {
        let data = std::env::temp_dir().join(format!("pbox-bad-manifest-{}", process::id()));
        let loaded = load(&data, &docker_save(&[b"{}"])[..], "localhost/bad");
        let why = loaded.unwrap_err().to_string();
        assert!(why.contains("manifest without"), "{why}");
        assert_eq!(resolve(&data, "localhost/bad").unwrap(), None, "named");
        fs::remove_dir_all(&data).unwrap();
    }

    /// A load named with a digest (`name@sha256:...`) is of that manifest:
    /// one of another fails and names nothing; the manifest's own is named.
    #[test]
    fn a_pinned_load_is_of_its_digest() {
        let data = std::env::temp_dir().join(format!("pbox-pinned-load-{}", process::id()));
        let config = br#"{"config":{}}"#;
        let manifest =
            format!(r#"{{"layers":[],"config":{{"digest":"sha256:{}"}}}}"#, sha256(config));
        let hex = sha256(manifest.as_bytes());
        let save = docker_save(&[config, manifest.as_bytes()]);
        let other = format!("localhost/pinned@sha256:{}", sha256(b"other"));
        let why = load(&data, &save[..], &other).unwrap_err().to_string();
        assert!(why.contains(&format!("what was loaded is sha256:{hex}")), "{why}");
        assert_eq!(resolve(&data, &other).unwrap(), None, "named");
        let own = format!("localhost/pinned@sha256:{hex}");
        load(&data, &save[..], &own).unwrap();
        assert_eq!(resolve(&data, &own).unwrap(), Some(hex));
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

    /// A pull pinned to a manifest already stored names it without asking
    /// the registry (a request would fail: the digest isn't there).
    #[test]
    fn pinned_and_here_pulls_offline() {
        let data = std::env::temp_dir().join(format!("pbox-pinned-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        let config = sha256(b"{}");
        fs::write(blob(&data, &config), b"{}").unwrap();
        let manifest = format!(
            r#"{{"mediaType":"application/vnd.oci.image.manifest.v1+json","layers":[],"config":{{"digest":"sha256:{config}"}}}}"#
        );
        let manifest = manifest.as_bytes();
        let hex = sha256(manifest);
        fs::write(blob(&data, &hex), manifest).unwrap();
        let pinned = format!("busybox@sha256:{hex}");
        assert_eq!(pull(&data, &pinned).unwrap(), hex);
        assert_eq!(resolve(&data, &pinned).unwrap(), Some(hex.clone()));
        let names = fs::read_to_string(data.join("oci/names")).unwrap();
        assert_eq!(names, format!("{} {hex}\n", qualified(&pinned).unwrap()));
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn digests() {
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(sha256_hex(&format!("sha256:{}", sha256(b""))).is_ok());
        assert!(sha256_hex(&format!("sha512:{}", sha256(b""))).is_err());
    }
}
