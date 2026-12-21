//! The files a VM maps from the store, including this build's kernel.

use super::{if_there, kernel_path, layer_path, meta_path, ours_path, write_aside};
use crate::KERNEL;
use crate::image::{digest, read_json, resolve, sha256_hex};
use picobox_abi::{HUGE_PAGE_SIZE, PAGE_SIZE};
use picobox_vmm::Mmap;
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// An image's file (a layer, or its metadata), open and mapped read-only,
/// rounded up to whole pages: each VM maps it again into its disk.
pub struct ImageFile {
    map: Mmap,
    file: File,
    /// Where it was opened: a layer's changeset is beside its blocks.
    pub path: PathBuf,
}

impl ImageFile {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let map = Mmap::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())?;
        Ok(ImageFile { map, file, path: path.into() })
    }
}

impl std::ops::Deref for ImageFile {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.map
    }
}

/// Converted layer blocks, oldest first, and their merged metadata.
pub struct Image {
    pub layers: Vec<ImageFile>,
    pub meta: ImageFile,
}

impl Image {
    /// End of the layers on the VM's disk. Each starts on a 2 MiB boundary (`map_image`).
    pub(crate) fn layers_end(&self) -> u64 {
        self.layers
            .iter()
            .fold(0u64, |end, f| end.next_multiple_of(HUGE_PAGE_SIZE) + f.len() as u64)
    }

    /// The descriptors the VM maps, including the kernel in `data`.
    pub fn for_vm(&self, data: &Path) -> io::Result<picobox_vmm::ImageFiles> {
        let file = |layer: &ImageFile| (layer.file.as_raw_fd(), layer.len());
        let layers = self.layers.iter().map(file).collect();
        Ok(picobox_vmm::ImageFiles { layers, meta: file(&self.meta), kernel: kernel(data)? })
    }
}

/// An image in the store: its manifest's digest (hex) and our files of
/// it, mapped.
pub type Stored = (String, Image);

/// `image`, if `reference` is here with all our files of it
/// (`stored_files`): `pbox`'s, which pulls, converts and writes nothing
/// (`pbox-oci` does: running.md).
pub fn local(data: &Path, reference: &str) -> Result<Option<Stored>, Box<dyn Error>> {
    let Some(hex) = resolve(data, reference)? else { return Ok(None) };
    Ok(stored_files(data, &hex)?.map(|files| (hex, files)))
}

/// The layers of the image of manifest `hex` as its metadata merges them:
/// its layers' blocks, oldest first, then ours (picobox-oci's `ours`), mapped;
/// None if one isn't here.
pub fn layer_files(data: &Path, hex: &str) -> Result<Option<Vec<ImageFile>>, Box<dyn Error>> {
    let manifest = read_json(data, hex)?;
    let descriptors = manifest["layers"].as_array().ok_or("manifest without layers")?;
    let mut paths = Vec::new();
    for descriptor in descriptors {
        paths.push(layer_path(data, sha256_hex(digest(descriptor)?)?));
    }
    paths.push(ours_path(data));
    let files = paths.iter().map(|path| if_there(ImageFile::open(path)));
    Ok(files.collect::<io::Result<_>>()?)
}

/// A pull, load or build writes all files before it names the image.
/// A format change or a new init can leave some missing.
pub fn stored_files(data: &Path, hex: &str) -> Result<Option<Image>, Box<dyn Error>> {
    let Some(layers) = layer_files(data, hex)? else { return Ok(None) };
    let Some(meta) = if_there(ImageFile::open(&meta_path(data, hex)))? else { return Ok(None) };
    Ok(Some(Image { layers, meta }))
}

/// The image of manifest `hex`'s files (`stored_files`), or an error
/// saying to pull it: a replay's or a restore's, which names it by its
/// digest alone, so `pbox` pulls nothing for it. The run that recorded a
/// journal had them all; one missing (our layer after a new init) is a
/// gc's, or a journal of another build's, which can't replay true anyway.
pub fn local_image(data: &Path, hex: &str) -> Result<Image, Box<dyn Error>> {
    match stored_files(data, hex) {
        Ok(Some(files)) => Ok(files),
        Ok(None) => Err(format!(
            "image sha256:{hex}'s files for this pbox build are missing: pbox pull it \
             (a journal replays only on the pbox build that recorded it)"
        )
        .into()),
        Err(e) => Err(format!("image sha256:{hex} (pbox pull it): {e}").into()),
    }
}

/// KERNEL's length in its file, page-padded.
const KERNEL_LEN: usize = KERNEL.len().next_multiple_of(PAGE_SIZE as usize);

/// KERNEL in a file of its own, KERNEL_LEN long, which each VM maps
/// copy-on-write into its slot (`Memory::new`): written once per kernel
/// (its digest) into the data directory `data`, opened once per process
/// (the first call's `data`).
fn kernel(data: &Path) -> io::Result<(RawFd, usize)> {
    static FILE: OnceLock<File> = OnceLock::new();
    if let Some(file) = FILE.get() {
        return Ok((file.as_raw_fd(), KERNEL_LEN));
    }
    let file = kernel_file(data)?;
    Ok((FILE.get_or_init(|| file).as_raw_fd(), KERNEL_LEN))
}

/// `kernel`'s file, written unless there (aside, synced, then linked
/// unless one is there: `store::install`).
fn kernel_file(data: &Path) -> io::Result<File> {
    let path = kernel_path(data);
    if let Ok(file) = File::open(&path) {
        return Ok(file);
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    let padded = [KERNEL, &[0; KERNEL_LEN - KERNEL.len()]].concat();
    // Synced before the link: a crash leaves the whole file or none,
    // never a short one that every boot would then map.
    let write = |f: &mut File| {
        f.write_all(&padded)?;
        Ok(f.sync_all()?)
    };
    let written = write_aside(&path, write);
    written.map_err(|e| io::Error::other(e.to_string()))?;
    File::open(&path)
}
