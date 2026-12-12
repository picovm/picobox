//! Our image format: each layer of a container image converted once on
//! the host (`pbox pull`) into its blocks and its changeset (and ours, on
//! top of every image's: the CLI's `import::ours`), then the image's metadata,
//! which merges the changesets. The guest kernel reads the metadata, and the
//! files' data in place in the blocks, each VM in its own copy (the host's
//! files are never written). The metadata and the blocks' layout are the
//! contract between the two, so writers and readers live here together:
//! one reader, of metadata (`meta::Meta`), the kernel's, which reads a
//! layer's metadata too (`layer`, made from its changeset); the writers, of a
//! layer (`LayerBuilder`) and of an image's metadata (`write_meta`, by `merge`), on
//! the host's side alone (`std`).
//!
//! A layer's blocks:
//!
//! ```text
//! 0     a page of zeros
//! 4096  file data, each file from a page boundary
//! ```
//!
//! Each file's data starts at a multiple of 4096 and has its pages to
//! itself (zeros after it to the next page), so that the kernel can map
//! them in place. A layer's changeset (`Changeset`) is its paths and what
//! each is (type, mode, owner, mtime, where in the blocks, a symlink's
//! target, a whiteout, a directory's opaque and implied markers), in JSON: the host's, kept apart
//! from the blocks, so that the metadata's format can change without the layers
//! converted again.
//!
//! The formats have no magic or version: the host's cache names them
//! (picobox-host/src/store.rs), and only this build writes and reads them.
//!
//! A layer's metadata (`layer`, made from its changeset, in memory, for `merge`)
//! is an image's (meta.rs), but for what only layers have: a file's `off`
//! is its first page in the blocks; a whiteout (an inode of no type, mode
//! 0) hides its name in older layers; a directory's mode says whether it
//! hides what older layers have under it (`OPAQUE`), and whether the layer
//! only implies it, holding entries under it, so its metadata is an older
//! layer's (`IMPLIED`); a directory's link count is 1; and no directory has
//! its `parent` (0, no inode).
//!
//! An image's metadata is the image as the guest sees it, its layers merged as
//! the OCI image spec merges them (`merge`): no whiteouts and no flags, and
//! its files' data the blocks', where the layers' blocks lie oldest first
//! from `picobox_abi::LAYERS`, each from a 2 MiB boundary
//! (`picobox_abi::HUGE_PAGE_SIZE`, where the VMM maps them); the metadata
//! at `picobox_abi::META`.

#![no_std]
// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

#[cfg(feature = "std")]
extern crate std;

pub mod meta;
pub use meta::{Dirent, Superblock};

#[cfg(feature = "std")]
mod builder;
#[cfg(feature = "std")]
mod merge;
#[cfg(feature = "std")]
pub use builder::{Changeset, Kind, LayerBuilder, Node};
#[cfg(feature = "std")]
pub use merge::{LayerIno, Merged, layer_meta, merge, root, write_meta};

/// A page, the guest's (the kernel maps the image's pages as they are):
/// where each file's data and an image's layers start.
pub const PAGE: u64 = picobox_abi::PAGE_SIZE;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFCHR: u32 = 0o020000;

/// The devices the kernel answers, by their numbers (Linux's, `st_rdev`),
/// which our layer over every image names (the CLI's `import::ours`).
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
