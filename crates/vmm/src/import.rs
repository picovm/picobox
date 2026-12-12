//! Import a local OCI image layout, as `skopeo copy docker://IMAGE oci:DIR`
//! writes it (one manifest, for the host's platform): verify every blob and
//! apply the layers in order, honoring whiteouts. Runs on the host,
//! once per image; the VMM itself never parses images.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fs;
use std::io::Read;
use std::path::Path;
use worldline_image::{Builder, Kind, Node};

pub fn import(dir: &Path) -> Result<Builder, Box<dyn Error>> {
    let blob = |digest: &Value| -> Result<Vec<u8>, Box<dyn Error>> {
        let digest = digest.as_str().ok_or("missing digest")?;
        let hex = digest
            .strip_prefix("sha256:")
            .ok_or("not a sha256 digest")?;
        let data = fs::read(dir.join("blobs/sha256").join(hex))?;
        let actual: String = Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if actual != hex {
            return Err(format!("blob {digest} has digest sha256:{actual}").into());
        }
        Ok(data)
    };

    let index: Value = serde_json::from_slice(&fs::read(dir.join("index.json"))?)?;
    let manifest: Value = serde_json::from_slice(&blob(&index["manifests"][0]["digest"])?)?;

    let mut tree = Builder::default();
    for layer in manifest["layers"].as_array().ok_or("no layers")? {
        let media_type = layer["mediaType"].as_str().unwrap_or("");
        if !media_type.ends_with("tar+gzip") {
            return Err(format!("unsupported layer type {media_type}").into());
        }
        let data = blob(&layer["digest"])?;
        apply_layer(&mut tree, flate2::read::GzDecoder::new(&data[..]))?;
    }
    Ok(tree)
}

fn apply_layer(tree: &mut Builder, layer: impl Read) -> Result<(), Box<dyn Error>> {
    for entry in tar::Archive::new(layer).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_str().ok_or("non-UTF-8 path")?.to_owned();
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
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                Kind::File(data)
            }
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
