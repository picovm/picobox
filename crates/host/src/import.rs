//! Flatten an image pulled into the store (see `store`):
//! apply its layers in order, honoring whiteouts. Runs on the host, once per
//! image; the VMM itself never parses images.

use crate::store;
use serde_json::Value;
use std::error::Error;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;
use worldline_image::{Builder, Kind, Node};

/// The files every image gets, in place of its own.
const ETC: [(&str, &[u8]); 2] = [
    ("etc/hosts", b"127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n"),
    ("etc/resolv.conf", b"nameserver 8.8.8.8\nnameserver 8.8.4.4\n"),
];

/// Write `out` the image whose manifest has digest sha256:`manifest`, in the
/// store `data` (see `store`).
pub fn import<W: Write + Seek>(data: &Path, manifest: &str, out: W) -> Result<W, Box<dyn Error>> {
    // The pull checked every blob's digest.
    let blob = |hex: &str| File::open(store::blob(data, hex));
    let manifest: Value = serde_json::from_reader(blob(manifest)?)?;

    // Layers stream through: decompressed as read, file contents straight
    // to `out`.
    let mut tree = Builder::new(out)?;
    for layer in manifest["layers"].as_array().unwrap() {
        let media_type = layer["mediaType"].as_str().unwrap_or("");
        // OCI's and Docker's names for the same thing.
        if !media_type.ends_with("tar+gzip") && !media_type.ends_with("tar.gzip") {
            return Err(format!("unsupported layer type {media_type}").into());
        }
        let hex = store::sha256_hex(layer["digest"].as_str().unwrap()).unwrap();
        tree.new_layer();
        apply_layer(&mut tree, flate2::read::GzDecoder::new(blob(hex)?))?;
    }
    // As docker writes them into every container, whatever the image has
    // (ubuntu's are empty, busybox has neither): localhost resolves
    // (loopback is the guest's), and names go to docker's fallback
    // resolvers, Google's, which are public, so the VMM's policy needs no
    // exception for them.
    for (path, data) in ETC {
        let kind = tree.file(data)?;
        tree.insert(path, Node::new(kind, 0o644));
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
            tree.opaque(dir);
            continue;
        }
        if let Some(name) = name.strip_prefix(".wh.") {
            tree.whiteout(&format!("{dir}/{name}"));
            continue;
        }

        let header = entry.header();
        let (mode, uid, gid, mtime) =
            (header.mode()?, header.uid()?, header.gid()?, header.mtime()?);
        let ty = header.entry_type();
        let link = entry.link_name_bytes().map(|t| t.into_owned()).unwrap_or_default();
        let kind = match ty {
            tar::EntryType::Regular | tar::EntryType::Continuous => tree.file(&mut entry)?,
            tar::EntryType::Directory => Kind::Dir,
            tar::EntryType::Symlink => Kind::Symlink(link),
            tar::EntryType::Link => {
                // A hard link: a copy of the target, which an earlier entry
                // (possibly in this layer) created.
                let target = String::from_utf8(link)?;
                let node = tree.get(&target).ok_or(format!("hard link to missing {target}"))?;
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

/// Import two-layer images built here, and read the result back.
#[cfg(test)]
mod tests {
    use super::import;
    use std::fs;
    use std::io::{Cursor, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use worldline_image::{Image, S_IFLNK, S_IFMT};

    /// Where one test builds its layout.
    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("wl-import-{name}-{}", std::process::id()))
    }

    fn tar_layer(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut t = tar::Builder::new(Vec::new());
        build(&mut t);
        let tar = t.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    fn header(ty: tar::EntryType, size: usize, mode: u32) -> tar::Header {
        let mut h = tar::Header::new_gnu();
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

    fn dir(t: &mut tar::Builder<Vec<u8>>, path: &str) {
        let mut h = header(tar::EntryType::Directory, 0, 0o755);
        t.append_data(&mut h, path, &[][..]).unwrap();
    }

    fn link(t: &mut tar::Builder<Vec<u8>>, ty: tar::EntryType, path: &str, target: &str) {
        let mut h = header(ty, 0, 0o777);
        t.append_link(&mut h, path, target).unwrap();
    }

    /// Store a blob and return its digest's hex. The importer doesn't check
    /// digests (the pull does), so any unique name will do.
    fn blob(dir: &Path, data: &[u8]) -> String {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let hex = format!("{:064x}", NEXT.fetch_add(1, Ordering::Relaxed));
        fs::write(crate::store::blob(dir, &hex), data).unwrap();
        hex
    }

    fn descriptor(media_type: &str, hex: &str) -> String {
        format!(r#"{{"mediaType":"{media_type}","digest":"sha256:{hex}"}}"#)
    }

    const GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

    /// A data directory whose store holds one image of `layers` (of
    /// `media_type`); returns its manifest digest.
    fn layout(dir: &Path, media_type: &str, layers: &[Vec<u8>]) -> String {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(crate::store::blob(dir, "")).unwrap();
        let layers: Vec<String> =
            layers.iter().map(|l| descriptor(media_type, &blob(dir, l))).collect();
        let config = descriptor("application/vnd.oci.image.config.v1+json", &blob(dir, b"{}"));
        let manifest =
            format!(r#"{{"schemaVersion":2,"config":{config},"layers":[{}]}}"#, layers.join(","));
        blob(dir, manifest.as_bytes())
    }

    /// The image of `layers` (gzip tar layers, bottom first), or the error.
    fn build(name: &str, media_type: &str, layers: &[Vec<u8>]) -> Result<Vec<u8>, String> {
        let dir = scratch(name);
        let manifest = layout(&dir, media_type, layers);
        let image = import(&dir, &manifest, Cursor::new(Vec::new()));
        fs::remove_dir_all(&dir).unwrap();
        image.map(Cursor::into_inner).map_err(|e| e.to_string())
    }

    fn names(img: &Image, path: &[&str]) -> Vec<String> {
        let mut dir = img.root();
        for c in path {
            dir = img.child(&dir, c.as_bytes()).unwrap();
        }
        img.children(&dir).map(|e| String::from_utf8(img.name(&e).to_vec()).unwrap()).collect()
    }

    #[test]
    fn layers_and_whiteouts() {
        let dir = scratch("layers");
        let lower = tar_layer(|t| {
            file(t, "etc/passwd", b"root\n");
            file(t, "etc/gone", b"x");
            file(t, "opaque/old", b"x");
            file(t, "bin/busybox", b"bb");
            file(t, "bin/big", &[7; 5000]);
            link(t, tar::EntryType::Link, "bin/sh", "bin/busybox");
            link(t, tar::EntryType::Symlink, "bin/ls", "busybox");
        });
        let upper = tar_layer(|t| {
            file(t, "etc/.wh.gone", b"");
            file(t, "opaque/.wh..wh..opq", b"");
            file(t, "opaque/new", b"y");
            file(t, "etc/passwd", b"root\nuser\n");
        });
        let manifest = layout(&dir, GZIP, &[lower, upper]);

        let bytes = import(&dir, &manifest, Cursor::new(Vec::new())).unwrap().into_inner();
        let again = import(&dir, &manifest, Cursor::new(Vec::new())).unwrap().into_inner();
        assert!(bytes == again, "importing twice gives different images");
        let img = Image::new(&bytes);
        assert_eq!(names(&img, &[]), ["bin", "etc", "opaque"]);
        assert_eq!(names(&img, &["bin"]), ["big", "busybox", "ls", "sh"]);
        assert_eq!(names(&img, &["etc"]), ["hosts", "passwd", "resolv.conf"]); // and docker's
        assert_eq!(names(&img, &["opaque"]), ["new"]);

        let etc = img.child(&img.root(), b"etc").unwrap();
        let passwd = img.child(&etc, b"passwd").unwrap();
        assert_eq!(img.data(&passwd), b"root\nuser\n");
        assert_eq!((passwd.mode, passwd.mtime), (0o100644, 1000));
        assert_eq!(passwd.parent, etc.index);
        let bin = img.child(&img.root(), b"bin").unwrap();
        assert_eq!(img.data(&img.child(&bin, b"sh").unwrap()), b"bb");
        // A hard link is the same inode, with two names.
        let (bb, sh) = (img.child(&bin, b"busybox").unwrap(), img.child(&bin, b"sh").unwrap());
        assert_eq!((bb.ino, bb.nlink), (sh.ino, 2));
        // Every file has pages of its own: it starts on a page boundary,
        // and zeros follow it to the next one (the guest writes it there).
        for (dir, name) in [(&bin, &b"big"[..]), (&bin, b"sh"), (&etc, b"passwd")] {
            let data = img.data(&img.child(dir, name).unwrap());
            let off = data.as_ptr() as usize - bytes.as_ptr() as usize;
            let end = (off + data.len()).next_multiple_of(4096);
            assert_eq!(off % 4096, 0, "{name:?} isn't page-aligned");
            assert!(bytes[off + data.len()..end].iter().all(|&b| b == 0), "{name:?} shares a page");
        }
        let ls = img.child(&bin, b"ls").unwrap();
        assert_eq!(ls.mode & S_IFMT, S_IFLNK);
        assert_eq!(img.data(&ls), b"busybox");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Whiteouts hide only what lower layers have (OCI image spec): an opaque
    /// marker or a whiteout after this layer's own entries leaves them.
    #[test]
    fn whiteouts_hide_only_lower_layers() {
        let lower = tar_layer(|t| {
            file(t, "d/old", b"x");
            file(t, "e/x", b"old");
        });
        let upper = tar_layer(|t| {
            file(t, "d/new", b"y");
            file(t, "d/.wh..wh..opq", b"");
            file(t, "e/x", b"new");
            file(t, "e/.wh.x", b"");
        });
        let bytes = build("lower-only", GZIP, &[lower, upper]).unwrap();
        let img = Image::new(&bytes);
        assert_eq!(names(&img, &["d"]), ["new"]);
        let e = img.child(&img.root(), b"e").unwrap();
        assert_eq!(img.data(&img.child(&e, b"x").unwrap()), b"new");
    }

    /// A whiteout of a directory removes all of it; a file can replace a
    /// directory, and a directory a file.
    #[test]
    fn whiteout_and_type_changes() {
        let lower = tar_layer(|t| {
            file(t, "w/a", b"a");
            file(t, "w/sub/b", b"b");
            file(t, "p/c", b"c");
            file(t, "q", b"q");
        });
        let upper = tar_layer(|t| {
            file(t, ".wh.w", b"");
            file(t, "p", b"a file");
            dir(t, "q");
            file(t, "q/z", b"z");
        });
        let bytes = build("types", GZIP, &[lower, upper]).unwrap();
        let img = Image::new(&bytes);
        assert_eq!(names(&img, &[]), ["etc", "p", "q"]); // etc: docker's files
        let p = img.child(&img.root(), b"p").unwrap();
        assert_eq!(img.data(&p), b"a file");
        assert_eq!(names(&img, &["q"]), ["z"]);
    }

    /// A layer may leave out its directories' entries: they are implied, at
    /// any depth.
    #[test]
    fn implied_directories() {
        let layer = tar_layer(|t| file(t, "a/b/c", b"c"));
        let bytes = build("implied", GZIP, &[layer]).unwrap();
        assert_eq!(names(&Image::new(&bytes), &["a", "b"]), ["c"]);
    }

    #[test]
    fn hard_link_to_missing_target_fails() {
        let layer = tar_layer(|t| link(t, tar::EntryType::Link, "a", "nowhere"));
        let err = build("link", GZIP, &[layer]).unwrap_err();
        assert!(err.contains("missing nowhere"), "{err}");
    }

    /// Docker's name for a gzip tar layer, as images built with docker
    /// (SWE-bench's) have, is read as OCI's.
    #[test]
    fn docker_layers() {
        let docker = "application/vnd.docker.image.rootfs.diff.tar.gzip";
        let layer = tar_layer(|t| file(t, "f", b"x"));
        let img = build("docker", docker, &[layer]).unwrap();
        let img = Image::new(&img);
        assert!(img.child(&img.root(), b"f").is_some());
    }

    /// /etc/hosts and /etc/resolv.conf are docker's in every image: added
    /// where missing, and in place of the image's own.
    #[test]
    fn docker_etc_files() {
        let read = |img: &Image, path: &[&[u8]]| {
            let mut node = img.root();
            for name in path {
                node = img.child(&node, name).unwrap();
            }
            img.data(&node).to_vec()
        };
        let bare = build("bare", GZIP, &[tar_layer(|t| file(t, "f", b"x"))]).unwrap();
        let bare = Image::new(&bare);
        assert!(read(&bare, &[b"etc", b"hosts"]).starts_with(b"127.0.0.1\tlocalhost"));
        let own = tar_layer(|t| {
            dir(t, "etc");
            file(t, "etc/resolv.conf", b"nameserver 1.1.1.1\n");
        });
        let own = build("own", GZIP, &[own]).unwrap();
        let own = Image::new(&own);
        assert_eq!(
            read(&own, &[b"etc", b"resolv.conf"]),
            b"nameserver 8.8.8.8\nnameserver 8.8.4.4\n"
        );
    }

    #[test]
    fn zstd_layers_unsupported() {
        let zstd = "application/vnd.oci.image.layer.v1.tar+zstd";
        let err = build("zstd", zstd, &[tar_layer(|_| {})]).unwrap_err();
        assert!(err.contains("unsupported layer type"), "{err}");
    }

    /// A layer can't name a path with `..` (the tar crate won't write one, so
    /// set the header's name bytes directly).
    #[test]
    fn dotdot_rejected() {
        let layer = tar_layer(|t| {
            let mut h = header(tar::EntryType::Regular, 1, 0o644);
            h.as_old_mut().name[..9].copy_from_slice(b"a/../x\0\0\0");
            h.set_cksum();
            t.append(&h, &b"x"[..]).unwrap();
        });
        let err = build("dotdot", GZIP, &[layer]).unwrap_err();
        assert!(err.contains(".."), "{err}");
    }
}
