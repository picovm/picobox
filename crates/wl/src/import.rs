//! Flatten an image from a local OCI image layout (as skopeo writes it):
//! apply its layers in order, honoring whiteouts. Runs on the host, once per
//! image; the VMM itself never parses images.

use serde_json::Value;
use std::error::Error;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;
use worldline_image::{Builder, Kind, Node};

/// Write `out` the image whose manifest has digest sha256:`manifest`, in the
/// OCI layout `data`/oci (see `store`).
pub fn import<W: Write + Seek>(data: &Path, manifest: &str, out: W) -> Result<W, Box<dyn Error>> {
    // skopeo verified every blob's digest when it fetched it.
    let blob = |hex: &str| File::open(data.join("oci/blobs/sha256").join(hex));
    let manifest: Value = serde_json::from_reader(blob(manifest)?)?;

    // Layers stream through: decompressed as read, file contents straight
    // to `out`.
    let mut tree = Builder::new(out)?;
    for layer in manifest["layers"].as_array().ok_or("no layers")? {
        let media_type = layer["mediaType"].as_str().unwrap_or("");
        if !media_type.ends_with("tar+gzip") {
            return Err(format!("unsupported layer type {media_type}").into());
        }
        let digest = layer["digest"].as_str().unwrap_or("");
        let hex = digest
            .strip_prefix("sha256:")
            .ok_or("not a sha256 digest")?;
        apply_layer(&mut tree, flate2::read::GzDecoder::new(blob(hex)?))?;
    }
    Ok(tree.finish()?)
}

fn apply_layer<W: Write + Seek>(
    tree: &mut Builder<W>,
    layer: impl Read,
) -> Result<(), Box<dyn Error>> {
    for entry in tar::Archive::new(layer).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_str().ok_or("non-UTF-8 path")?.to_owned();
        if path.split('/').any(|c| c == "..") {
            return Err(format!("layer path with ..: {path}").into());
        }
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", &path));
        if name == ".wh..wh..opq" {
            tree.clear_dir(dir);
            continue;
        }
        if let Some(name) = name.strip_prefix(".wh.") {
            tree.remove(&format!("{dir}/{name}"));
            continue;
        }

        let header = entry.header();
        let (mode, uid, gid, mtime) = (
            header.mode()?,
            header.uid()?,
            header.gid()?,
            header.mtime()?,
        );
        let ty = header.entry_type();
        let link = entry
            .link_name_bytes()
            .map(|t| t.into_owned())
            .unwrap_or_default();
        let kind = match ty {
            tar::EntryType::Regular | tar::EntryType::Continuous => tree.file(&mut entry)?,
            tar::EntryType::Directory => Kind::Dir,
            tar::EntryType::Symlink => Kind::Symlink(link),
            tar::EntryType::Link => {
                // A hard link: a copy of the target, which an earlier entry
                // (possibly in this layer) created.
                let target = String::from_utf8(link)?;
                let node = tree
                    .get(&target)
                    .ok_or(format!("hard link to missing {target}"))?;
                tree.insert(&path, node.clone());
                continue;
            }
            _ => continue, // devices and FIFOs: the kernel provides /dev
        };
        let node = Node {
            kind,
            mode: mode & 0o7777,
            uid: uid as u32,
            gid: gid as u32,
            mtime: mtime as i64,
        };
        tree.insert(&path, node);
    }
    Ok(())
}
