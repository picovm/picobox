//! Images into the store (`picobox_runtime::store` has its layout), the code
//! that `pbox`, which serves every VM, links none of: a pull from a
//! registry (`registry`, over TLS) or a `docker save` (`load`), each blob
//! checked against its digest; the conversion of a layer to our format
//! (`import`, writing it with `builder`), our own layer over every image
//! (`ours`), and an image's metadata merged from its layers (`merge`): the
//! format's writers, as picobox-abi's `image` has its layout and reader; and an
//! image built from a Dockerfile (`dockerfile`), its RUNs' changes made
//! layers (`layer`). The `pbox-oci` binary
//! (picobox/src/bin/pbox-oci.rs) runs them for `pbox`.

mod builder;
pub mod dockerfile;
#[cfg(test)]
mod fixtures;
mod import;
mod layer;
mod merge;
pub mod ours;
mod registry;

pub use builder::{Changeset, Kind, LayerBuilder, Node};

use picobox_abi::image::{MAX_SYMLINKS, Meta, ROOT, S_IFDIR, S_IFLNK, S_IFMT};
use picobox_runtime::ImageFile;
use picobox_runtime::oci::{
    Reference, Version, blob, digest, edit_names, is_complete, is_here, lock_names, name,
    read_json, resolve, sha256_hex,
};
use picobox_runtime::store::{
    Stored, changeset, if_there, layer_files, layer_path, meta_path, write_aside,
};
use registry::fetch;
use ring::digest::{Context, SHA256};
use serde_json::Value;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

/// Fetch `reference` (e.g. `busybox:musl`, or pinned: `busybox@sha256:...`)
/// for linux/amd64, our files of it written (`layers`) before it is named,
/// and return its manifest digest.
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
            layers(data, &hex)?;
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
    layers(data, hex)?;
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
/// and its blob not kept: one the converter refuses fails. Anything else
/// (a config, a manifest, or a layer no header marks: docker's empty one,
/// a pre-POSIX tar) is kept as it came, a layer until `layers` converts it.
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
    let mut read = Hashed { body: io::Cursor::new(head).chain(body), hash: Context::new(&SHA256) };
    if !gzip && !tar {
        return write_aside(&blob(data, hex), |f| {
            io::copy(&mut read, f)?;
            read.rest_checked(hex, from)
        });
    }
    let blocks = layer_path(data, hex);
    fs::create_dir_all(blocks.parent().unwrap())?;
    convert(&blocks, |f| {
        let changeset = import::layer_from(&mut read, gzip, f);
        // Other bytes than its digest's are the error, not what they made.
        read.rest_checked(hex, from)?;
        changeset
    })
}

/// What a blob's reader reads, hashed as it passes.
struct Hashed<R> {
    body: R,
    hash: Context,
}

impl<R: Read> Hashed<R> {
    /// Read what is left (all of it, or what a converter left unread: tar's
    /// end blocks, gzip's trailer), and check the whole is blob `hex`.
    fn rest_checked(mut self, hex: &str, from: &str) -> Result<(), Box<dyn Error>> {
        io::copy(&mut self, &mut io::sink())?;
        if crate::hex(self.hash.finish()) != hex {
            return Err(format!("sha256:{hex}: {from} other bytes").into());
        }
        Ok(())
    }
}

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.body.read(buf)?;
        self.hash.update(&buf[..n]);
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

/// The image `reference`: pulled unless named here, and our files of it
/// (`layers`: after a format's bump or a new init, they are written again).
pub fn image(data: &Path, reference: &str) -> Result<Stored, Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    let layers = layers(data, &hex)?;
    Ok((hex, layers))
}

/// Our files of the image of manifest `hex`, mapped, as a VM boots from
/// them (`store::stored_files`), each written unless there: a pull, load
/// or build writes them before it names the image, under the names' lock
/// (so no gc takes a blob meanwhile), and `local` after a format's bump or
/// a new init.
/// A layer kept as a blob (one no header marked: docker's empty one, a
/// pre-POSIX tar) is converted by its media type, and its blob removed.
pub fn layers(data: &Path, hex: &str) -> Result<Vec<ImageFile>, Box<dyn Error>> {
    ours::file(data)?;
    let manifest = read_json(data, hex)?;
    for descriptor in manifest["layers"].as_array().ok_or("manifest without layers")? {
        let layer = sha256_hex(digest(descriptor)?)?;
        let (blocks, raw) = (layer_path(data, layer), blob(data, layer));
        if !blocks.exists() && raw.exists() {
            let media_type = descriptor["mediaType"].as_str().unwrap_or("");
            convert(&blocks, |f| import::layer(&raw, media_type, f))?;
            fs::remove_file(&raw)?;
        }
    }
    let gone = || format!("image sha256:{hex}: a layer is gone: pull it again");
    let mut files = layer_files(data, hex)?.ok_or_else(gone)?;
    let meta = meta_path(data, hex);
    if !meta.exists() {
        write_meta(&meta, &files)?;
    }
    files.push(ImageFile::open(&meta)?);
    Ok(files)
}

