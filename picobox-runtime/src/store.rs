//! The data directory (`data_dir`): images as their registries serve them,
//! named by digest; our layers converted from them as they are pulled,
//! loaded or built (no layer's blob is kept), each once; and each image's
//! metadata, merged from its layers' changesets alone. A `CHANGESET` bump
//! means pulling each image again; a `META` bump needs no blob.
//!
//! ```text
//! oci/
//!   names                  a line per reference: it in full (docker.io/
//!                          library/busybox:musl), a space, and its
//!                          manifest's digest (hex)
//!   blobs/sha256/<hex>     manifests and configs, by their digest
//! layers/<c>/<hex>         the blocks of the layer blob <hex>, as
//!                          conversion version <c> (`CHANGESET`) writes them;
//!                          a built layer's <hex> is of these and its changeset
//! layers/<c>/<hex>.json    its changeset, written first, so blocks here
//!                          are a layer converted
//! meta/<c>.<t>/<hex>       the metadata of the image of manifest <hex>: its
//!                          layers merged (picobox-oci's `write_meta`),
//!                          as metadata version <t> (`META`) writes it
//! meta/<c>.<t>/ours-<i>    our layer over every image (picobox-oci's `ours`),
//!   and ours-<i>.json      kept under `META`, so a change to it makes
//!                          metadata again, converting no layer; and by
//!                          our init's digest <i> (`INIT_DIGEST`), whose
//!                          bytes alone change no metadata
//!                          (picobox-oci's `INIT_ROOM`)
//! kernel/<k>               the kernel of digest <k> (`KERNEL_DIGEST`),
//!                          which VMs map (`mapped::kernel`)
//! builds/cache/<b>/<key>/  a step cached by the build <b> (`step_cache`):
//!                          `entry`, a RUN's journal index, layer and size
//!                          and its `journal`, or a COPY's layer and size
//! builds/records/<build>/  a build’s journals, removed on success
//!                          (`picobox_oci::dockerfile`); `gc` keeps them as they are
//! ```
//!
//! oci/ is the OCI image format's, read by `image` and written by
//! picobox-oci; the rest is ours, here.
//!
//! Every `pbox` and `pbox-oci` shares the store, so each file is written aside and linked
//! into place unless one is there (`install`): no reader sees one partly
//! written, nor a file it maps replaced. The names change under a lock
//! (names.lock), held only for that and for `gc`. A version is a
//! directory, so `gc` removes an older one's files at once.

mod gc;
pub(crate) mod mapped;

pub use gc::gc;
pub use mapped::{layer_files, local_image, stored_files};

use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

pub use picobox_client::registry::{data_dir, if_there};

/// How long `gc` leaves a file no name reaches after it was last written:
/// a build, pull or load stores blobs before naming them (images.md).
pub const GRACE: Duration = Duration::from_secs(10 * 60);

/// Six random bytes in hex for an environment, snapshot or build name.
pub fn random_name() -> io::Result<String> {
    use std::fmt::Write;
    let mut bytes = [0; 6];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut name = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        write!(name, "{byte:02x}").unwrap();
    }
    Ok(name)
}

