//! Convert an image's layers, as a pull or load streams them or from a
//! file, one at a time, each into its blocks and its changeset, whiteouts kept in it for
//! the image's metadata to merge them by (`crate::layers`).
//! Runs on the host, once per layer; the VMM itself never parses images.

use crate::builder::{Changeset, Kind, LayerBuilder, Node};
use std::error::Error;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read};
use std::path::Path;

/// A second in ns, the format's times' unit (tar's are seconds).
const SEC: i64 = 1_000_000_000;

/// Write `out` the blocks of the layer in the file `blob` (a stored one, of
/// `media_type`, a manifest's descriptor's), decompressed as read, file
/// contents straight to `out`; returns its changeset.
pub fn layer(blob: &Path, media_type: &str, out: &mut File) -> Result<Changeset, Box<dyn Error>> {
    let file = File::open(blob)?;
    // OCI's and Docker's names for each (docker's own builds' layers, as
    // `docker save` writes them, are tars: `rootfs.diff.tar`).
    let gzip = media_type.ends_with("tar+gzip") || media_type.ends_with("tar.gzip");
    if !gzip && !media_type.ends_with(".tar") {
        return Err(format!("unsupported layer type {media_type}").into());
    }
    layer_from(BufReader::new(file), gzip, out)
}

/// `layer` from `stream`, gzip or a plain tar (a pull or load converts
/// a layer as it reads it: `crate::store_blob`).
pub fn layer_from(
    stream: impl Read,
    gzip: bool,
    out: &mut File,
) -> Result<Changeset, Box<dyn Error>> {
    let layer: Box<dyn Read + '_> =
        if gzip { Box::new(flate2::read::GzDecoder::new(stream)) } else { Box::new(stream) };
    let mut builder = LayerBuilder::new(BufWriter::new(out))?;
    for entry in tar::Archive::new(layer).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_str().ok_or("non-UTF-8 path")?.to_owned();
        if path.split('/').any(|c| c == "..") {
            return Err(format!("layer path with ..: {path}").into());
        }
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", &path));
        // Linux's NAME_MAX, the most an image's dirent holds (`Dirent::new`);
        // a whiteout's is the name it hides.
        let whited = name.strip_prefix(".wh.").unwrap_or(name);
        if whited.len() > 255 || dir.split('/').any(|c| c.len() > 255) {
            return Err(format!("layer path with a name past 255 bytes: {path}").into());
        }
        if name == ".wh..wh..opq" {
            builder.opaque(dir);
            continue;
        }
        if let Some(name) = name.strip_prefix(".wh.") {
            builder.whiteout(&format!("{dir}/{name}"));
            continue;
        }

        // GNU tar's sparse files in pax form (`--format=posix -S`): a
        // regular entry holding the sparse map, refused as `GNUSparse` is.
        let mut extensions = entry.pax_extensions()?.into_iter().flatten().filter_map(Result::ok);
        let sparse = extensions.any(|e| e.key_bytes().starts_with(b"GNU.sparse."));
        if sparse {
            return Err(format!("sparse file at {path}").into());
        }
        let header = entry.header();
        let (mode, uid, gid) = (header.mode()?, header.uid()?, header.gid()?);
        let ns = i64::try_from(header.mtime()?).ok().and_then(|secs| secs.checked_mul(SEC));
        let mtime = ns.ok_or("an mtime past 2262")?;
        let ty = header.entry_type();
        let link = entry.link_name_bytes().map_or_default(|t| t.into_owned());
        let link = String::from_utf8(link).map_err(|_| format!("non-UTF-8 link at {path}"))?;
        let kind = match ty {
            tar::EntryType::Regular | tar::EntryType::Continuous => builder.file(&mut entry)?,
            // Not supported, and refused rather than left out (docker writes
            // none: GNU tar's -S does).
            tar::EntryType::GNUSparse => return Err(format!("sparse file at {path}").into()),
            tar::EntryType::Directory => Kind::Dir { opaque: false, implied: false },
            tar::EntryType::Symlink => Kind::Symlink(link),
            tar::EntryType::Link => {
                // A hard link: the same file as its target, which an earlier
                // entry of this layer created. One to a lower layer's file
                // isn't supported (docker writes none: its layers' links are
                // within the layer).
                let missing = || format!("hard link to {link}, not in its layer");
                let node = builder.get(&link).filter(|n| !matches!(n.kind, Kind::Whiteout));
                builder.insert(&path, node.ok_or_else(missing)?.clone());
                continue;
            }
            _ => continue, // devices and FIFOs: our layer has /dev's
        };
        let node = Node { kind, mode: mode & 0o7777, uid: uid as u32, gid: gid as u32, mtime };
        builder.insert(&path, node);
    }
    Ok(builder.finish()?)
}

/// Convert images built here, and read them back merged
/// (`crate::merge`), as their metadata has them.
#[cfg(test)]
mod tests {
    use picobox_abi::{HUGE_PAGE_SIZE, PAGE_SIZE};
    use picobox_image::{
        Dirent, Inode, Meta, ROOT, S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, key,
    };
    use std::collections::HashMap;

