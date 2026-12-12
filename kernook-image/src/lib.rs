//! Our image format: an image's layers, each converted once on the host
//! (`nook pull`) from a layer of a container image (and ours, on top of
//! every image's: the host's `import::ours`),
//! then the image's metadata, which merges them. The guest kernel reads the metadata alone, and
//! the files' data in place in the layers, each VM in its own copy (the
//! host's files are never written). The format is the contract between the
//! two, so writers and readers live here together: one reader, of an
//! metadata (`meta::Meta`), which the kernel reads and a layer's tree is
//! (`layer`); the writers, of a layer (`Builder`) and of an image's metadata
//! (`write_meta`, by `merge`), on the host's side alone (`std`).
//!
//! A layer:
//!
//! ```text
//! 0     where its metadata starts, u64
//! 4096  file data, each file from a page boundary
//!       then its tree, metadata (meta.rs), from a page boundary
//! ```
//!
//! The format has no magic or version: the host's cache names it
//! (kernook-host/src/store.rs), and only this build writes and reads it.
//!
//! The tree comes last so that a writer can stream file data out as the
//! layer is read and add the tree once it is final; its place goes at the
//! start, written last, as the end of a file being streamed isn't known.
//! Each file's data starts at a multiple of 4096 and has its pages to
//! itself (zeros after it to the next page), so that the kernel can map
//! them in place.
//!
//! A layer's metadata is an image's (meta.rs), but for what only layers
//! have: a file's `off` is its first page in the layer; a whiteout (an
//! inode of no type, mode 0) hides its name in older layers; a
//! directory's mode says whether it hides what older layers have under it
//! (`OPAQUE`), and whether the layer only implies it, holding entries
//! under it, so its metadata is an older layer's (`IMPLIED`); a
//! directory's link count is 1; and no directory has its `parent` (0, no
//! inode).
//!
//! An image's metadata is the image as the guest sees it, its layers merged
//! as the OCI image spec merges them (`merge`): no whiteouts and no flags,
//! and its files' data the layers', where the layers lie oldest first,
//! each from a 2 MiB boundary (`kernook_abi::HUGE_PAGE_SIZE`, where the VMM
//! maps them), and the metadata after them.

#![no_std]

#[cfg(feature = "std")]
extern crate std;

pub mod meta;

#[cfg(feature = "std")]
mod builder;
#[cfg(feature = "std")]
mod merge;
#[cfg(feature = "std")]
pub use builder::{Builder, Kind, Node};
#[cfg(feature = "std")]
pub use merge::{At, Merged, merge, root, write_meta};

/// A page, the guest's (the kernel maps the image's pages as they are):
/// where each file's data, a layer's tree, and an image's layers start.
pub const PAGE: u64 = kernook_abi::PAGE_SIZE;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFCHR: u32 = 0o020000;

/// The devices the kernel answers, by their numbers (Linux's, `st_rdev`),
/// which our layer over every image names (the host's `import::ours`).
pub const DEV_NULL: u32 = 0x103;
pub const DEV_ZERO: u32 = 0x105;
pub const DEV_RANDOM: u32 = 0x108;
pub const DEV_URANDOM: u32 = 0x109;
pub const DEV_TTY: u32 = 0x500;
pub const DEV_PTMX: u32 = 0x502;

/// A layer's directory's mode bits above a mode's: it hides older layers'
/// entries under it, and the layer has it only as the parent of its
/// entries.
pub const OPAQUE: u32 = 1 << 16;
pub const IMPLIED: u32 = 1 << 17;

/// The tree of `layer`, a layer's whole file (from a page boundary).
pub fn layer(layer: &[u8]) -> meta::Meta<'_> {
    let at = u64::from_le_bytes(layer[..8].try_into().unwrap());
    meta::Meta::new(&layer[at as usize..])
}