/// Write to `path` the metadata of `layers` (their blocks, oldest first), from
/// their changesets.
pub fn write_meta(path: &Path, layers: &[ImageFile]) -> Result<(), Box<dyn Error>> {
    let read = |blocks: &ImageFile| -> Result<Changeset, Box<dyn Error>> {
        Ok(serde_json::from_slice(&fs::read(changeset(&blocks.path))?)?)
    };
    let changesets = layers.iter().map(read).collect::<Result<Vec<_>, _>>()?;
    let lens = layers.iter().map(|blocks| blocks.len() as u64);
    let layers: Vec<_> = lens.zip(&changesets).collect();
    write_aside(path, |f| Ok(merge::write(&layers, BufWriter::new(f))?))
}

/// Write the layer `write` writes, its blocks to `blocks` and its
/// changeset beside them, the changeset first: blocks there are a layer
/// converted.
pub fn convert(
    blocks: &Path,
    write: impl FnOnce(&mut File) -> Result<Changeset, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    write_aside(blocks, |f| {
        let json = serde_json::to_vec(&write(f)?)?;
        write_aside(&changeset(blocks), |f| Ok(f.write_all(&json)?))
    })
}

/// The inode `path` names from the root of `meta`, as the kernel's
/// `fs::walk` finds it: symlinks followed, `MAX_SYMLINKS` at most; a name under
/// a non-directory, or a trailing slash on one, names nothing. For the
/// host, to find paths in an image.
pub fn walk(meta: Meta, path: &[u8]) -> Option<u32> {
    walk_from(meta, &mut vec![ROOT], path, &mut 0)
}

/// `walk` from where `passed` ends, `passed` the inodes from the root
/// there (`..` goes back one, the root's own parent being itself);
/// `links` symlinks followed so far.
fn walk_from(meta: Meta, passed: &mut Vec<u32>, path: &[u8], links: &mut u32) -> Option<u32> {
    if path.is_empty() {
        return None;
    }
    for name in path.split(|&b| b == b'/').filter(|name| !name.is_empty()) {
        let dir = *passed.last().unwrap();
        if meta.mode(dir) & S_IFMT != S_IFDIR {
            return None;
        }
        match name {
            b"." => {}
            b".." => {
                if passed.len() > 1 {
                    passed.pop();
                }
            }
            _ => {
                let children = meta.children(&meta.inodes[dir as usize]);
                let found = children[meta.search(children, name).ok()?];
                if found.ty() != S_IFLNK {
                    passed.push(found.ino());
                } else if *links == MAX_SYMLINKS {
                    return None;
                } else {
                    *links += 1;
                    let target = meta.target(meta.inode(&found));
                    if target.starts_with(b"/") {
                        passed.truncate(1);
                    }
                    walk_from(meta, passed, target, links)?;
                }
            }
        }
    }
    let end = *passed.last().unwrap();
    let is_dir = meta.mode(end) & S_IFMT == S_IFDIR;
    (is_dir || !path.ends_with(b"/")).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{CONFIG, TAR, docker_save, manifest, put, put_image, store};
    use picobox_runtime::oci::qualified;
    use picobox_runtime::store::stored_files;

    /// A loaded image's manifest is checked as a pull checks one: one
    /// without layers or a config (here `{}`) fails the load with a
    /// message, and names nothing.
    #[test]
    fn a_bad_manifest_fails_the_load() {
        let data = store("bad-manifest");
        let loaded = load(&data, &docker_save(&[b"{}"], None)[..], "localhost/bad");
        let why = loaded.unwrap_err().to_string();
        assert!(why.contains("manifest without"), "{why}");
        assert_eq!(resolve(&data, "localhost/bad").unwrap(), None, "named");
        fs::remove_dir_all(&data).unwrap();
    }

    /// A load named with a digest (`name@sha256:...`) is of that manifest:
    /// one of another fails and names nothing; the manifest's own is named.
    #[test]
    fn a_pinned_load_is_of_its_digest() {
        let data = store("pinned-load");
        let manifest = manifest(&[], TAR);
        let hex = sha256(&manifest);
        let save = docker_save(&[CONFIG, &manifest], None);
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
    /// the registry (a request would fail: the digest isn't there), its
    /// metadata and our layer written first.
    #[test]
    fn pinned_and_here_pulls_offline() {
        let data = store("pinned");
        let hex = put_image(&data, &[], TAR);
        let pinned = format!("busybox@sha256:{hex}");
        assert_eq!(pull(&data, &pinned).unwrap(), hex);
        assert!(stored_files(&data, &hex).unwrap().is_some(), "named without its files");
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

    /// A layer converted is here though its blob is gone: a pinned pull of
    /// an image whose layers are all ours stays offline, and one sharing a
    /// layer with it fetches only the layer neither has.
    #[test]
    fn converted_layers_need_no_blob() {
        let data = store("converted");
        ours::file(&data).unwrap(); // makes the versions' directories
        put(&data, CONFIG);
        let (shared, own) = (b"shared".to_vec(), b"own".to_vec());
        for layer in [&shared, &own] {
            fs::write(layer_path(&data, &sha256(layer)), b"blocks").unwrap(); // mapped: not empty
        }
        let hex = put(&data, &manifest(&[shared.clone(), own], TAR));
        fs::write(meta_path(&data, &hex), b"meta").unwrap();
        assert_eq!(pull(&data, &format!("busybox@sha256:{hex}")).unwrap(), hex);
        assert!(is_here(&data, &sha256(&shared)) && !is_here(&data, &sha256(b"other")));
        fs::remove_dir_all(&data).unwrap();
    }
}
