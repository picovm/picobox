//! The data directory (`data_dir`): images pulled from their registries,
//! each file as the registry serves it and named by its digest, and our
//! layers converted from them (each layer once, whatever images share it),
//! with each image's metadata, which merges its layers' changesets, made from
//! them alone (no blob read). A layer's blob is kept once it is converted
//! (2026-11-13), so a `CHANGESET` bump
//! converts again from it (until `pbox gc --blobs`); a layer whose blob
//! an earlier store removed is pulled (or loaded) again. A `META` bump
//! needs no blob.
//!
//! ```text
//! oci/
//!   names                  a line per reference: it in full (docker.io/
//!                          library/busybox:musl), a space, and its
//!                          manifest's digest (hex)
//!   blobs/sha256/<hex>     manifests, configs, and layers, by their
//!                          digest
//! layers/<c>/<hex>         the blocks of the layer blob <hex>, as
//!                          conversion version <c> (`CHANGESET`) writes them
//! layers/<c>/<hex>.json    its changeset, written first, so blocks here
//!                          are a layer converted
//! meta/<c>.<t>/<hex>       the metadata of the image of manifest <hex>: its
//!                          layers merged (`picobox_image::write_meta`),
//!                          as metadata version <t> (`META`) writes it
//! meta/<c>.<t>/ours-<i>    our layer over every image (`import::ours`),
//!   and ours-<i>.json      kept under `META`, so a change to it makes
//!                          metadata again, converting no layer; and by
//!                          our init's digest <i> (`INIT_DIGEST`), whose
//!                          bytes alone change no metadata (`INIT_ROOM`)
//! kernel/<k>               the kernel of digest <k> (`KERNEL_DIGEST`),
//!                          which VMs map (`picobox_host::kernel`)
//! builds/<hex>/            `pbox build`'s record of the image of manifest
//!                          <hex>: its RUNs' journals and the images they
//!                          ran on (`build.rs`)
//! builds/cache/<key>/      a step cached: `entry`, a RUN's journal index,
//!                          layer and size and its `journal`, or a COPY's
//!                          layer and size
//! builds/failed/<build>/   a failed build's record; `gc` keeps builds/ as
//!                          it is
//! ```
//!
//! oci/ is the OCI image format's, kept by `oci`; the rest is ours, here.
//!
//! Every `pbox` shares the store, so each file is written aside and renamed
//! into place: no reader, or pull at once, sees one partly written; and
//! the names, which every pull changes, are changed under a lock
//! (names.lock), held only for that and for `gc`. A version
//! is a directory, so `gc` removes an older one's files at once.

use crate::Layer;
use crate::oci::{
    blob, digest, import, lock_names, named, names, pull, qualified, resolve, sha256_hex,
    write_names,
};
use picobox_image::Changeset;
use serde_json::Value;
use std::collections::HashSet;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

/// How long `gc` leaves a file no name reaches after it was last written:
/// `pbox build` stores a step's layer before the step names it, as
/// a pull or load stores blobs before naming their manifest, so a gc
/// beside them (Harbor's `--evict-each`) took a layer a build then missed.
/// Git's gc keeps young loose objects so.
pub const GRACE: Duration = Duration::from_secs(10 * 60);

/// Where images live: one place whatever directory `pbox` runs in, as docker's;
/// PBOX_DATA, if set, moves it (each test binary has its own: tests/data.sh).
pub fn data_dir() -> PathBuf {
    match std::env::var_os("PBOX_DATA") {
        Some(dir) => dir.into(),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/share/picobox"),
    }
}

