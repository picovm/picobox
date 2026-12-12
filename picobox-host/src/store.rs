//! The data directory (`data_dir`): images pulled from their registries,
//! each file as the registry serves it and named by its digest, and our
//! layers converted from them (each layer once, whatever images share it),
//! with each image's metadata, which merges its layers' changesets, made from
//! them alone (no blob read). A pull or load converts a layer as it reads
//! it, keeping its blob only if the converter refuses it, and a
//! build or `pbox image` once its tar is written (`store_tar`), so a
//! `CHANGESET` bump means pulling (or loading) each image again, a
//! build's RUN layer made again from its journal (a COPY's from the
//! context, a `pbox image` one gone); a blob still here (one
//! stored when blobs were kept, until `pbox gc --blobs`) converts again from it. A
//! `META` bump needs no blob.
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
//! builds/cache/<b>/<key>/  a step cached by the build <b> (`step_cache`):
//!                          `entry`, a RUN's journal index, layer and size
//!                          and its `journal`, or a COPY's layer and size
//! builds/failed/<build>/   a failed build's record; `gc` keeps the
//!                          records as they are
//! ```
//!
//! oci/ is the OCI image format's, kept by `oci`; the rest is ours, here.
//!
//! Every `pbox` shares the store, so each file is written aside and linked
//! into place unless one is there (`install`): no reader, or pull at once,
//! sees one partly written, nor a file it maps replaced; and
//! the names, which every pull changes, are changed under a lock
//! (names.lock), held only for that and for `gc`. A version
//! is a directory, so `gc` removes an older one's files at once.

use crate::ImageFile;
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
/// a build, pull or load stores blobs before naming them (images.md).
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
/// `gc` leaves while it is young (`GRACE`: each write keeps it so) or
/// locked (`create_aside`).
pub(crate) fn aside(path: &Path) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut tmp = OsString::from(path);
    tmp.push(format!(".tmp{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    tmp.into()
}

/// A new file beside `path` of this writer's alone (`aside`), locked as
/// long as it is open, so `gc` leaves it however long since its last
/// write (a pull stalled on its registry).
pub(crate) fn create_aside(path: &Path) -> io::Result<(PathBuf, File)> {
    let tmp = aside(path);
    let file = File::create(&tmp)?;
    file.lock()?;
    Ok((tmp, file))
}

/// Write `path` with `write`, into a file of this writer's alone beside it
/// (`create_aside`) and then put in place (`install`).
pub(crate) fn write_aside(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let (tmp, mut file) = create_aside(path)?;
    // A write that fails part way (a layer that can't be converted)
    // leaves no file beside its place.
    if let Err(e) = write(&mut file) {
        fs::remove_file(&tmp)?;
        return Err(e);
    }
    Ok(install(&tmp, path)?)
}

/// Link the file at `tmp` at `path`, unless one is there, and remove `tmp`.
/// Every path so written is named by what it holds (a digest, a version),
/// so one there has these bytes; it stays, as a VM may map it (a rename
/// over it left that mapping's file deleted), made young as a write makes
/// it (`GRACE`), before the link, so one a gc takes after the touch is
/// linked again (one taken by a gc that saw it old is gone, as with a
/// rename, and `name_stored` says so). `tmp` goes whatever fails.
pub(crate) fn install(tmp: &Path, path: &Path) -> io::Result<()> {
    let touched = match if_there(File::open(path)) {
        Ok(Some(there)) => there.set_modified(SystemTime::now()),
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    };
    let linked = fs::hard_link(tmp, path);
    fs::remove_file(tmp)?;
    touched?;
    match linked {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        linked => linked,
    }
}

/// An image in the store: its manifest's digest (hex) and our files of
/// it, mapped (`layers`).
pub type Stored = (String, Vec<ImageFile>);

/// The image `reference`: pulled and converted on first use.
pub fn image(data: &Path, reference: &str) -> Result<Stored, Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    let layers = layers(data, &hex)?;
    Ok((hex, layers))
}