/// A name beside `path` of this writer's alone, `<path>.tmp<pid>-<n>`, which
/// `gc` leaves while it is young (`GRACE`: each write keeps it so) or
/// locked (`write_aside`).
pub fn aside(path: &Path) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut tmp = OsString::from(path);
    tmp.push(format!(".tmp{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    tmp.into()
}

/// Write `path` with `write`, into a file of this writer's alone beside it
/// (`aside`) and then put in place (`install`).
pub fn write_aside(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let tmp = aside(path);
    let mut file = File::create(&tmp)?;
    // Locked while open, so `gc` leaves it however long since its last
    // write (a pull stalled on its registry).
    file.lock()?;
    // A write that fails part way (a layer that can't be converted)
    // leaves no file beside its place.
    if let Err(e) = write(&mut file) {
        fs::remove_file(&tmp)?;
        return Err(e);
    }
    Ok(install(&tmp, path)?)
}

/// Link the file at `tmp` at `path`, unless one is there, and remove `tmp`.
/// Every path so written is named by what it holds, so one there has these
/// bytes; it stays, as a VM may map it, and is touched young (`GRACE`)
/// before the link, so one a gc takes after the touch is linked again.
/// `tmp` goes whatever fails.
pub fn install(tmp: &Path, path: &Path) -> io::Result<()> {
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

/// What conversion writes, a layer's blocks and its changeset: bump it
/// when that changes, since layers are kept under it; every image is then
/// pulled, loaded or built again (no layer's blob is kept).
const CHANGESET: u32 = 15;

/// What picobox-oci's `write_meta` writes: bump it when that changes (the kernel's
/// format), since the metadata is kept under it (and `CHANGESET`, as they are
/// made of the changesets); it converts no layer.
const META: u32 = 42;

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

/// Where our layer is kept, for this pbox's init.
pub fn ours_path(data: &Path) -> PathBuf {
    meta_path(data, &format!("ours-{:016x}", crate::INIT_DIGEST))
}

/// Where this build's kernel is kept (`mapped::kernel`), by its digest.
fn kernel_path(data: &Path) -> PathBuf {
    data.join("kernel").join(crate::KERNEL_DIGEST)
}

/// Where `pbox build` caches its steps, by its kernel's and init's
/// digests: another kernel or init replays a RUN's journal otherwise, or
/// can't read it; and by `CHANGESET`, as a built layer's digest is of its
/// converted form, which a RUN made again under another can't reproduce.
pub fn step_cache(data: &Path) -> PathBuf {
    let build = format!("{}-{:016x}-{CHANGESET}", crate::KERNEL_DIGEST, crate::INIT_DIGEST);
    data.join("builds/cache").join(build)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{blob, edit_names, is_complete, name, qualified, resolve, write_names};
    use serde_json::{Value, json};
    use std::io::Write;

    /// Our layer's files, placeholders (picobox-oci writes them), and the
    /// versions' directories.
    fn ours(data: &Path) {
        fs::create_dir_all(layer_path(data, "")).unwrap();
        fs::create_dir_all(meta_path(data, "")).unwrap();
        fs::write(changeset(&ours_path(data)), b"").unwrap();
        fs::write(ours_path(data), b"blocks").unwrap();
    }

    /// FNV-1a of `bytes`.
    fn fnv(bytes: &[u8]) -> u64 {
        let step = |hash: u64, &byte: &u8| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, step)
    }

    /// A stand-in for the sha256 of `bytes`, a blob's name: 64 hex digits,
    /// apart for apart bytes (nothing here checks a digest).
    fn sha256(bytes: &[u8]) -> String {
        format!("{:064x}", fnv(bytes))
    }

    /// Name manifest `hex` as a pinned pull of it, here already, does.
    fn name_pinned(data: &Path, hex: &str) {
        let pinned = qualified(&format!("busybox@sha256:{hex}")).unwrap();
        edit_names(data, |names| name(names, &pinned, hex)).unwrap();
    }

    /// A manifest of `layers` and `config` (each a blob's hex).
    fn manifest(layers: &[&str], config: &str) -> Value {
        let layers: Vec<Value> =
            layers.iter().map(|h| json!({ "digest": format!("sha256:{h}") })).collect();
        json!({"layers": layers, "config": { "digest": format!("sha256:{config}") }})
    }

    /// An image named here with a layer not converted, or without its
    /// metadata, is not `pbox`'s to run (`plan`: None, so a run has `pbox-oci` pull it), nor to
    /// replay or restore (`local_image`: an error saying to pull it).
    #[test]
    fn a_layer_not_converted_is_not_local() {
        let data = std::env::temp_dir().join(format!("pbox-local-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data);
        let (converted_hex, blob_hex) = (sha256(b"converted"), sha256(b"blob"));
        fs::write(layer_path(&data, &converted_hex), b"blocks").unwrap();
        fs::write(blob(&data, &blob_hex), b"blob").unwrap();
        let bytes = br#"{"created":"2030-01-01T00:00:00Z"}"#;
        let config = sha256(bytes);
        fs::write(blob(&data, &config), bytes).unwrap();
        let manifest = manifest(&[&converted_hex, &blob_hex], &config);
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let hex = sha256(&bytes);
        fs::write(blob(&data, &hex), &bytes).unwrap();
        write_names(&data, &[("localhost/half:latest".into(), hex.clone())]).unwrap();
        let mut run = picobox_client::protocol::EnvConfig {
            image: "localhost/half".into(),
            workdir: Some("/tmp".into()),
            ..Default::default()
        };
        let mut foreground =
            crate::env::Foreground { args: vec!["echo".into(), "ok".into()], ..Default::default() };
        assert!(layer_files(&data, &manifest).unwrap().is_none());
        assert!(crate::env::plan(&data, &mut run, Some(&mut foreground)).unwrap().is_none());
        let error = local_image(&data, &hex).err().unwrap().to_string();
        assert!(error.contains("files for this pbox build are missing: pbox pull it"), "{error}");
        // Its layers all converted, its metadata isn't written here.
        fs::write(layer_path(&data, &blob_hex), b"blocks").unwrap();
        assert!(layer_files(&data, &manifest).unwrap().is_some());
        assert!(crate::env::plan(&data, &mut run, Some(&mut foreground)).unwrap().is_none());
        assert!(!meta_path(&data, &hex).exists());
        fs::write(meta_path(&data, &hex), b"meta").unwrap();
        let (_, _, config) =
            crate::env::plan(&data, &mut run, Some(&mut foreground)).unwrap().unwrap();
        assert_eq!(config.boot_time_ns, 1_893_456_000_000_000_000);
        assert_eq!(config.exec.argv, ["echo", "ok"]);
        assert_eq!(config.exec.cwd, "/tmp");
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
        ours(&data);
        let path = blob(&data, &sha256(b"stalled"));
        write_aside(&path, |f| {
            f.write_all(b"stalled")?;
            let tmp = fs::read_dir(path.parent().unwrap())?.next().unwrap()?.path();
            aged(&tmp);
            let gone = gc(&data, &[])?;
            assert!(gone.iter().all(|(gone, _)| *gone != tmp), "gc took {}", tmp.display());
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"stalled");
        fs::remove_dir_all(&data).unwrap();
    }

    /// A bare gc removes a killed server's socket and record (its server
    /// gone, it couldn't), however young, and says so.
    #[test]
    fn gc_removes_a_killed_servers_files() {
        let data = std::env::temp_dir().join(format!("pbox-gc-killed-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        fs::create_dir_all(data.join("run")).unwrap();
        ours(&data);
        let killed = [data.join("run/killed.sock"), data.join("run/killed.json")];
        killed.iter().for_each(|path| fs::write(path, "{}").unwrap());
        let mut gone: Vec<PathBuf> = gc(&data, &[]).unwrap().into_iter().map(|g| g.0).collect();
        gone.sort();
        assert_eq!(gone, [data.join("run/killed.json"), data.join("run/killed.sock")]);
        assert!(killed.iter().all(|path| !path.exists()), "a killed server's file left");
        fs::remove_dir_all(&data).unwrap();
    }

    /// A gc of more files than this process may have open at once removes
    /// them all: in a process of its own, its fd limit 64.
    #[test]
    fn gc_of_more_files_than_fds() {
        if !crate::tests::run_alone("store::tests::gc_of_more_files_than_fds") {
            return;
        }
        let few = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
        // SAFETY: the kernel reads `few`.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &few) }, 0);
        let data = std::env::temp_dir().join(format!("pbox-few-fds-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data);
        let left: Vec<PathBuf> = (0..200).map(|n| blob(&data, &format!("{n}.tmp1-{n}"))).collect();
        for file in &left {
            fs::write(file, b"").unwrap();
            aged(file);
        }
        let gone = gc(&data, &[]).unwrap();
        assert_eq!(gone.len(), left.len());
        assert!(left.iter().all(|file| !file.exists()));
        fs::remove_dir_all(&data).unwrap();
    }

    /// A file written again where one is stays the same inode, as a VM may
    /// map it, but young again; and nothing is left aside.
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
        ours(&data);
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
            name_pinned(&data, &hex);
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
        // So is another build's init layer (a store shared by builds).
        let stale_ours = meta_path(&data, "ours-0123456789abcdef");
        fs::write(&stale_ours, b"ours").unwrap();
        aged(&stale_ours);
        let swept = gc(&data, &[&pinned(&gone)]).unwrap();
        let mut swept: Vec<PathBuf> = swept.into_iter().map(|g| g.0).collect();
        swept.sort();
        assert_eq!(swept, goes);
        assert!(goes.iter().all(|path| !path.exists()));
        assert!(meta_path(&data, &kept).exists() && layer_path(&data, &shared).exists());
        assert!(is_complete(&data, &kept).unwrap());
        assert_eq!(resolve(&data, &pinned(&gone)).unwrap(), None);
        assert!(stale_kernel.exists() && stale_ours.exists());
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A name not there (now `gone`) fails the gc, the names before it kept.
        assert!(gc(&data, &[&pinned(&kept), &pinned(&gone)]).is_err());
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A pull that found a layer here which is then evicted (as pulled
        // and ours) fetches again.
        fs::remove_file(blob(&data, &shared)).unwrap();
        fs::remove_file(layer_path(&data, &shared)).unwrap();
        assert!(!is_complete(&data, &kept).unwrap());
        fs::remove_dir_all(&data).unwrap();
    }

    /// A named image's blobs stay, a layer's converted or not, and a
    /// config's; an old one no name reaches goes.
    #[test]
    fn gc_keeps_a_named_images_blobs() {
        let data = std::env::temp_dir().join(format!("pbox-gc-blobs-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data);
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            hex
        };
        let (done, pending, config) = (store(b"done"), store(b"pending"), store(b"config"));
        let unnamed = store(b"unnamed");
        aged(&blob(&data, &unnamed));
        fs::write(layer_path(&data, &done), b"").unwrap();
        fs::write(changeset(&layer_path(&data, &done)), b"").unwrap();
        let named = store(&serde_json::to_vec(&manifest(&[&done, &pending], &config)).unwrap());
        name_pinned(&data, &named);
        let paths = |gone: Vec<(PathBuf, u64)>| gone.into_iter().map(|g| g.0).collect::<Vec<_>>();
        assert_eq!(paths(gc(&data, &[]).unwrap()), [blob(&data, &unnamed)]);
        assert!(is_complete(&data, &named).unwrap());
        let named_blobs = [&named, &done, &pending, &config];
        assert!(named_blobs.iter().all(|hex| blob(&data, hex).exists()));
        fs::remove_dir_all(&data).unwrap();
    }

    /// `pbox gc` keeps what the names reach at the current versions and
    /// removes the rest: an older version's directory, an image no name
    /// has, another build's kernel, and a killed write's file, but not a
    /// live one's nor this build's kernel; a dry run removes nothing.
    /// Each stays until `GRACE` has passed since it was written.
    #[test]
    fn gc_keeps_what_the_names_reach() {
        let data = std::env::temp_dir().join(format!("pbox-gc-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data);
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
        name_pinned(&data, &named);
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
        goes.push(meta_path(&data, "ours-0123456789abcdef"));
        fs::write(meta_path(&data, "ours-0123456789abcdef"), b"ours").unwrap();
        goes.sort();
        assert!(gc(&data, &[]).unwrap().is_empty(), "a young file went");
        goes.iter().for_each(|path| aged(path));
        aged(&ours_kernel); // kept however old
        let mut gone: Vec<PathBuf> = gc(&data, &[]).unwrap().into_iter().map(|g| g.0).collect();
        gone.sort();
        assert_eq!(gone, goes);
        assert!(goes.iter().all(|path| !path.exists()));
        let kept = [blob(&data, &named), blob(&data, &config), blob(&data, &layer)];
        assert!(kept.iter().all(|path| path.exists()));
        assert!(layer_path(&data, &layer).exists() && meta_path(&data, &named).exists());
        assert!(changeset(&layer_path(&data, &layer)).exists());
        assert!(ours_path(&data).exists() && live.exists() && ours_kernel.exists());
        assert!(is_complete(&data, &named).unwrap());
        fs::remove_dir_all(&data).unwrap();
    }

    /// The sources each cached format comes from, by their digest: a
    /// change to one fails this until its version is bumped (or, for a
    /// change that writes the same bytes, the digest is pinned anew).
    #[test]
    fn a_format_change_bumps_its_version() {
        let digest = |sources: &[&str]| format!("{:016x}", fnv(sources.concat().as_bytes()));
        // A layer's blocks and changeset: the kernel's format is not here,
        // so a change to it makes the metadata again, converting no layer.
        let layer = [
            include_str!("../../picobox-oci/src/builder.rs"),
            include_str!("../../picobox-oci/src/import.rs"),
        ];
        // Our layer is kept under META (`ours`), so a change to it alone
        // needs `META`'s bump, not `CHANGESET`'s.
        let meta = [
            include_str!("../../picobox-abi/src/image.rs"),
            include_str!("../../picobox-oci/src/merge.rs"),
            include_str!("../../picobox-oci/src/ours.rs"),
        ];
        assert_eq!((CHANGESET, digest(&layer).as_str()), (15, "90536f10e062c9a9"));
        assert_eq!((META, digest(&meta).as_str()), (42, "410f3798ecd68f80"));
    }
}
