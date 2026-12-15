//! Images into the store (`picobox_host::store` has its layout), the code
//! that `pbox`, which serves every VM, links none of: a pull from a
//! registry (`registry`, over TLS) or a `docker save` (`load`), each blob
//! checked against its digest; the conversion of a layer to our format
//! (`import`); and an image built from a Dockerfile (`dockerfile`), its
//! RUNs' changes made layers (`layer`). The `pbox-oci` binary (main.rs)
//! runs them for `pbox`.

pub mod dockerfile;
mod import;
mod layer;
mod registry;

use picobox_host::ImageFile;
use picobox_host::oci::{
    Reference, Version, blob, digest, edit_names, is_complete, is_here, lock_names, name,
    read_json, resolve, sha256_hex,
};
use picobox_host::store::{
    Stored, convert, converted_layers, create_aside, if_there, install, layer_path,
};
use registry::fetch;
use ring::digest::SHA256;
use serde_json::Value;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::thread;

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

/// The hex of the sha256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&SHA256, bytes))
}

pub(crate) fn hex(digest: ring::digest::Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The image `reference`: pulled and converted on first use.
pub fn image(data: &Path, reference: &str) -> Result<Stored, Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    let layers = layers(data, &hex)?;
    Ok((hex, layers))
}

/// Our files of the image of manifest `hex`, mapped, as a VM boots from
/// them (`converted_layers`), its layers converted first unless already
/// there, a thread each.
pub fn layers(data: &Path, hex: &str) -> Result<Vec<ImageFile>, Box<dyn Error>> {
    let manifest = read_json(data, hex)?;
    if let Some(files) = converted_layers(data, hex, &manifest)? {
        return Ok(files);
    }
    let descriptors = manifest["layers"].as_array().ok_or("manifest without layers")?;
    // An error as a String: a Box<dyn Error> can't cross threads.
    let convert = |descriptor| convert_layer(data, descriptor).map_err(|e| e.to_string());
    thread::scope(|s| {
        let threads: Vec<_> = descriptors.iter().map(|d| s.spawn(move || convert(d))).collect();
        threads.into_iter().try_for_each(|thread| thread.join().unwrap())
    })?;
    Ok(converted_layers(data, hex, &manifest)?.ok_or("a layer converted is gone")?)
}

/// Our layer of the layer `descriptor` names converted, unless already
/// there: under a lock on its blob, so that pulls at once (two trials'
/// runs of a new image) convert it once.
fn convert_layer(data: &Path, descriptor: &Value) -> Result<(), Box<dyn Error>> {
    let hex = sha256_hex(digest(descriptor)?)?;
    let path = layer_path(data, hex);
    if !path.exists() {
        let gone = || format!("layer {hex} gone: pull the image again (or load or build it)");
        let lock = if_there(File::open(blob(data, hex)))?.ok_or_else(gone)?;
        lock.lock()?;
        // Converted by another while this one waited; or not, and its blob
        // swept by a gc meanwhile (`sweep` holds the lock until it is gone).
        if !path.exists() {
            if !blob(data, hex).exists() {
                return Err(gone().into());
            }
            eprintln!("pbox: converting a layer to our format (once per layer)");
            let media_type = descriptor["mediaType"].as_str().unwrap_or("");
            convert(&path, |f| import::layer(&blob(data, hex), media_type, f))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use picobox_host::oci::qualified;
    use picobox_host::store::ours;
    use serde_json::json;
    use std::process;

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
    }

    /// A manifest of `layers` and `config` (each a blob's hex).
    fn manifest(layers: &[&str], config: &str) -> Value {
        let layers: Vec<Value> =
            layers.iter().map(|h| json!({ "digest": format!("sha256:{h}") })).collect();
        json!({"layers": layers, "config": { "digest": format!("sha256:{config}") }})
    }

    /// A layer converted is here though its blob is gone: a pinned pull of
    /// an image whose layers are all ours stays offline, and one sharing a
    /// layer with it fetches only the layer neither has.
    #[test]
    fn converted_layers_need_no_blob() {
        let data = std::env::temp_dir().join(format!("pbox-converted-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap(); // makes the versions' directories
        let config = sha256(b"{}");
        fs::write(blob(&data, &config), b"{}").unwrap();
        let (shared, own, other) = (sha256(b"shared"), sha256(b"own"), sha256(b"other"));
        for hex in [&shared, &own] {
            fs::write(layer_path(&data, hex), b"").unwrap();
        }
        let first = serde_json::to_vec(&manifest(&[&shared, &own], &config)).unwrap();
        let hex = sha256(&first);
        fs::write(blob(&data, &hex), &first).unwrap();
        assert_eq!(pull(&data, &format!("busybox@sha256:{hex}")).unwrap(), hex);
        assert!(is_here(&data, &shared) && !is_here(&data, &other));
        fs::remove_dir_all(&data).unwrap();
    }

    /// A conversion that waited on a blob's lock while a gc swept the blob
    /// fails "pull again" (not converting a file that is gone).
    #[test]
    fn a_conversion_after_a_sweep_says_pull_again() {
        let data = std::env::temp_dir().join(format!("pbox-swept-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let hex = sha256(b"swept");
        fs::write(blob(&data, &hex), b"swept").unwrap();
        let sweep = File::open(blob(&data, &hex)).unwrap();
        sweep.lock().unwrap();
        let descriptor = json!({ "digest": format!("sha256:{hex}") });
        let waited = std::thread::scope(|scope| {
            let conversion =
                scope.spawn(|| convert_layer(&data, &descriptor).map_err(|e| e.to_string()));
            std::thread::sleep(std::time::Duration::from_millis(100)); // it waits on the lock
            fs::remove_file(blob(&data, &hex)).unwrap();
            drop(sweep);
            conversion.join().unwrap()
        });
        let why = waited.unwrap_err();
        assert!(why.contains("pull the image again"), "{why}");
        assert!(!layer_path(&data, &hex).exists());
        fs::remove_dir_all(&data).unwrap();
    }
}