/// A name beside `path` of this writer's alone, `<path>.tmp<pid>-<n>`, which
/// `gc` leaves while its process lives (`writing`).
pub(crate) fn aside(path: &Path) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut tmp = OsString::from(path);
    tmp.push(format!(".tmp{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    tmp.into()
}

/// Write `path` with `write`, into a file of this writer's alone beside it
/// and then renamed into place.
pub(crate) fn write_aside(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let tmp = aside(path);
    // A write that fails part way (a layer that can't be converted)
    // leaves no file beside its place.
    if let Err(e) = write(&mut File::create(&tmp)?) {
        fs::remove_file(&tmp)?;
        return Err(e);
    }
    Ok(fs::rename(&tmp, path)?)
}

/// The manifest digest of `reference` and our files of it, mapped
/// (`layers`): pulled and converted on first use.
pub fn image(data: &Path, reference: &str) -> Result<(String, Vec<Layer>), Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    let layers = layers(data, &hex)?;
    Ok((hex, layers))
}

/// What conversion writes, a layer's blocks and its changeset: bump it
/// when that changes, since layers are kept under it; it converts every
/// layer again, from its blob.
const CHANGESET: u32 = 15;

/// What `write_meta` writes: bump it when that changes (the kernel's
/// format), since the metadata is kept under it (and `CHANGESET`, as they are
/// made of the changesets); it converts no layer.
const META: u32 = 37;

/// The blocks of the layer blob `hex`.
pub fn converted(data: &Path, hex: &str) -> PathBuf {
    data.join(format!("layers/{CHANGESET}/{hex}"))
}

/// Where the changeset of the layer whose blocks are at `blocks` is kept.
pub fn changeset(blocks: &Path) -> PathBuf {
    blocks.with_extension("json")
}

/// The metadata of the image of manifest `hex` (or `ours`, our layer's blocks).
pub fn meta_path(data: &Path, hex: &str) -> PathBuf {
    data.join(format!("meta/{CHANGESET}.{META}/{hex}"))
}

/// Our files of the image of manifest `hex`, mapped, as a VM boots from
/// them: its layers' blocks, oldest first, then ours (`import::ours`), then
/// its metadata (last, as the VMM lays them out in the guest); each made unless
/// already there, the layers to convert at once.
pub fn layers(data: &Path, hex: &str) -> Result<Vec<Layer>, Box<dyn Error>> {
    let manifest: Value = serde_json::from_slice(&fs::read(blob(data, hex))?)?;
    // First: it makes the versions' directories.
    let ours = ours(data)?;
    let descriptors = manifest["layers"].as_array().ok_or("manifest without layers")?;
    // An error as a String: a Box<dyn Error> can't cross threads.
    let open = |descriptor: &Value| layer(data, descriptor).map_err(|e| e.to_string());
    let there = |descriptor: &Value| {
        let hex = digest(descriptor).and_then(sha256_hex);
        hex.is_ok_and(|hex| converted(data, hex).exists())
    };
    // The converted first, here (every run but an image's first: a thread's
    // start and join were 0.12 ms of a start); then the rest, a thread each.
    let mut opened: Vec<_> = descriptors.iter().map(|d| there(d).then(|| open(d))).collect();
    if opened.iter().any(Option::is_none) {
        thread::scope(|s| {
            let unopened = opened.iter_mut().zip(descriptors).filter(|(slot, _)| slot.is_none());
            let mut threads = Vec::new();
            for (slot, descriptor) in unopened {
                threads.push((slot, s.spawn(move || open(descriptor))));
            }
            for (slot, thread) in threads {
                *slot = Some(thread.join().unwrap());
            }
        });
    }
    let mut files = opened.into_iter().map(Option::unwrap).collect::<Result<Vec<_>, _>>()?;
    files.push(ours);
    let meta = meta_path(data, hex);
    if !meta.exists() {
        write_meta(&meta, &files)?;
    }
    files.push(Layer::open(&meta)?);
    Ok(files)
}

/// Write to `path` the metadata of `layers` (their blocks, oldest first), from
/// their changesets.
pub fn write_meta(path: &Path, layers: &[Layer]) -> Result<(), Box<dyn Error>> {
    let read = |blocks: &Layer| -> Result<Changeset, Box<dyn Error>> {
        Ok(serde_json::from_slice(&fs::read(changeset(&blocks.path))?)?)
    };
    let changesets = layers.iter().map(read).collect::<Result<Vec<_>, _>>()?;
    let lens = layers.iter().map(|blocks| blocks.len() as u64);
    let layers: Vec<_> = lens.zip(&changesets).collect();
    write_aside(path, |f| Ok(picobox_image::write_meta(&layers, BufWriter::new(f))?))
}

