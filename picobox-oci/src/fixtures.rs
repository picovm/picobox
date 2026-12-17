//! What the crate's tests make: layers' tars, stores holding an image, and
//! what `docker save` writes.

use crate::sha256;
use picobox_abi::image::{Inode, Meta};
use picobox_abi::{HUGE_PAGE_SIZE, PAGE_SIZE};
use picobox_runtime::ImageFile;
use picobox_runtime::oci::blob;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

pub const TAR: &str = "application/vnd.oci.image.layer.v1.tar";
pub const GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

/// Every image's config: no layer's diff_id (nothing reads them), but the
/// list a build adds its layers' to.
pub const CONFIG: &[u8] = br#"{"rootfs":{"type":"layers","diff_ids":[]}}"#;

/// A tar entry's header: root's, of mtime 1000.
pub fn header(ty: tar::EntryType, size: usize, mode: u32) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(ty);
    h.set_size(size as u64);
    h.set_mode(mode);
    h.set_mtime(1000);
    h.set_uid(0);
    h.set_gid(0);
    h
}

pub fn file(t: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
    let mut h = header(tar::EntryType::Regular, data.len(), 0o644);
    t.append_data(&mut h, path, data).unwrap();
}

/// The tar `build` writes.
pub fn plain_layer(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut t = tar::Builder::new(Vec::new());
    build(&mut t);
    t.into_inner().unwrap()
}

/// A data directory of test `name`'s own, empty but for its blobs'
/// directory.
pub fn store(name: &str) -> PathBuf {
    let data = std::env::temp_dir().join(format!("pbox-oci-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(blob(&data, "")).unwrap();
    data
}

/// `bytes` stored as a blob in `data`: its hex.
pub fn put(data: &Path, bytes: &[u8]) -> String {
    let hex = sha256(bytes);
    fs::write(blob(data, &hex), bytes).unwrap();
    hex
}

/// The manifest of an image of `layers` (each a blob's bytes) of
/// `media_type`, its config `CONFIG`.
pub fn manifest(layers: &[Vec<u8>], media_type: &str) -> Vec<u8> {
    let digest = |bytes: &[u8]| format!("sha256:{}", sha256(bytes));
    let layers: Vec<_> =
        layers.iter().map(|l| json!({ "mediaType": media_type, "digest": digest(l) })).collect();
    let config = json!({ "digest": digest(CONFIG) });
    serde_json::to_vec(&json!({ "schemaVersion": 2, "config": config, "layers": layers })).unwrap()
}

/// The image of `layers` (`manifest`) stored in `data`, as a pull stores
/// one before it converts its layers: its manifest's hex.
pub fn put_image(data: &Path, layers: &[Vec<u8>], media_type: &str) -> String {
    for layer in layers {
        put(data, layer);
    }
    put(data, CONFIG);
    put(data, &manifest(layers, media_type))
}

/// What `docker save` writes: an OCI layout as a tar, each of `blobs` at
/// its digest (`cut`, if given, written in place of the first's bytes),
/// and its index.json naming the last, a manifest or an index of them.
pub fn docker_save(blobs: &[&[u8]], cut: Option<&[u8]>) -> Vec<u8> {
    let mut save = tar::Builder::new(Vec::new());
    let mut dir = header(tar::EntryType::Directory, 0, 0o755);
    save.append_data(&mut dir, "blobs/sha256/", &[][..]).unwrap();
    for (i, bytes) in blobs.iter().enumerate() {
        let written = if i == 0 { cut.unwrap_or(bytes) } else { bytes };
        file(&mut save, &format!("blobs/sha256/{}", sha256(bytes)), written);
    }
    let named = format!("sha256:{}", sha256(blobs.last().unwrap()));
    file(
        &mut save,
        "index.json",
        json!({ "manifests": [{ "digest": named }] }).to_string().as_bytes(),
    );
    save.into_inner().unwrap()
}

/// An image as `crate::layers` maps it, read back: its metadata, and its
/// layers' blocks, ours last.
pub struct Mapped<'a> {
    pub meta: Meta<'a>,
    blocks: &'a [ImageFile],
}

impl<'a> Mapped<'a> {
    pub fn new(files: &'a [ImageFile]) -> Mapped<'a> {
        let (meta, blocks) = files.split_last().unwrap();
        Mapped { meta: Meta::new(meta), blocks }
    }

    /// The inode `name` names in directory `dir`.
    pub fn child(&self, dir: u32, name: &str) -> Option<u32> {
        let children = self.meta.children(&self.meta.inodes[dir as usize]);
        Some(children[self.meta.search(children, name.as_bytes()).ok()?].ino())
    }

    /// The blocks from byte `off` to its layer's end, counted from the
    /// first layer's start, each layer from a 2 MiB boundary; none past the
    /// last layer's end.
    pub fn at(&self, mut off: usize) -> &'a [u8] {
        for layer in self.blocks {
            let span = layer.len().next_multiple_of(HUGE_PAGE_SIZE as usize);
            if off < span {
                return &layer[off..];
            }
            off -= span;
        }
        &[]
    }

    /// A file's data, in the blocks from its first page (an empty file's
    /// may be past the last layer's end).
    pub fn data(&self, inode: &Inode) -> &'a [u8] {
        &self.at(inode.off as usize * PAGE_SIZE as usize)[..inode.stat.size as usize]
    }
}
