use super::{
    GRACE, changeset, if_there, kernel_path, layer_path, meta_path, ours_path, step_cache,
};
use crate::image::{blob, lock_names, named, names, qualified, write_names};
use std::collections::HashSet;
use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// `pbox gc`, the one way anything in the store is deleted: the names
/// `images` go (nothing goes if one isn't there), then all in the current
/// versions' oci/, layers/, and meta/ that the remaining names don't reach.
/// With no `images`, older versions' directories, other builds' kernels,
/// init layers and step caches, and gone servers' files go too. Under the names' lock,
/// so nothing gc takes is named meanwhile; what no name reached before,
/// written within `GRACE`, stays. Returns each path removed and its size on disk.
pub fn gc(data: &Path, images: &[&str]) -> Result<Vec<(PathBuf, u64)>, Box<dyn Error>> {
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
    keep.extend(reached(data, &names)?);
    // What a name reached until now goes at once, however young, so an
    // eviction frees its disk: an image forgotten.
    let goes_now = reached(data, &forgotten)?;
    let young_since = SystemTime::now() - GRACE;
    // Another build's init layer is no image's: as its kernel, only a bare
    // gc takes it (a store builds share, as tests' is, keeps each's).
    let is_others_ours = |path: &Path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        !images.is_empty() && name.starts_with("ours-")
    };
    let keeps = |path: &Path| -> io::Result<bool> {
        if keep.contains(path) || is_others_ours(path) {
            return Ok(true);
        }
        if goes_now.contains(path) {
            return Ok(false);
        }
        Ok(fs::symlink_metadata(path)?.modified()? > young_since)
    };
    // The names first: a gc stopped part way leaves no name whose files went.
    if !images.is_empty() {
        write_names(data, &names)?;
    }
    let mut gone = Vec::new();
    // Another build's kernel goes: a VM keeps its mapping, a process its
    // open file, and a checkpoint maps the reader's own kernel. So does
    // its step cache (a build of it at once writes within `GRACE`).
    let roots = if images.is_empty() {
        ["oci", "layers", "meta", "kernel", "builds/cache"].map(|dir| data.join(dir)).to_vec()
    } else {
        vec![data.join("oci"), layer_path(data, ""), meta_path(data, "")]
    };
    for root in roots {
        if let Some(entries) = if_there(fs::read_dir(root))? {
            sweep(entries, &dirs, &keeps, &mut gone)?;
        }
    }
    // Environments' and snapshots' files whose servers have gone.
    if images.is_empty() {
        gone.extend(picobox_client::registry::sweep(data, drop)?.into_iter().map(|path| (path, 0)));
    }
    Ok(gone)
}

/// Remove the file or directory `path`, if it is still there.
fn remove(path: &Path) -> io::Result<()> {
    let removed = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// The files `names` reach: each manifest, its metadata, its converted
/// layers, and its config.
fn reached(data: &Path, names: &[(String, String)]) -> Result<HashSet<PathBuf>, Box<dyn Error>> {
    let mut reached = HashSet::new();
    for (_, hex) in names {
        reached.extend([blob(data, hex), meta_path(data, hex)]);
        for named in named(data, hex)?.unwrap_or_default() {
            let blocks = layer_path(data, &named);
            reached.extend([blob(data, &named), changeset(&blocks), blocks]);
        }
    }
    Ok(reached)
}

/// Remove each of `entries` that isn't one of `dirs` (swept in turn), one
/// `keeps` says stays, or a file whose lock another holds (a write aside:
/// `write_aside`), into `gone` with its size. One lock is held at a time,
/// so a gc of more files than its fd limit works. A file gone meanwhile (a pull's or build's,
/// renamed into place) is passed over.
fn sweep(
    entries: fs::ReadDir,
    dirs: &[PathBuf],
    keeps: &dyn Fn(&Path) -> io::Result<bool>,
    gone: &mut Vec<(PathBuf, u64)>,
) -> io::Result<()> {
    for entry in entries {
        let path = entry?.path();
        if dirs.contains(&path) {
            sweep(fs::read_dir(&path)?, dirs, keeps, gone)?;
            continue;
        }
        let Some(kept) = if_there(keeps(&path))? else { continue };
        if kept {
            continue;
        }
        let Some(lock) = if_there(File::open(&path))? else { continue };
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        let Some(size) = if_there(disk_size(&path))? else { continue };
        gone.push((path.clone(), size));
        remove(&path)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;

    /// A file a pull or build at once renames away while a gc sweeps is
    /// passed over: before `keeps` reads its time, or after, before the
    /// sweep opens it. The rest are still swept.
    #[test]
    fn a_sweep_passes_over_a_file_gone_meanwhile() {
        let dir = std::env::temp_dir().join(format!("pbox-sweep-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["before-keeps", "before-open", "old"] {
            fs::write(dir.join(name), b"").unwrap();
        }
        let keeps = |path: &Path| -> io::Result<bool> {
            let name = path.file_name().unwrap();
            if name == "before-keeps" {
                fs::remove_file(path)?;
                return Ok(fs::symlink_metadata(path)?.modified()? > SystemTime::now());
            }
            if name == "before-open" {
                fs::remove_file(path)?;
            }
            Ok(false)
        };
        let mut gone = Vec::new();
        sweep(fs::read_dir(&dir).unwrap(), &[], &keeps, &mut gone).unwrap();
        let names: Vec<_> = gone.iter().map(|(path, _)| path.file_name().unwrap()).collect();
        assert_eq!(names, ["old"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