/// Write the layer `write` writes, its blocks to `blocks` and its
/// changeset beside them, the changeset first: blocks there are a layer
/// converted.
fn convert(
    blocks: &Path,
    write: impl FnOnce(&mut File) -> Result<Changeset, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    write_aside(blocks, |f| {
        let json = serde_json::to_vec(&write(f)?)?;
        write_aside(&changeset(blocks), |f| Ok(f.write_all(&json)?))
    })
}

/// Our layer of the layer `descriptor` names, mapped, converted unless
/// already there: under a lock on its blob, so that runs at once (two
/// trials of a new image) convert it once.
fn layer(data: &Path, descriptor: &Value) -> Result<Layer, Box<dyn Error>> {
    let hex = sha256_hex(digest(descriptor)?)?;
    let path = converted(data, hex);
    if !path.exists() {
        let gone = || format!("layer {hex} gone: pull the image again (or load its build)");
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
    Ok(Layer::open(&path)?)
}

/// Where our layer is kept, for this pbox's init.
fn ours_path(data: &Path) -> PathBuf {
    meta_path(data, &format!("ours-{:016x}", crate::INIT_DIGEST))
}

/// Where this build's kernel is kept (`picobox_host::kernel`), by its digest.
pub(crate) fn kernel_path(data: &Path) -> PathBuf {
    data.join("kernel").join(crate::KERNEL_DIGEST)
}

/// Our layer over every image (`import::ours`), mapped, written unless
/// already there: kept under `META`, so a change to it makes the metadata again,
/// and no image's layer is converted again for it.
pub fn ours(data: &Path) -> Result<Layer, Box<dyn Error>> {
    let path = ours_path(data);
    fs::create_dir_all(converted(data, ""))?;
    fs::create_dir_all(meta_path(data, ""))?;
    if !path.exists() {
        convert(&path, |f| Ok(import::ours(f)?))?;
    }
    Ok(Layer::open(&path)?)
}

/// `pbox gc`, the one way anything in the store is deleted: first the
/// names `images` go (none goes, nor anything else, if one isn't there);
/// then what the names left reach at the current versions stays (their
/// manifests, configs, and layers as pulled, our layers of them, their
/// metadata, and our layer), but with `blobs` a layer's blob once it is
/// converted (its changeset holds all the metadata needs); all else in
/// the current versions' oci/, layers/, and meta/ goes: what no name
/// reaches (an image forgotten, a pull killed part way), and the files a
/// killed write left (`write_aside`'s, of a process gone). Older versions'
/// directories, and tree/ (the metadata's from before a later change), go whole, but only
/// with no `images`: they are every image's, not those names'; so do other
/// builds' kernels (`kernel_path`), which are no image's. Under the names'
/// lock, so nothing gc takes is named meanwhile (a pull at once
/// fetches again: `pull`); a
/// blob a conversion holds the lock of (`layer`) stays, and so does what
/// no name reached before this gc, written within `GRACE`. Returns each path
/// that goes and its size on disk, removed (and the names forgotten)
/// unless `dry_run`.
pub fn gc(
    data: &Path,
    images: &[&str],
    dry_run: bool,
    blobs: bool,
) -> Result<Vec<(PathBuf, u64)>, Box<dyn Error>> {
    let _lock = lock_names(data)?;
    let mut names = names(data)?;
    let named = reached(data, &names, false)?;
    for image in images {
        let image = qualified(image)?;
        let before = names.len();
        names.retain(|(name, _)| *name != image);
        if names.len() == before {
            return Err(format!("no image {image}").into());
        }
    }
    let dirs = [data.join("oci/blobs"), blob(data, ""), converted(data, ""), meta_path(data, "")];
    let ours = ours_path(data);
    let mut keep: HashSet<PathBuf> = [
        data.join("oci/names"),
        data.join("oci/names.lock"),
        changeset(&ours),
        ours,
        kernel_path(data),
    ]
    .into();
    keep.extend(reached(data, &names, blobs)?);
    let young_since = SystemTime::now() - GRACE;
    let keeps = |path: &Path| -> io::Result<bool> {
        if keep.contains(path) || writing(path) {
            return Ok(true);
        }
        // What a name reached until now goes at once, however young, so an
        // eviction frees its disk (a write of the same digest meanwhile
        // finds it gone when it names it, as an old one's would).
        if named.contains(path) {
            return Ok(false);
        }
        Ok(fs::symlink_metadata(path)?.modified()? > young_since)
    };
    let (mut gone, mut locks) = (Vec::new(), Vec::new());
    // Another build's kernel goes: a VM keeps its mapping, a process its
    // open file, and a checkpoint maps the reader's own kernel.
    let roots = if images.is_empty() {
        ["oci", "layers", "tree", "meta", "kernel"].map(|dir| data.join(dir)).to_vec()
    } else {
        vec![data.join("oci"), converted(data, ""), meta_path(data, "")]
    };
    for root in roots {
        if let Some(entries) = if_there(fs::read_dir(root))? {
            sweep(entries, &dirs, &keeps, &mut gone, &mut locks)?;
        }
    }
    // Environments' and snapshots' API sockets no server listens on,
    // and records whose servers have gone (`env::listed`): one killed, as
    // `--end-with`'s are, can't remove its own.
    if images.is_empty()
        && let Some(entries) = if_there(fs::read_dir(data.join("run")))?
    {
        for entry in entries {
            let path = entry?.path();
            let kind = path.extension().and_then(|kind| kind.to_str());
            let stale = match kind {
                Some("sock" | "snap") => crate::env::stale(&path),
                Some("json") => crate::env::listed(&path).is_none(),
                _ => false,
            };
            if stale {
                gone.push((path, 0));
            }
        }
    }
    if dry_run {
        return Ok(gone);
    }
    // The names first: a gc stopped part way leaves no name whose files went.
    if !images.is_empty() {
        write_names(data, &names)?;
    }
    for (path, _) in &gone {
        let removed = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        match removed {
            // A record or socket its server removed since, as it stopped.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            removed => removed?,
        }
    }
    Ok(gone)
}

/// The files `names` reach: each manifest, its metadata, its layers as
/// pulled and ours, and its config; with `blobs`, not a converted layer's
/// blob.
fn reached(
    data: &Path,
    names: &[(String, String)],
    blobs: bool,
) -> Result<HashSet<PathBuf>, Box<dyn Error>> {
    let mut reached = HashSet::new();
    for (_, hex) in names {
        reached.extend([blob(data, hex), meta_path(data, hex)]);
        for named in named(data, hex)?.unwrap_or_default() {
            let blocks = converted(data, &named);
            // A config has no blocks: its blob always stays.
            if !(blobs && blocks.exists()) {
                reached.insert(blob(data, &named));
            }
            reached.extend([changeset(&blocks), blocks]);
        }
    }
    Ok(reached)
}

/// Into `gone`, with its size on disk, each of `entries` that isn't one of
/// `dirs` (which it sweeps in turn), one `keeps` says stays, or a file whose lock
/// another holds (a layer's blob, while it is converted: `layer`); into
/// `locks`, each one's lock, held until it is removed.
fn sweep(
    entries: fs::ReadDir,
    dirs: &[PathBuf],
    keeps: &dyn Fn(&Path) -> io::Result<bool>,
    gone: &mut Vec<(PathBuf, u64)>,
    locks: &mut Vec<File>,
) -> io::Result<()> {
    for entry in entries {
        let path = entry?.path();
        if dirs.contains(&path) {
            sweep(fs::read_dir(&path)?, dirs, keeps, gone, locks)?;
        } else if !keeps(&path)? {
            let lock = File::open(&path)?;
            match lock.try_lock() {
                Ok(()) => locks.push(lock),
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            gone.push((path.clone(), disk_size(&path)?));
        }
    }
    Ok(())
}

/// Whether `path` is a file `write_aside` is writing (`.tmp<pid>-<n>`, its
/// process alive).
fn writing(path: &Path) -> bool {
    let name = path.file_name().unwrap().to_string_lossy();
    let Some((_, tmp)) = name.rsplit_once(".tmp") else { return false };
    let pid = tmp.split_once('-').and_then(|(pid, _)| pid.parse::<u32>().ok());
    pid.is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
}

/// The bytes `path` takes on disk, a directory's all its files'.
fn disk_size(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut size = fs::symlink_metadata(path)?.blocks() * 512;
    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            size += disk_size(&entry?.path())?;
        }
    }
    Ok(size)
}