/// `image`, if `reference` is here and its layers converted
/// (`converted_layers`): `pbox`'s, which pulls and converts nothing
/// (`pbox-images` does: running.md).
pub fn local(data: &Path, reference: &str) -> Result<Option<Stored>, Box<dyn Error>> {
    let Some(hex) = resolve(data, reference)? else { return Ok(None) };
    Ok(converted_layers(data, &hex)?.map(|layers| (hex, layers)))
}

/// What conversion writes, a layer's blocks and its changeset: bump it
/// when that changes, since layers are kept under it; every image is then
/// pulled or loaded again, but for a layer whose blob is still here.
const CHANGESET: u32 = 15;

/// What `write_meta` writes: bump it when that changes (the kernel's
/// format), since the metadata is kept under it (and `CHANGESET`, as they are
/// made of the changesets); it converts no layer.
const META: u32 = 39;

/// The blocks of the layer blob `hex`.
pub fn layer_path(data: &Path, hex: &str) -> PathBuf {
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
/// them (`converted_layers`), its layers converted first unless already
/// there, a thread each.
pub fn layers(data: &Path, hex: &str) -> Result<Vec<ImageFile>, Box<dyn Error>> {
    if let Some(files) = converted_layers(data, hex)? {
        return Ok(files);
    }
    let manifest: Value = serde_json::from_slice(&fs::read(blob(data, hex))?)?;
    let descriptors = manifest["layers"].as_array().ok_or("manifest without layers")?;
    // An error as a String: a Box<dyn Error> can't cross threads.
    let convert = |descriptor| convert_layer(data, descriptor).map_err(|e| e.to_string());
    thread::scope(|s| {
        let threads: Vec<_> = descriptors.iter().map(|d| s.spawn(move || convert(d))).collect();
        threads.into_iter().try_for_each(|thread| thread.join().unwrap())
    })?;
    Ok(converted_layers(data, hex)?.ok_or("a layer converted is gone")?)
}

/// Our files of the image of manifest `hex`, mapped, as a VM boots from
/// them: its layers' blocks, oldest first, then ours (`import::ours`), then
/// its metadata (last, as the VMM lays them out in the guest), ours and
/// the metadata made unless already there; None if a layer isn't converted
/// (`layers` converts it).
pub fn converted_layers(data: &Path, hex: &str) -> Result<Option<Vec<ImageFile>>, Box<dyn Error>> {
    let manifest: Value = serde_json::from_slice(&fs::read(blob(data, hex))?)?;
    // First: it makes the versions' directories.
    let ours = ours(data)?;
    let descriptors = manifest["layers"].as_array().ok_or("manifest without layers")?;
    let mut files = Vec::with_capacity(descriptors.len() + 2);
    for descriptor in descriptors {
        let blocks = layer_path(data, sha256_hex(digest(descriptor)?)?);
        let Some(layer) = if_there(ImageFile::open(&blocks))? else { return Ok(None) };
        files.push(layer);
    }
    files.push(ours);
    let meta = meta_path(data, hex);
    if !meta.exists() {
        write_meta(&meta, &files)?;
    }
    files.push(ImageFile::open(&meta)?);
    Ok(Some(files))
}

/// The image of manifest `hex`'s layers (`converted_layers`), or an error
/// saying to pull it: a replay's or a restore's, which names it by its
/// digest alone, so `pbox` pulls nothing for it.
pub fn local_layers(data: &Path, hex: &str) -> Result<Vec<ImageFile>, Box<dyn Error>> {
    let pull_it = |why| format!("image sha256:{hex} (pbox pull it): {why}");
    let layers = converted_layers(data, hex).map_err(pull_it)?;
    Ok(layers.ok_or_else(|| pull_it("a layer not converted".into()))?)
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
    write_aside(path, |f| Ok(picobox_image::write_meta(&layers, BufWriter::new(f))?))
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

/// Where our layer is kept, for this pbox's init.
fn ours_path(data: &Path) -> PathBuf {
    meta_path(data, &format!("ours-{:016x}", crate::INIT_DIGEST))
}

/// Where this build's kernel is kept (`picobox_host::kernel`), by its digest.
pub(crate) fn kernel_path(data: &Path) -> PathBuf {
    data.join("kernel").join(crate::KERNEL_DIGEST)
}

/// Where `pbox build` caches its steps, this build's own, by its
/// kernel's and init's digests: another kernel or init replays a RUN's
/// journal otherwise, or can't read it (one from before the boot seed's
/// removal from `Boot` panicked a replay).
pub(crate) fn step_cache(data: &Path) -> PathBuf {
    let build = format!("{}-{:016x}", crate::KERNEL_DIGEST, crate::INIT_DIGEST);
    data.join("builds/cache").join(build)
}

/// Our layer over every image (`import::ours`), mapped, written unless
/// already there: kept under `META`, so a change to it makes the metadata again,
/// and no image's layer is converted again for it.
pub fn ours(data: &Path) -> Result<ImageFile, Box<dyn Error>> {
    let path = ours_path(data);
    fs::create_dir_all(layer_path(data, ""))?;
    fs::create_dir_all(meta_path(data, ""))?;
    if !path.exists() {
        convert(&path, |f| Ok(import::ours(f)?))?;
    }
    Ok(ImageFile::open(&path)?)
}

/// `pbox gc`, the one way anything in the store is deleted: first the
/// names `images` go (none goes, nor anything else, if one isn't there);
/// then what the names left reach at the current versions stays (their
/// manifests, configs, and layers as pulled, our layers of them, their
/// metadata, and our layer), but with `blobs` a layer's blob once it is
/// converted (its changeset holds all the metadata needs); all else in
/// the current versions' oci/, layers/, and meta/ goes: what no name
/// reaches (an image forgotten, a pull killed part way), and the files a
/// killed write left (`write_aside`'s). Older versions'
/// directories, and tree/ (the metadata's old place), go whole, but only
/// with no `images`: they are every image's, not those names'; so do other
/// builds' kernels (`kernel_path`) and step caches (`step_cache`), which
/// are no image's. Under the names' lock, so nothing gc takes is named
/// meanwhile (a pull at once fetches again: `pull`); a blob a conversion
/// holds the lock of (`layer`) stays, and so does what no name reached
/// before this gc, written within `GRACE`. Returns each path that goes
/// and its size on disk, removed (and the names forgotten) unless
/// `dry_run`.
pub fn gc(
    data: &Path,
    images: &[&str],
    dry_run: bool,
    blobs: bool,
) -> Result<Vec<(PathBuf, u64)>, Box<dyn Error>> {
    let _lock = lock_names(data)?;
    let mut names = names(data)?;
    let mut forgotten = Vec::new();
    for image in images {
        let image = qualified(image)?;
        let (gone, kept): (Vec<_>, _) = names.into_iter().partition(|(name, _)| *name == image);
        if gone.is_empty() {
            return Err(format!("no image {image}").into());
        }
        forgotten.extend(gone);
        names = kept;
    }
    let dirs = [data.join("oci/blobs"), blob(data, ""), layer_path(data, ""), meta_path(data, "")];
    let ours = ours_path(data);
    let mut keep: HashSet<PathBuf> = [
        data.join("oci/names"),
        data.join("oci/names.lock"),
        changeset(&ours),
        ours,
        kernel_path(data),
        step_cache(data),
    ]
    .into();
    let (reach, freed) = reached(data, &names, blobs)?;
    keep.extend(reach);
    // What a name reached until now goes at once, however young, so an
    // eviction frees its disk: an image forgotten, a blob `blobs` frees.
    let (mut goes_now, _) = reached(data, &forgotten, false)?;
    goes_now.extend(freed);
    let young_since = SystemTime::now() - GRACE;
    let keeps = |path: &Path| -> io::Result<bool> {
        if keep.contains(path) {
            return Ok(true);
        }
        if goes_now.contains(path) {
            return Ok(false);
        }
        Ok(fs::symlink_metadata(path)?.modified()? > young_since)
    };
    // The names first: a gc stopped part way leaves no name whose files went.
    if !dry_run && !images.is_empty() {
        write_names(data, &names)?;
    }
    let mut gone = Vec::new();
    // Another build's kernel goes: a VM keeps its mapping, a process its
    // open file, and a checkpoint maps the reader's own kernel. So does
    // its step cache (a build of it at once writes within `GRACE`).
    let roots = if images.is_empty() {
        ["oci", "layers", "tree", "meta", "kernel", "builds/cache"]
            .map(|dir| data.join(dir))
            .to_vec()
    } else {
        vec![data.join("oci"), layer_path(data, ""), meta_path(data, "")]
    };
    for root in roots {
        if let Some(entries) = if_there(fs::read_dir(root))? {
            sweep(entries, &dirs, &keeps, dry_run, &mut gone)?;
        }
    }
    // Environments' and snapshots' files whose servers have gone.
    if images.is_empty() {
        for path in crate::env::gone(data)? {
            if !dry_run {
                remove(&path)?;
            }
            gone.push((path, 0));
        }
    }
    Ok(gone)
}

/// Remove the file or directory `path`, if it is still there (a record or
/// socket its server removed since, as it stopped).
fn remove(path: &Path) -> io::Result<()> {
    let removed = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// The files `names` reach: each manifest, its metadata, its layers as
/// pulled and ours, and its config; with `blobs`, a converted layer's blob
/// apart, in the second set.
fn reached(
    data: &Path,
    names: &[(String, String)],
    blobs: bool,
) -> Result<(HashSet<PathBuf>, HashSet<PathBuf>), Box<dyn Error>> {
    let (mut reached, mut freed) = (HashSet::new(), HashSet::new());
    for (_, hex) in names {
        reached.extend([blob(data, hex), meta_path(data, hex)]);
        for named in named(data, hex)?.unwrap_or_default() {
            let blocks = layer_path(data, &named);
            // A config has no blocks: its blob always stays.
            if blobs && blocks.exists() {
                freed.insert(blob(data, &named));
            } else {
                reached.insert(blob(data, &named));
            }
            reached.extend([changeset(&blocks), blocks]);
        }
    }
    Ok((reached, freed))
}

/// Into `gone`, with its size on disk, each of `entries` that isn't one of
/// `dirs` (which it sweeps in turn), one `keeps` says stays, or a file whose lock
/// another holds (a layer's blob, while it is converted: `layer`), each
/// removed unless `dry_run`, its lock held until then, so a gc of more
/// files than its fd limit never holds more than one.
fn sweep(
    entries: fs::ReadDir,
    dirs: &[PathBuf],
    keeps: &dyn Fn(&Path) -> io::Result<bool>,
    dry_run: bool,
    gone: &mut Vec<(PathBuf, u64)>,
) -> io::Result<()> {
    for entry in entries {
        let path = entry?.path();
        if dirs.contains(&path) {
            sweep(fs::read_dir(&path)?, dirs, keeps, dry_run, gone)?;
        } else if !keeps(&path)? {
            let lock = File::open(&path)?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            gone.push((path.clone(), disk_size(&path)?));
            if !dry_run {
                remove(&path)?;
            }
        }
    }
    Ok(())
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
            fs::write(layer_path(&data, hex), b"").unwrap();
        }
        let first = serde_json::to_vec(&manifest(&[&shared, &own], &config)).unwrap();
        let hex = sha256(&first);
        fs::write(blob(&data, &hex), &first).unwrap();
        assert_eq!(pull(&data, &format!("busybox@sha256:{hex}")).unwrap(), hex);
        assert!(here(&data, &shared) && !here(&data, &other));
        fs::remove_dir_all(&data).unwrap();
    }

    /// An image named here with a layer not converted is not `pbox`'s to
    /// run (`local`: None, so a run has `pbox-images` pull it), nor to
    /// replay or restore (`local_layers`: an error saying to pull it).
    #[test]
    fn a_layer_not_converted_is_not_local() {
        let data = std::env::temp_dir().join(format!("pbox-local-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap(); // makes the versions' directories
        let (converted_hex, blob_hex) = (sha256(b"converted"), sha256(b"blob"));
        fs::write(layer_path(&data, &converted_hex), b"blocks").unwrap(); // mapped: not empty
        fs::write(blob(&data, &blob_hex), b"blob").unwrap();
        let bytes = serde_json::to_vec(&manifest(&[&converted_hex, &blob_hex], "")).unwrap();
        let hex = sha256(&bytes);
        fs::write(blob(&data, &hex), &bytes).unwrap();
        write_names(&data, &[("localhost/half:latest".into(), hex.clone())]).unwrap();
        assert!(converted_layers(&data, &hex).unwrap().is_none());
        assert!(local(&data, "localhost/half").unwrap().is_none());
        let error = local_layers(&data, &hex).err().unwrap().to_string();
        assert!(error.contains("(pbox pull it): a layer not converted"), "{error}");
        fs::remove_dir_all(&data).unwrap();
    }

    /// `path` last written before `GRACE`, so a gc may take it.
    fn aged(path: &Path) {
        let then = SystemTime::now() - GRACE - Duration::from_secs(60);
        File::open(path).unwrap().set_modified(then).unwrap();
    }

    /// A write aside that has written nothing for longer than `GRACE` (a
    /// pull stalled on its registry) is still its writer's: a gc meanwhile
    /// leaves its file, and the write then goes in place.
    #[test]
    fn gc_leaves_a_write_in_progress() {
        let data = std::env::temp_dir().join(format!("pbox-stalled-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let path = blob(&data, &sha256(b"stalled"));
        write_aside(&path, |f| {
            f.write_all(b"stalled")?;
            let tmp = fs::read_dir(path.parent().unwrap())?.next().unwrap()?.path();
            aged(&tmp);
            let gone = gc(&data, &[], false, false)?;
            assert!(gone.iter().all(|(gone, _)| *gone != tmp), "gc took {}", tmp.display());
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"stalled");
        fs::remove_dir_all(&data).unwrap();
    }

    /// A gc of more files than this process may have open at once (old
    /// writes left by killed pulls, say) removes them all: in a process of
    /// its own, the test binary again, its fd limit 64.
    #[test]
    fn gc_of_more_files_than_fds() {
        const ALONE: &str = "PBOX_TEST_FEW_FDS";
        if std::env::var_os(ALONE).is_none() {
            let test = "store::tests::gc_of_more_files_than_fds";
            let mut alone = std::process::Command::new(std::env::current_exe().unwrap());
            let ran = alone.args(["--exact", test]).env(ALONE, "1").output().unwrap();
            let said = String::from_utf8_lossy(&ran.stdout);
            assert!(ran.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let few = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
        // SAFETY: the kernel reads `few`.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &few) }, 0);
        let data = std::env::temp_dir().join(format!("pbox-few-fds-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let left: Vec<PathBuf> = (0..200).map(|n| blob(&data, &format!("{n}.tmp1-{n}"))).collect();
        for file in &left {
            fs::write(file, b"").unwrap();
            aged(file);
        }
        let gone = gc(&data, &[], false, false).unwrap();
        assert_eq!(gone.len(), left.len());
        assert!(left.iter().all(|file| !file.exists()));
        fs::remove_dir_all(&data).unwrap();
    }

    /// A file written again where one is (two runs storing the kernel at
    /// once, or a layer or metadata) is left as it is, the same inode, as
    /// a VM may map it (a rename over it left its mapping's file deleted),
    /// but young again, as a write makes it; and nothing is left aside.
    #[test]
    fn a_write_keeps_the_file_there() {
        use std::os::unix::fs::MetadataExt;
        let data = std::env::temp_dir().join(format!("pbox-aside-{}", process::id()));
        fs::create_dir_all(&data).unwrap();
        let path = data.join("kernel");
        write_aside(&path, |f| Ok(f.write_all(b"bytes")?)).unwrap();
        let mapped = File::open(&path).unwrap();
        aged(&path);
        write_aside(&path, |f| Ok(f.write_all(b"bytes")?)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), mapped.metadata().unwrap().ino());
        assert!(mapped.metadata().unwrap().modified().unwrap() > SystemTime::now() - GRACE);
        assert_eq!(fs::read_dir(&data).unwrap().count(), 1);
        fs::remove_dir_all(&data).unwrap();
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
            fs::write(layer_path(&data, &hex), b"").unwrap();
            fs::write(changeset(&layer_path(&data, &hex)), b"").unwrap();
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
        let own_blocks = layer_path(&data, &own);
        let mut goes = [blob(&data, &gone), meta_path(&data, &gone), blob(&data, &own)].to_vec();
        goes.extend([changeset(&own_blocks), own_blocks]);
        goes.sort();
        // Another build's kernel is no image's: only a bare gc sweeps it.
        let stale_kernel = data.join("kernel/0123456789abcdef");
        fs::create_dir_all(data.join("kernel")).unwrap();
        fs::write(&stale_kernel, b"kernel").unwrap();
        aged(&stale_kernel);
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
        assert!(meta_path(&data, &kept).exists() && layer_path(&data, &shared).exists());
        assert!(complete(&data, &kept).unwrap());
        assert_eq!(resolve(&data, &pinned(&gone)).unwrap(), None);
        assert!(stale_kernel.exists());
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A name not there (now `gone`) fails the gc, the names before it kept.
        assert!(gc(&data, &[&pinned(&kept), &pinned(&gone)], false, false).is_err());
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A pull that found a layer here which is then evicted (as pulled
        // and ours) fetches again.
        fs::remove_file(blob(&data, &shared)).unwrap();
        fs::remove_file(layer_path(&data, &shared)).unwrap();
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
        fs::write(layer_path(&data, &done), b"").unwrap();
        fs::write(changeset(&layer_path(&data, &done)), b"").unwrap();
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
            fs::write(layer_path(&data, hex), b"").unwrap();
            fs::write(changeset(&layer_path(&data, hex)), b"").unwrap();
        }
        let named = store(&serde_json::to_vec(&manifest(&[&layer], &config)).unwrap());
        pull(&data, &format!("busybox@sha256:{named}")).unwrap(); // here: names it
        fs::write(meta_path(&data, &named), b"").unwrap();
        let old = [data.join("layers/1"), data.join("meta/1.2")];
        for dir in &old {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(&named), b"old").unwrap();
        }
        let killed = layer_path(&data, &format!("{layer}.tmp{}-0", u32::MAX));
        let live = layer_path(&data, &format!("{layer}.tmp{}-0", process::id()));
        fs::write(&killed, b"").unwrap();
        fs::write(&live, b"").unwrap();
        let stale_kernel = data.join("kernel/0123456789abcdef");
        let ours_kernel = kernel_path(&data);
        fs::create_dir_all(data.join("kernel")).unwrap();
        fs::write(&stale_kernel, b"kernel").unwrap();
        fs::write(&ours_kernel, b"kernel").unwrap();
        // Another build's step cache goes whole.
        let other_build = data.join("builds/cache/0123456789abcdef-0123456789abcdef");
        fs::create_dir_all(other_build.join("key")).unwrap();
        let mut goes: Vec<PathBuf> = old.into();
        goes.push(other_build);
        let unnamed_blocks = layer_path(&data, &unnamed);
        goes.extend([blob(&data, &unnamed), changeset(&unnamed_blocks), unnamed_blocks, killed]);
        goes.push(stale_kernel);
        goes.sort();
        assert!(gc(&data, &[], false, false).unwrap().is_empty(), "a young file went");
        goes.iter().for_each(|path| aged(path));
        aged(&ours_kernel); // kept however old
        let mut gone: Vec<PathBuf> =
            gc(&data, &[], true, false).unwrap().into_iter().map(|g| g.0).collect();
        gone.sort();
        assert_eq!(gone, goes);
        assert!(goes.iter().all(|path| path.exists()), "a dry run removes nothing");
        gc(&data, &[], false, false).unwrap();
        assert!(goes.iter().all(|path| !path.exists()));
        let kept = [blob(&data, &named), blob(&data, &config), blob(&data, &layer)];
        assert!(kept.iter().all(|path| path.exists()));
        assert!(layer_path(&data, &layer).exists() && meta_path(&data, &named).exists());
        assert!(changeset(&layer_path(&data, &layer)).exists());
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
        assert_eq!((CHANGESET, digest(&layer).as_str()), (15, "e4389554383fbed2"));
        assert_eq!((META, digest(&meta).as_str()), (39, "559b5e0afddd0812"));
    }
}