    const PAGE: usize = PAGE_SIZE as usize;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `dir`'s child `name` in `meta`, which must be there.
    fn child<'a>(meta: &Meta<'a>, dir: &Inode, name: &[u8]) -> &'a Dirent {
        let children = meta.children(dir);
        &children[meta.search(children, name).unwrap()]
    }

    /// Where one test builds its layout.
    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("pbox-import-{name}-{}", std::process::id()))
    }

    fn plain_layer(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut t = tar::Builder::new(Vec::new());
        build(&mut t);
        t.into_inner().unwrap()
    }

    fn tar_layer(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let tar = plain_layer(build);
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
        fs::write(picobox_runtime::oci::blob(dir, &hex), data).unwrap();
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
        fs::create_dir_all(picobox_runtime::oci::blob(dir, "")).unwrap();
        let layers: Vec<String> =
            layers.iter().map(|l| descriptor(media_type, &blob(dir, l))).collect();
        let config = descriptor("application/vnd.oci.image.config.v1+json", &blob(dir, b"{}"));
        let manifest =
            format!(r#"{{"schemaVersion":2,"config":{config},"layers":[{}]}}"#, layers.join(","));
        blob(dir, manifest.as_bytes())
    }

    /// The layers' hex `manifest` names, in the store at `dir`.
    fn layer_hexes(dir: &Path, manifest: &str) -> Vec<String> {
        let named: serde_json::Value =
            serde_json::from_slice(&fs::read(picobox_runtime::oci::blob(dir, manifest)).unwrap())
                .unwrap();
        let digests = named["layers"].as_array().unwrap().iter().map(|l| l["digest"].as_str());
        digests.map(|d| d.unwrap().strip_prefix("sha256:").unwrap().to_owned()).collect()
    }

    /// Our layers of an image of `layers` (gzip tar layers, bottom first),
    /// as the store converts them (`crate::layers`), then ours (`crate::ours`:
    /// /dev, /proc, and docker's /etc files), and its metadata, checked
    /// (`View::check`); or the error.
    fn build(name: &str, media_type: &str, layers: &[Vec<u8>]) -> Result<View, String> {
        let dir = scratch(name);
        let manifest = layout(&dir, media_type, layers);
        let view = crate::layers(&dir, &manifest).map(|mut files| {
            let meta = files.pop().unwrap();
            View(files, meta)
        });
        fs::remove_dir_all(&dir).unwrap();
        let view = view.map_err(|e| e.to_string())?;
        let mut names = HashMap::new();
        // Every name but the root's own is under it.
        let reached = view.check(ROOT, &mut names);
        assert_eq!(1 + reached, view.meta().dirents.len(), "a name nothing reaches");
        for (ino, names) in names {
            assert_eq!(view.meta().inodes[ino as usize].stat.nlink, names, "a file's link count");
        }
        view.check_inodes();
        Ok(view)
    }

    /// An image's layers' blocks and its metadata.
    struct View(Vec<picobox_runtime::ImageFile>, picobox_runtime::ImageFile);

    impl View {
        fn meta(&self) -> Meta<'_> {
            Meta::new(&self.1)
        }

        /// The metadata has directory `ino` as the kernel reads it, and
        /// every directory under it: its entries sorted, each one's key and
        /// type, its link count, and its files' data on the disk; `names`
        /// counts each file's names. How many names it reached.
        fn check(&self, ino: u32, names: &mut HashMap<u32, u32>) -> usize {
            let meta = self.meta();
            let dir = &meta.inodes[ino as usize];
            let entries = meta.children(dir);
            let sorted = entries.windows(2).all(|pair| meta.name(&pair[0]) < meta.name(&pair[1]));
            assert!(sorted, "inode {ino}'s entries out of order");
            let dirs = entries.iter().filter(|e| e.ty() == S_IFDIR).count();
            assert_eq!(dir.stat.nlink as usize, 2 + dirs);
            let mut reached = entries.len();
            for e in entries {
                assert_eq!(e.key, key(meta.name(e)));
                assert_eq!(e.ty(), meta.mode(e.ino()) & S_IFMT);
                match e.ty() {
                    S_IFDIR => reached += self.check(e.ino(), names),
                    S_IFREG => {
                        self.data_of(e.ino()); // its bytes lie in one layer: it panics past them
                        *names.entry(e.ino()).or_default() += 1;
                    }
                    _ => {}
                }
            }
            reached
        }

        /// Nothing points at inode 0, empty, but as none: no name has it,
        /// and a `parent` is a directory's alone (the directory of its one
        /// name, the root's itself).
        fn check_inodes(&self) {
            let meta = self.meta();
            assert!(meta.inodes[0] == Inode::default(), "inode 0 is empty");
            assert!(meta.dirents.iter().all(|e| e.ino() != 0), "a name of inode 0");
            let mut parent = vec![0; meta.inodes.len()];
            parent[ROOT as usize] = ROOT;
            let dirs = meta.inodes.iter().enumerate();
            for (dir, inode) in dirs.filter(|&(dir, _)| meta.mode(dir as u32) & S_IFMT == S_IFDIR) {
                let subdirs = meta.children(inode).iter().filter(|e| e.ty() == S_IFDIR);
                subdirs.for_each(|e| parent[e.ino() as usize] = dir as u32);
            }
            for (i, inode) in meta.inodes.iter().enumerate() {
                assert_eq!(inode.parent, parent[i], "inode {i}'s parent");
            }
        }

        /// The layer byte `off` of the disk is in, and where in it.
        fn layer_at(&self, off: usize) -> (&[u8], usize) {
            let mut base = 0;
            for layer in &self.0 {
                let span = layer.len().next_multiple_of(HUGE_PAGE_SIZE as usize);
                if off < base + span {
                    return (layer, off - base);
                }
                base += span;
            }
            panic!("{off} is past the layers")
        }

        /// The inode at `path` from the root.
        fn lookup(&self, path: &[&str]) -> u32 {
            let meta = self.meta();
            let mut ino = ROOT;
            for name in path {
                ino = child(&meta, &meta.inodes[ino as usize], name.as_bytes()).ino();
            }
            ino
        }

        fn names(&self, path: &[&str]) -> Vec<String> {
            let meta = self.meta();
            let entries = meta.children(&meta.inodes[self.lookup(path) as usize]);
            entries.iter().map(|e| String::from_utf8(meta.name(e).to_vec()).unwrap()).collect()
        }

        /// What shows of inode `ino`: its mode, uid, gid, and mtime.
        fn shown(&self, ino: u32) -> (u32, u32, u32, i64) {
            let meta = self.meta();
            let inode = &meta.inodes[ino as usize];
            let p = meta.perm(inode);
            (p.mode, p.uid, p.gid, inode.stat.mtime)
        }

        /// A file's contents, on the disk, or a symlink's target.
        fn data_of(&self, ino: u32) -> &[u8] {
            let meta = self.meta();
            let inode = &meta.inodes[ino as usize];
            let len = inode.stat.size as usize;
            match meta.mode(ino) & S_IFMT {
                S_IFLNK => meta.target(inode),
                _ if len == 0 => &[], // an empty file's `off` may be its layer's end
                _ => {
                    let (layer, off) = self.layer_at(inode.off as usize * PAGE);
                    &layer[off..][..len]
                }
            }
        }

        fn data(&self, path: &[&str]) -> &[u8] {
            self.data_of(self.lookup(path))
        }
    }

    /// A layer kept as a blob is converted, and its blob removed; with its
    /// layer gone too (a conversion version's bump), it says to pull the
    /// image again.
    #[test]
    fn a_kept_layer_is_converted_and_its_blob_removed() {
        let dir = scratch("blob-kept");
        let manifest = layout(&dir, GZIP, &[tar_layer(|t| file(t, "a", b"x"))]);
        let hex = &layer_hexes(&dir, &manifest)[0];
        crate::layers(&dir, &manifest).unwrap();
        assert!(!picobox_runtime::oci::blob(&dir, hex).exists(), "the layer's blob kept");
        fs::remove_file(picobox_runtime::store::layer_path(&dir, hex)).unwrap();
        let error = crate::layers(&dir, &manifest).err().unwrap().to_string();
        assert!(error.contains("pull it again"), "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An image's metadata is made from its layers' changesets alone (their
    /// blobs gone once converted): made again (a `META` bump's), the same.
    #[test]
    fn a_tree_needs_no_blob() {
        let dir = scratch("no-blob");
        let layers = [tar_layer(|t| file(t, "a", b"x")), tar_layer(|t| file(t, ".wh.a", b""))];
        let manifest = layout(&dir, GZIP, &layers);
        let meta = picobox_runtime::store::meta_path(&dir, &manifest);
        crate::layers(&dir, &manifest).unwrap();
        let first = fs::read(&meta).unwrap();
        fs::remove_file(&meta).unwrap();
        crate::layers(&dir, &manifest).unwrap();
        assert!(fs::read(&meta).unwrap() == first, "other metadata");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An image's layers, the same and in order whether `crate::layers`
    /// converts them or finds them converted.
    #[test]
    fn layers_the_same_converted_or_not() {
        let dir = scratch("converted-or-not");
        let small = |name: &str| tar_layer(|t| file(t, name, name.as_bytes()));
        let manifest = layout(&dir, GZIP, &[small("a"), small("b")]);
        let opened = || {
            let layers = crate::layers(&dir, &manifest).unwrap();
            layers.iter().map(|l| (l.path.clone(), fs::read(&l.path).unwrap())).collect::<Vec<_>>()
        };
        let converting = opened();
        let hexes = layer_hexes(&dir, &manifest);
        let paths: Vec<_> =
            hexes.iter().map(|hex| picobox_runtime::store::layer_path(&dir, hex)).collect();
        let layers: Vec<_> = converting[..2].iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(layers, paths, "the layers out of order");
        assert_eq!(opened(), converting);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn layers_and_whiteouts() {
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
        let layers = [lower, upper];
        let img = build("layers", GZIP, &layers).unwrap();
        let again = build("layers-again", GZIP, &layers).unwrap();
        let bytes = |v: &View| v.0.iter().map(|l| l.to_vec()).collect::<Vec<_>>();
        assert!(bytes(&img) == bytes(&again), "converting twice gives different layers");
        assert!(*img.1 == *again.1, "writing the metadata twice gives different metadata");
        let root = ["bin", "dev", "etc", "opaque", "pbox-init", "proc", "sys"]; // and ours
        assert_eq!(img.names(&[]), root);
        assert_eq!(img.names(&["bin"]), ["big", "busybox", "ls", "sh"]);
        assert_eq!(img.names(&["etc"]), ["hosts", "passwd", "resolv.conf"]); // and docker's
        assert_eq!(img.names(&["opaque"]), ["new"]);

        let (mode, _, _, mtime) = img.shown(img.lookup(&["etc", "passwd"]));
        assert_eq!(img.data(&["etc", "passwd"]), b"root\nuser\n");
        assert_eq!((mode, mtime), (0o100644, 1000 * super::SEC));
        assert_eq!(img.data(&["bin", "sh"]), b"bb");
        // A hard link is the same inode, with two names.
        let [bb, sh] = [["bin", "busybox"], ["bin", "sh"]].map(|path| img.lookup(&path));
        assert_eq!((bb, img.meta().inodes[bb as usize].stat.nlink), (sh, 2));
        // Every file has pages of its own: it starts on a page boundary
        // (its `off` is in pages), and zeros follow it to the next one (the
        // guest writes it there).
        for path in [&["bin", "big"][..], &["bin", "sh"], &["etc", "passwd"]] {
            let inode = img.meta().inodes[img.lookup(path) as usize];
            let (bytes, off) = img.layer_at(inode.off as usize * PAGE);
            let end = off + inode.stat.size as usize;
            let rest = &bytes[end..end.next_multiple_of(PAGE)];
            assert!(rest.iter().all(|&b| b == 0), "{path:?} shares a page");
        }
        assert_eq!(img.shown(img.lookup(&["bin", "ls"])).0 & S_IFMT, S_IFLNK);
        assert_eq!(img.data(&["bin", "ls"]), b"busybox");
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
        let img = build("lower-only", GZIP, &[lower, upper]).unwrap();
        assert_eq!(img.names(&["d"]), ["new"]);
        assert_eq!(img.data(&["e", "x"]), b"new");
    }

    /// A whiteout of a directory removes all of it, and a directory made
    /// again in its place after the whiteout has none of the lower one's
    /// entries; a file can replace a directory, and a directory a file.
    #[test]
    fn whiteout_and_type_changes() {
        let lower = tar_layer(|t| {
            file(t, "w/a", b"a");
            file(t, "w/sub/b", b"b");
            file(t, "p/c", b"c");
            file(t, "q", b"q");
            file(t, "r/old", b"old");
        });
        let upper = tar_layer(|t| {
            file(t, ".wh.w", b"");
            file(t, "p", b"a file");
            dir(t, "q");
            file(t, "q/z", b"z");
            file(t, ".wh.r", b"");
            file(t, "r/new", b"new");
        });
        let img = build("types", GZIP, &[lower, upper]).unwrap();
        let root = ["dev", "etc", "p", "pbox-init", "proc", "q", "r", "sys"]; // ours: all but p, q, r
        assert_eq!(img.names(&[]), root);
        assert_eq!(img.data(&["p"]), b"a file");
        assert_eq!(img.names(&["q"]), ["z"]);
        assert_eq!(img.names(&["r"]), ["new"]);
    }

    /// A whiteout, or a file, in a middle layer hides the layers below it,
    /// even under a directory a newer layer makes again there.
    #[test]
    fn middle_layers_hide_what_is_below() {
        let bottom = tar_layer(|t| {
            file(t, "w/old", b"old");
            file(t, "f/old", b"old");
        });
        let middle = tar_layer(|t| {
            file(t, ".wh.w", b"");
            file(t, "f", b"a file");
        });
        let top = tar_layer(|t| {
            file(t, "w/new", b"new");
            file(t, "f/new", b"new");
        });
        let img = build("middle", GZIP, &[bottom, middle, top]).unwrap();
        assert_eq!(img.names(&["w"]), ["new"]);
        assert_eq!(img.names(&["f"]), ["new"]);
    }

    /// A layer's whiteout and opaque markers hide lower layers' entries
    /// in any order with its own: a directory then its whiteout, a
    /// whiteout then the directory, an opaque marker before the directory's
    /// entry; and a directory replacing what the layer had there (a file),
    /// or implied under it.
    #[test]
    fn markers_in_any_order() {
        let lower = tar_layer(|t| {
            for d in ["g", "h", "k", "s", "u"] {
                file(t, &format!("{d}/old"), b"old");
            }
        });
        let upper = tar_layer(|t| {
            dir(t, "g");
            file(t, "g/new", b"new");
            file(t, ".wh.g", b"");
            file(t, ".wh.h", b"");
            dir(t, "h");
            file(t, "h/new", b"new");
            file(t, "k/.wh..wh..opq", b"");
            dir(t, "k");
            file(t, "k/new", b"new");
            file(t, "s", b"a file");
            dir(t, "s");
            file(t, "s/new", b"new");
            file(t, "u", b"a file");
            file(t, "u/new", b"new");
        });
        let img = build("orders", GZIP, &[lower, upper]).unwrap();
        for d in ["g", "h", "k", "s", "u"] {
            assert_eq!(img.names(&[d]), ["new"], "{d}");
        }
    }

    /// Thirty-four layers, each adding a name and replacing one, one of
    /// them whiting out an earlier one's.
    #[test]
    fn many_layers() {
        let layers: Vec<Vec<u8>> = (0..34)
            .map(|i| {
                tar_layer(|t| {
                    file(t, &format!("m/n{i}"), format!("{i}").as_bytes());
                    file(t, "m/same", format!("{i}").as_bytes());
                    if i == 10 {
                        file(t, "m/.wh.n3", b"");
                    }
                })
            })
            .collect();
        let img = build("many", GZIP, &layers).unwrap();
        let names = img.names(&["m"]);
        assert_eq!(names.len(), 34, "{names:?}"); // n0 to n33 but n3, and same
        assert!(!names.contains(&"n3".into()));
        assert_eq!(img.data(&["m", "same"]), b"33");
        assert_eq!(img.data(&["m", "n0"]), b"0");
    }

    /// A layer may leave out its directories' entries: they are implied, at
    /// any depth, and an implied directory keeps a lower layer's metadata
    /// (a layer adding a file to /tmp leaves it 1777), through several
    /// layers, and opaque too.
    #[test]
    fn implied_directories() {
        let lower = tar_layer(|t| {
            let mut h = header(tar::EntryType::Directory, 0, 0o1777);
            h.set_uid(1000);
            h.set_gid(1000);
            h.set_mtime(2000);
            t.append_data(&mut h, "tmp", &[][..]).unwrap();
            file(t, "tmp/old", b"old");
        });
        let upper = tar_layer(|t| {
            file(t, "a/b/c", b"c");
            file(t, "tmp/new", b"new");
        });
        let top = tar_layer(|t| file(t, "tmp/top", b"top"));
        let img = build("implied", GZIP, &[lower.clone(), upper, top]).unwrap();
        assert_eq!(img.names(&["a", "b"]), ["c"]);
        assert_eq!(img.names(&["tmp"]), ["new", "old", "top"]);
        assert_eq!(img.shown(img.lookup(&["tmp"])), (0o41777, 1000, 1000, 2000 * super::SEC));
        // Implied and opaque: lower entries hidden, the metadata still theirs.
        let opaque = tar_layer(|t| {
            file(t, "tmp/.wh..wh..opq", b"");
            file(t, "tmp/new", b"new");
        });
        let img = build("implied-opaque", GZIP, &[lower.clone(), opaque]).unwrap();
        assert_eq!(img.names(&["tmp"]), ["new"]);
        assert_eq!(img.shown(img.lookup(&["tmp"])), (0o41777, 1000, 1000, 2000 * super::SEC));
        // A directory not implied over an older one: its metadata, the
        // older entries kept.
        let explicit = tar_layer(|t| {
            let mut h = header(tar::EntryType::Directory, 0, 0o700);
            h.set_mtime(3000);
            t.append_data(&mut h, "tmp", &[][..]).unwrap();
        });
        let img = build("explicit-over-dir", GZIP, &[lower, explicit]).unwrap();
        assert_eq!(img.names(&["tmp"]), ["old"]);
        assert_eq!(img.shown(img.lookup(&["tmp"])), (0o40700, 0, 0, 3000 * super::SEC));
    }

    /// An opaque marker at the root hides every older layer's entry.
    #[test]
    fn an_opaque_root() {
        let lower = tar_layer(|t| file(t, "old", b"old"));
        let upper = tar_layer(|t| {
            file(t, ".wh..wh..opq", b"");
            file(t, "new", b"new");
        });
        let img = build("opaque-root", GZIP, &[lower, upper]).unwrap();
        assert_eq!(img.names(&[]), ["dev", "etc", "new", "pbox-init", "proc", "sys"]);
    }

    /// An opaque directory in a middle layer hides the layers below it,
    /// under a newer layer's directory that isn't opaque.
    #[test]
    fn opaque_below_a_directory() {
        let bottom = tar_layer(|t| file(t, "d/old", b"old"));
        let middle = tar_layer(|t| {
            file(t, "d/.wh..wh..opq", b"");
            file(t, "d/mid", b"mid");
        });
        let top = tar_layer(|t| file(t, "d/top", b"top"));
        let img = build("opaque-below", GZIP, &[bottom, middle, top]).unwrap();
        assert_eq!(img.names(&["d"]), ["mid", "top"]);
    }

    /// Hard links in two layers at the same inode of each, their names in
    /// different directories: two inodes in the metadata, each of two names.
    #[test]
    fn hard_links_in_two_layers() {
        let lower = tar_layer(|t| {
            file(t, "a/x", b"lo");
            link(t, tar::EntryType::Link, "c/y", "a/x");
        });
        let upper = tar_layer(|t| {
            file(t, "b/x", b"up");
            link(t, tar::EntryType::Link, "d/y", "b/x");
        });
        let img = build("links", GZIP, &[lower, upper]).unwrap();
        let meta = img.meta();
        let ino = |dir, name| {
            let dir = meta.inode(child(&meta, &meta.inodes[ROOT as usize], dir));
            child(&meta, dir, name).ino()
        };
        let [ax, cy, bx, dy] = [(b"a", b"x"), (b"c", b"y"), (b"b", b"x"), (b"d", b"y")]
            .map(|(dir, name)| ino(&dir[..], &name[..]));
        assert_eq!((ax, bx), (cy, dy));
        assert_ne!(ax, bx);
        assert_eq!((img.data(&["c", "y"]), img.data(&["d", "y"])), (&b"lo"[..], &b"up"[..]));
        assert_eq!(meta.inodes[ax as usize].stat.nlink, 2);
    }

    /// A hard link's name an upper layer whites out is gone from its link
    /// count.
    #[test]
    fn whiteout_of_a_hard_link() {
        let lower = tar_layer(|t| {
            file(t, "a", b"a");
            link(t, tar::EntryType::Link, "b", "a");
        });
        let upper = tar_layer(|t| file(t, ".wh.b", b""));
        let img = build("link-whiteout", GZIP, &[lower, upper]).unwrap();
        let meta = img.meta();
        let a = child(&meta, &meta.inodes[ROOT as usize], b"a");
        assert_eq!(meta.inode(a).stat.nlink, 1);
    }

    /// A time past what ns since 1970 hold in an `i64` fails the
    /// conversion, saying so, rather than wrapping (tar's base-256 times
    /// reach 2^64).
    #[test]
    fn mtime_past_2262_fails() {
        for secs in [10_000_000_000, u64::MAX] {
            let layer = tar_layer(|t| {
                let mut h = header(tar::EntryType::Regular, 1, 0o644);
                h.set_mtime(secs);
                t.append_data(&mut h, "f", &b"x"[..]).unwrap();
            });
            let err = build("mtime", GZIP, &[layer]).err().unwrap();
            assert!(err.contains("past 2262"), "{secs}: {err}");
        }
    }

    /// A GNU sparse file (GNU tar's `-S`) isn't supported: its conversion
    /// fails, saying so, rather than leaving it out, or, in pax form
    /// (`--format=posix`), taking its sparse map for its data.
    #[test]
    fn sparse_files_fail() {
        let pax = tar_layer(|t| {
            let record = b"22 GNU.sparse.major=1\n";
            let mut h = header(tar::EntryType::XHeader, record.len(), 0o644);
            t.append_data(&mut h, "PaxHeaders/s", &record[..]).unwrap();
            file(t, "s", b"1\n0\n512\n");
        });
        let err = build("pax-sparse", GZIP, &[pax]).err().unwrap();
        assert!(err.contains("sparse file at s"), "{err}");
        let layer = tar_layer(|t| {
            let mut h = header(tar::EntryType::GNUSparse, 512, 0o644);
            let gnu = h.as_gnu_mut().unwrap();
            gnu.sparse[0].set_offset(0);
            gnu.sparse[0].set_length(512);
            gnu.set_real_size(512);
            h.set_cksum();
            t.append_data(&mut h, "s", &[b'x'; 512][..]).unwrap();
        });
        let err = build("sparse", GZIP, &[layer]).err().unwrap();
        assert!(err.contains("sparse file at s"), "{err}");
    }

    #[test]
    fn hard_link_to_missing_target_fails() {
        let layer = tar_layer(|t| link(t, tar::EntryType::Link, "a", "nowhere"));
        let err = build("link", GZIP, &[layer]).err().unwrap();
        assert!(err.contains("hard link to nowhere"), "{err}");
    }

    /// A hard link to a lower layer's file isn't supported: its conversion
    /// fails, saying so (docker's layers have none).
    #[test]
    fn hard_link_across_layers_fails() {
        let lower = tar_layer(|t| file(t, "a", b"a"));
        let upper = tar_layer(|t| link(t, tar::EntryType::Link, "b", "a"));
        let err = build("cross-link", GZIP, &[lower, upper]).err().unwrap();
        assert!(err.contains("not in its layer"), "{err}");
    }

    /// Docker's name for a gzip tar layer, as images built with docker
    /// have, is read as OCI's.
    #[test]
    fn docker_layers() {
        let docker = "application/vnd.docker.image.rootfs.diff.tar.gzip";
        let layer = tar_layer(|t| file(t, "f", b"x"));
        let img = build("docker", docker, &[layer]).unwrap();
        assert_eq!(img.data(&["f"]), b"x");
    }

    /// /etc/hosts and /etc/resolv.conf are docker's in every image: added
    /// where missing, and in place of the image's own.
    #[test]
    fn docker_etc_files() {
        let bare = build("bare", GZIP, &[tar_layer(|t| file(t, "f", b"x"))]).unwrap();
        assert!(bare.data(&["etc", "hosts"]).starts_with(b"127.0.0.1\tlocalhost"));
        let own = tar_layer(|t| {
            dir(t, "etc");
            file(t, "etc/resolv.conf", b"nameserver 1.1.1.1\n");
        });
        let own = build("own", GZIP, &[own]).unwrap();
        assert_eq!(own.data(&["etc", "resolv.conf"]), b"nameserver 8.8.8.8\nnameserver 8.8.4.4\n");
    }

    /// Our init is /pbox-init in every image, in place of the image's
    /// own, a file or a directory: INIT, then zeros to INIT_ROOM.
    #[test]
    fn our_init_over_the_image() {
        let mut ours = picobox_runtime::INIT.to_vec();
        ours.resize(crate::ours::INIT_ROOM, 0);
        let a_file = tar_layer(|t| file(t, "pbox-init", b"own"));
        let a_dir = tar_layer(|t| file(t, "pbox-init/own", b"own"));
        for (name, layer) in [("init-file", a_file), ("init-dir", a_dir)] {
            let img = build(name, GZIP, &[layer]).unwrap();
            assert_eq!(img.data(&["pbox-init"]), ours, "{name}");
        }
    }

    /// /dev's devices, shm, and links, and /proc, are the kernel's
    /// over every image, as docker's mounts are: what an image has under
    /// /dev and /proc (a file, a whiteout, a name of its own) is hidden.
    #[test]
    fn kernel_dev_over_the_image() {
        let bare = build("dev-bare", GZIP, &[tar_layer(|t| file(t, "f", b"x"))]).unwrap();
        let dev = [
            "fd", "null", "ptmx", "pts", "random", "shm", "stderr", "stdin", "stdout", "tty",
            "urandom", "zero",
        ];
        assert_eq!(bare.names(&["dev"]), dev);
        assert_eq!(
            bare.names(&["proc"]),
            ["cpuinfo", "filesystems", "mountinfo", "mounts", "net", "stat", "sys", "version"]
        );
        // /proc/version says what uname's canned answer does (the kernel's
        // `pseudo::UNAME`: six fields of 65 bytes, each its text and NULs).
        let uname = include_bytes!("../../picobox-kernel/data/uname.bin");
        let field = |n: usize| {
            let bytes = &uname[n * 65..(n + 1) * 65];
            str::from_utf8(bytes).unwrap().trim_end_matches('\0')
        };
        let version = format!("Linux version {} {}\n", field(2), field(3));
        assert_eq!(bare.data(&["proc", "version"]), version.as_bytes());
        assert!(bare.data(&["proc", "mounts"]).starts_with(b"overlay / tmpfs"));
        let null = |img: &View| img.lookup(&["dev", "null"]);
        let off = |img: &View| img.meta().inodes[null(img) as usize].off;
        assert_eq!((bare.shown(null(&bare)).0, off(&bare)), (S_IFCHR | 0o666, 0x103));
        assert_eq!(bare.shown(bare.lookup(&["dev", "shm"])).0, S_IFDIR | 0o1777);
        assert_eq!(bare.data(&["dev", "stdin"]), b"/proc/self/fd/0");
        let own = tar_layer(|t| {
            file(t, "dev/null", b"a file");
            file(t, "dev/.wh.fd", b"");
            file(t, "dev/own", b"own");
            file(t, "proc/self/environ", b"own");
            file(t, "proc/version", b"own");
        });
        let own = build("dev-own", GZIP, &[own]).unwrap();
        for dir in [&["dev"][..], &["proc"]] {
            assert_eq!(own.names(dir), bare.names(dir), "{dir:?}");
        }
        assert_eq!(off(&own), 0x103);
    }

    /// What `docker save` writes of an image of one layer (`wrote` in
    /// place of its bytes, to cut it short) of `media_type`: an OCI layout
    /// as a tar, its manifest's hex beside it; `attested`, as docker writes
    /// one buildx built: its index names an index of the manifest and a
    /// provenance attestation.
    fn docker_save(
        layer: &[u8],
        wrote: &[u8],
        media_type: &str,
        attested: bool,
    ) -> (String, Vec<u8>) {
        let mut save = tar::Builder::new(Vec::new());
        save.append_dir("blobs/sha256", ".").unwrap();
        let mut blob = |bytes: &[u8], wrote: &[u8]| {
            let hex = crate::sha256(bytes);
            let mut h = header(tar::EntryType::Regular, wrote.len(), 0o644);
            save.append_data(&mut h, format!("blobs/sha256/{hex}"), wrote).unwrap();
            hex
        };
        let layer = descriptor(media_type, &blob(layer, wrote));
        let config = "application/vnd.oci.image.config.v1+json";
        let config = descriptor(config, &blob(b"{}", b"{}"));
        let manifest = format!(r#"{{"schemaVersion":2,"config":{config},"layers":[{layer}]}}"#);
        let hex = blob(manifest.as_bytes(), manifest.as_bytes());
        let manifest_type = "application/vnd.oci.image.manifest.v1+json";
        let mut manifest = descriptor(manifest_type, &hex);
        if attested {
            let image_platform = r#"{"architecture":"amd64","os":"linux"}"#;
            let image = format!(
                r#"{{"mediaType":"{manifest_type}","digest":"sha256:{hex}","platform":{image_platform}}}"#
            );
            let in_toto = br#"{"_type":"https://in-toto.io/Statement/v0.1"}"#;
            let provenance = descriptor("application/vnd.in-toto+json", &blob(in_toto, in_toto));
            let attestation =
                format!(r#"{{"schemaVersion":2,"config":{config},"layers":[{provenance}]}}"#);
            let attestation = blob(attestation.as_bytes(), attestation.as_bytes());
            let unknown = r#"{"architecture":"unknown","os":"unknown"}"#;
            let attestation = format!(
                r#"{{"mediaType":"{manifest_type}","digest":"sha256:{attestation}","platform":{unknown}}}"#
            );
            let index = format!(r#"{{"schemaVersion":2,"manifests":[{attestation},{image}]}}"#);
            let index_type = "application/vnd.oci.image.index.v1+json";
            manifest = descriptor(index_type, &blob(index.as_bytes(), index.as_bytes()));
        }
        let index = format!(r#"{{"schemaVersion":2,"manifests":[{manifest}]}}"#);
        let mut h = header(tar::EntryType::Regular, index.len(), 0o644);
        save.append_data(&mut h, "index.json", index.as_bytes()).unwrap();
        (hex, save.into_inner().unwrap())
    }

    const DIFF_TAR: &str = "application/vnd.docker.image.rootfs.diff.tar";

    /// What `docker save` writes of an image docker built, loaded from the
    /// stream as `pbox load` reads it: named, its layer converted as it was
    /// read and its blob not kept; and a stream with a blob cut short loads
    /// nothing.
    #[test]
    fn a_docker_save_stream_loads() {
        let dir = scratch("load");
        let _ = fs::remove_dir_all(&dir);
        let layer = plain_layer(|t| file(t, "a", b"x"));
        let (_, cut) = docker_save(&layer, &layer[..layer.len() / 2], DIFF_TAR, false);
        let error = crate::load(&dir, &cut[..], "localhost/cut").unwrap_err().to_string();
        assert!(error.contains("docker save wrote other bytes"), "{error}");
        assert_eq!(picobox_runtime::oci::resolve(&dir, "localhost/cut").unwrap(), None);
        let left: Vec<_> =
            [picobox_runtime::oci::blob(&dir, ""), picobox_runtime::store::layer_path(&dir, "")]
                .iter()
                .flat_map(|d| fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name()))
                .collect();
        assert!(left.is_empty(), "a cut stream left {left:?}");
        let gzip = tar_layer(|t| file(t, "a", b"x"));
        for (layer, media_type) in [(&layer, DIFF_TAR), (&gzip, GZIP)] {
            let (hex, whole) = docker_save(layer, layer, media_type, false);
            crate::load(&dir, &whole[..], "localhost/built/one").unwrap();
            let named = picobox_runtime::oci::resolve(&dir, "localhost/built/one").unwrap();
            assert_eq!(named, Some(hex.clone()));
            let layer_hex = crate::sha256(layer);
            let converted = picobox_runtime::store::layer_path(&dir, &layer_hex);
            assert!(converted.exists(), "{media_type}: not converted as it was read");
            let blob = picobox_runtime::oci::blob(&dir, &layer_hex);
            assert!(!blob.exists(), "{media_type}: a converted layer's blob kept");
            let mut files = crate::layers(&dir, &hex).unwrap();
            let meta = files.pop().unwrap();
            assert_eq!(View(files, meta).data(&["a"]), b"x");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An image buildx built, saved without `--platform`, loads as its
    /// linux/amd64 manifest: the attestation beside it (first, so the
    /// choice is by platform) is skipped, as docker's own load skips it.
    #[test]
    fn an_attested_docker_save_loads_its_image() {
        let dir = scratch("load-attested");
        let _ = fs::remove_dir_all(&dir);
        let layer = plain_layer(|t| file(t, "a", b"x"));
        let (hex, save) = docker_save(&layer, &layer, DIFF_TAR, true);
        crate::load(&dir, &save[..], "localhost/attested").unwrap();
        assert_eq!(
            picobox_runtime::oci::resolve(&dir, "localhost/attested").unwrap(),
            Some(hex.clone())
        );
        let mut files = crate::layers(&dir, &hex).unwrap();
        let meta = files.pop().unwrap();
        assert_eq!(View(files, meta).data(&["a"]), b"x");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A layer the stream's look doesn't take for a tar (a pre-POSIX tar)
    /// is kept as its blob and converted from it before the load names the
    /// image; one the converter refuses (a sparse file) fails the load,
    /// which names nothing.
    #[test]
    fn a_layer_not_converted_as_read_converts_at_the_load() {
        let dir = scratch("load-kept");
        let _ = fs::remove_dir_all(&dir);
        let old = plain_layer(|t| {
            let mut h = tar::Header::new_old();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(1);
            h.set_mode(0o644);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(1000);
            h.set_cksum();
            t.append_data(&mut h, "a", &b"x"[..]).unwrap();
        });
        let sparse = plain_layer(|t| {
            let mut h = header(tar::EntryType::GNUSparse, 512, 0o644);
            let gnu = h.as_gnu_mut().unwrap();
            gnu.sparse[0].set_offset(0);
            gnu.sparse[0].set_length(512);
            gnu.set_real_size(512);
            h.set_cksum();
            t.append_data(&mut h, "s", &[b'x'; 512][..]).unwrap();
        });
        for (name, layer) in [("old", &old), ("sparse", &sparse)] {
            let (hex, save) = docker_save(layer, layer, DIFF_TAR, false);
            let reference = format!("localhost/{name}");
            let loaded = crate::load(&dir, &save[..], &reference);
            if name == "old" {
                loaded.unwrap();
                let layer_hex = crate::sha256(layer);
                assert!(!picobox_runtime::oci::blob(&dir, &layer_hex).exists(), "its blob kept");
                let mut files = picobox_runtime::store::stored_files(&dir, &hex).unwrap().unwrap();
                let meta = files.pop().unwrap();
                assert_eq!(View(files, meta).data(&["a"]), b"x");
            } else {
                let error = loaded.err().unwrap().to_string();
                assert!(error.contains("sparse file at s"), "{error}");
                assert_eq!(picobox_runtime::oci::resolve(&dir, &reference).unwrap(), None);
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn zstd_layers_unsupported() {
        let zstd = "application/vnd.oci.image.layer.v1.tar+zstd";
        let err = build("zstd", zstd, &[tar_layer(|_| {})]).err().unwrap();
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
        let err = build("dotdot", GZIP, &[layer]).err().unwrap();
        assert!(err.contains(".."), "{err}");
    }

    /// A name past 255 bytes (Linux's NAME_MAX, the most an image's
    /// dirent holds) fails the import, saying so, as a path does.
    #[test]
    fn a_name_past_255_bytes_is_refused() {
        // A whiteout of the longest name is no longer one.
        let longest = format!("dir/.wh.{}", "n".repeat(255));
        assert!(build("long-whiteout", GZIP, &[tar_layer(|t| file(t, &longest, b""))]).is_ok());
        // A directory so named is no whiteout.
        let under = format!("{}/f", &longest[4..]);
        let err = build("long-dir", GZIP, &[tar_layer(|t| file(t, &under, b""))]).err().unwrap();
        assert!(err.contains("past 255 bytes"), "{err}");
        let long = format!("dir/{}", "n".repeat(256));
        let layer = tar_layer(|t| file(t, &long, b"x"));
        let err = build("long-name", GZIP, &[layer]).err().unwrap();
        assert!(err.contains("past 255 bytes"), "{err}");
    }
}