/// `result`, with None for a file that isn't there.
pub(crate) fn if_there<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oci::{complete, here, sha256};
    use serde_json::json;

    /// A manifest of `layers` and `config` (each a blob's hex).
    fn manifest(layers: &[&str], config: &str) -> Value {
        let layers: Vec<Value> =
            layers.iter().map(|h| json!({ "digest": format!("sha256:{h}") })).collect();
        json!({"layers": layers, "config": { "digest": format!("sha256:{config}") }})
    }

    /// A layer converted is here though its blob is gone: a pinned pull of
    /// an image whose layers are all ours stays offline (this digest isn't on
    /// Docker Hub), and one sharing a layer with it fetches only the layer
    /// neither has (the one not `here`).
    #[test]
    fn converted_layers_need_no_blob() {
        let data = std::env::temp_dir().join(format!("pbox-converted-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap(); // makes the versions' directories
        let config = sha256(b"{}");
        fs::write(blob(&data, &config), b"{}").unwrap();
        let (shared, own, other) = (sha256(b"shared"), sha256(b"own"), sha256(b"other"));
        for hex in [&shared, &own] {
            fs::write(converted(&data, hex), b"").unwrap();
        }
        let first = serde_json::to_vec(&manifest(&[&shared, &own], &config)).unwrap();
        let hex = sha256(&first);
        fs::write(blob(&data, &hex), &first).unwrap();
        assert_eq!(pull(&data, &format!("busybox@sha256:{hex}")).unwrap(), hex);
        assert!(here(&data, &shared) && !here(&data, &other));
        fs::remove_dir_all(&data).unwrap();
    }

    /// `path` last written before `GRACE`, so a gc may take it.
    fn aged(path: &Path) {
        let then = SystemTime::now() - GRACE - Duration::from_secs(60);
        File::open(path).unwrap().set_modified(then).unwrap();
    }

    /// `gc` of an image frees exactly what no other image needs: its name,
    /// manifest, metadata, and the layer it alone has, as pulled and ours, not
    /// the layer and config they share; a dry run first forgets nothing and
    /// removes nothing. A name not there fails it, doing nothing.
    #[test]
    fn gc_of_an_image_frees_its_own() {
        let data = std::env::temp_dir().join(format!("pbox-remove-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap(); // makes the versions' directories
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            hex
        };
        let layer = |bytes: &[u8]| {
            let hex = store(bytes);
            fs::write(converted(&data, &hex), b"").unwrap();
            fs::write(changeset(&converted(&data, &hex)), b"").unwrap();
            hex
        };
        let (shared, own, config) = (layer(b"shared"), layer(b"own"), store(b"config"));
        let manifest = |layers: &[&str]| {
            let hex = store(&serde_json::to_vec(&manifest(layers, &config)).unwrap());
            pull(&data, &format!("busybox@sha256:{hex}")).unwrap(); // here: names it
            fs::write(meta_path(&data, &hex), b"").unwrap();
            hex
        };
        let (gone, kept) = (manifest(&[&shared, &own]), manifest(&[&shared]));
        let pinned = |hex: &str| format!("busybox@sha256:{hex}");
        let own_blocks = converted(&data, &own);
        let mut goes = [blob(&data, &gone), meta_path(&data, &gone), blob(&data, &own)].to_vec();
        goes.extend([changeset(&own_blocks), own_blocks]);
        goes.sort();
        let swept = |dry_run| {
            let gone = gc(&data, &[&pinned(&gone)], dry_run, false).unwrap();
            let mut gone: Vec<PathBuf> = gone.into_iter().map(|g| g.0).collect();
            gone.sort();
            gone
        };
        assert_eq!(swept(true), goes);
        assert!(goes.iter().all(|path| path.exists()), "a dry run removed a file");
        assert_eq!(resolve(&data, &pinned(&gone)).unwrap(), Some(gone.clone()));
        assert_eq!(swept(false), goes);
        assert!(goes.iter().all(|path| !path.exists()));
        assert!(meta_path(&data, &kept).exists() && converted(&data, &shared).exists());
        assert!(complete(&data, &kept).unwrap());
        assert_eq!(resolve(&data, &pinned(&gone)).unwrap(), None);
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A name not there (now `gone`) fails the gc, the names before it kept.
        assert!(gc(&data, &[&pinned(&kept), &pinned(&gone)], false, false).is_err());
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A pull that found a layer here which is then evicted (as pulled
        // and ours) fetches again.
        fs::remove_file(blob(&data, &shared)).unwrap();
        fs::remove_file(converted(&data, &shared)).unwrap();
        assert!(!complete(&data, &kept).unwrap());
        fs::remove_dir_all(&data).unwrap();
    }

    /// With `blobs`, a named layer's blob goes once the layer is converted;
    /// an unconverted one's, and a config's, stay. A blob whose lock a
    /// conversion holds (`layer`) stays though no name reaches it, until
    /// the conversion lets go.
    #[test]
    fn gc_blobs_leaves_conversions_alone() {
        let data = std::env::temp_dir().join(format!("pbox-gc-blobs-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            hex
        };
        let (done, pending, config) = (store(b"done"), store(b"pending"), store(b"config"));
        let converting = store(b"converting");
        aged(&blob(&data, &converting));
        fs::write(converted(&data, &done), b"").unwrap();
        fs::write(changeset(&converted(&data, &done)), b"").unwrap();
        let named = store(&serde_json::to_vec(&manifest(&[&done, &pending], &config)).unwrap());
        pull(&data, &format!("busybox@sha256:{named}")).unwrap(); // here: names it
        let conversion = File::open(blob(&data, &converting)).unwrap();
        conversion.lock().unwrap();
        let paths = |gone: Vec<(PathBuf, u64)>| gone.into_iter().map(|g| g.0).collect::<Vec<_>>();
        assert_eq!(paths(gc(&data, &[], false, true).unwrap()), [blob(&data, &done)]);
        assert!(complete(&data, &named).unwrap());
        drop(conversion);
        assert_eq!(paths(gc(&data, &[], false, true).unwrap()), [blob(&data, &converting)]);
        assert!([&named, &pending, &config].iter().all(|hex| blob(&data, hex).exists()));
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
                scope.spawn(|| layer(&data, &descriptor).map(drop).map_err(|e| e.to_string()));
            std::thread::sleep(std::time::Duration::from_millis(100)); // it waits on the lock
            fs::remove_file(blob(&data, &hex)).unwrap();
            drop(sweep);
            conversion.join().unwrap()
        });
        let why = waited.unwrap_err();
        assert!(why.contains("pull the image again"), "{why}");
        assert!(!converted(&data, &hex).exists());
        fs::remove_dir_all(&data).unwrap();
    }

    /// `pbox gc` keeps what the names reach at the current versions and
    /// removes the rest: an older version's directory, an image no name
    /// has, another build's kernel, and a killed write's file, but not a
    /// live one's nor this build's kernel; a dry run removes nothing.
    /// Each stays until `GRACE` has passed since it was written: a build's
    /// layer is stored before its step names it.
    #[test]
    fn gc_keeps_what_the_names_reach() {
        let data = std::env::temp_dir().join(format!("pbox-gc-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            hex
        };
        let (layer, config, unnamed) = (store(b"layer"), store(b"config"), store(b"unnamed"));
        for hex in [&layer, &unnamed] {
            fs::write(converted(&data, hex), b"").unwrap();
            fs::write(changeset(&converted(&data, hex)), b"").unwrap();
        }
        let named = store(&serde_json::to_vec(&manifest(&[&layer], &config)).unwrap());
        pull(&data, &format!("busybox@sha256:{named}")).unwrap(); // here: names it
        fs::write(meta_path(&data, &named), b"").unwrap();
        let old = [data.join("layers/1"), data.join("meta/1.2")];
        for dir in &old {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(&named), b"old").unwrap();
        }
        let killed = converted(&data, &format!("{layer}.tmp{}-0", u32::MAX));
        let live = converted(&data, &format!("{layer}.tmp{}-0", process::id()));
        fs::write(&killed, b"").unwrap();
        fs::write(&live, b"").unwrap();
        let stale_kernel = data.join("kernel/0123456789abcdef");
        let ours_kernel = kernel_path(&data);
        fs::create_dir_all(data.join("kernel")).unwrap();
        fs::write(&stale_kernel, b"kernel").unwrap();
        fs::write(&ours_kernel, b"kernel").unwrap();
        let mut goes: Vec<PathBuf> = old.into();
        let unnamed_blocks = converted(&data, &unnamed);
        goes.extend([blob(&data, &unnamed), changeset(&unnamed_blocks), unnamed_blocks, killed]);
        goes.push(stale_kernel);
        goes.sort();
        assert!(gc(&data, &[], false, false).unwrap().is_empty(), "a young file went");
        goes.iter().for_each(|path| aged(path));
        let mut gone: Vec<PathBuf> =
            gc(&data, &[], true, false).unwrap().into_iter().map(|g| g.0).collect();
        gone.sort();
        assert_eq!(gone, goes);
        assert!(goes.iter().all(|path| path.exists()), "a dry run removes nothing");
        gc(&data, &[], false, false).unwrap();
        assert!(goes.iter().all(|path| !path.exists()));
        let kept = [blob(&data, &named), blob(&data, &config), blob(&data, &layer)];
        assert!(kept.iter().all(|path| path.exists()));
        assert!(converted(&data, &layer).exists() && meta_path(&data, &named).exists());
        assert!(changeset(&converted(&data, &layer)).exists());
        assert!(ours_path(&data).exists() && live.exists() && ours_kernel.exists());
        assert!(complete(&data, &named).unwrap());
        fs::remove_dir_all(&data).unwrap();
    }

    /// The sources each cached format comes from, by their digest: a
    /// change to one fails this until its version is bumped (or, for a
    /// change that writes the same bytes, the digest is pinned anew).
    #[test]
    fn a_format_change_bumps_its_version() {
        let digest = |sources: &[&str]| sha256(sources.concat().as_bytes())[..16].to_owned();
        // A layer's blocks and changeset: the kernel's format is not here,
        // so a change to it makes the metadata again, converting no layer.
        let layer =
            [include_str!("../../picobox-image/src/builder.rs"), include_str!("oci/import.rs")];
        // import.rs too: our layer is kept under META (`ours`), so a change
        // to it alone needs `META`'s bump, not `CHANGESET`'s.
        let meta = [
            include_str!("../../picobox-image/src/lib.rs"),
            include_str!("../../picobox-image/src/meta.rs"),
            include_str!("../../picobox-image/src/merge.rs"),
            include_str!("oci/import.rs"),
        ];
        assert_eq!((CHANGESET, digest(&layer).as_str()), (15, "cdfce730a846f6a1"));
        assert_eq!((META, digest(&meta).as_str()), (37, "880ed424f5185849"));
    }
}
