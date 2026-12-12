//! Our image format: each layer of a container image is converted once on
//! the host into its blocks and its changeset, and the changesets are merged
//! into the image's metadata, which the guest kernel reads (`meta::Meta`),
//! with files' data in place in the blocks. Writers (host only, `std`) and
//! the reader live here together, as the format is their contract.
//!
//! A layer's blocks:
//!
//! ```text
//! 0     a page of zeros
//! 4096  file data, each file from a page boundary
//! ```
//!
//! Each file's data starts at a page boundary and has its pages to itself,
//! so that the kernel can map them in place. A layer's changeset
//! (`Changeset`) is its paths and what each is, in JSON, kept apart from the
//! blocks so that the metadata's format can change without converting the
//! layers again.
//!
//! The formats have no magic or version: only this build writes and reads
//! them.
//!
//! A layer's metadata (made from its changeset, in memory, for `merge`) is
//! an image's (meta.rs) but for what only layers have: a file's `off` is its
//! first page in the layer's blocks; a whiteout (an inode of no type, mode
//! 0) hides its name in older layers; a directory's mode has the `OPAQUE`
//! and `IMPLIED` flags; a directory's link count is 1, and its `parent` 0.
//!
//! An image's metadata is the image as the guest sees it, its layers merged
//! as the OCI image spec merges them: no whiteouts and no flags. The layers'
//! blocks lie oldest first from `picobox_abi::LAYERS`, each from a 2 MiB
//! boundary; the metadata is at `picobox_abi::META`.

#![no_std]
// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

#[cfg(feature = "std")]
extern crate std;

pub mod meta;

#[cfg(feature = "std")]
mod builder;
#[cfg(feature = "std")]
mod merge;
#[cfg(feature = "std")]
pub use builder::{Changeset, Kind, LayerBuilder, Node};
#[cfg(feature = "std")]
pub use merge::{LayerIno, Merged, layer_meta, merge, root, write_meta};

/// Our init's name (picobox-init's binary), a file in the root of our
/// layer over every image.
pub const INIT_NAME: &str = "pbox-init";

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFCHR: u32 = 0o020000;

/// A device number's low bits, its minor, under its major (`st_rdev`'s
/// encoding for small numbers, Linux's).
pub const MINOR_BITS: u32 = 8;

/// The number of the device `major`:`minor`.
pub const fn device(major: u32, minor: u32) -> u32 {
    (major << MINOR_BITS) | minor
}

/// The devices the kernel answers, by their numbers (Linux's).
pub const DEV_NULL: u32 = device(1, 3);
pub const DEV_ZERO: u32 = device(1, 5);
pub const DEV_RANDOM: u32 = device(1, 8);
pub const DEV_URANDOM: u32 = device(1, 9);
pub const DEV_TTY: u32 = device(5, 0);
pub const DEV_PTMX: u32 = device(5, 2);

/// A layer's directory's mode bits above a mode's: it hides older layers'
/// entries under it, and the layer has it only as the parent of its
/// entries.
pub const OPAQUE: u32 = 1 << 16;
pub const IMPLIED: u32 = 1 << 17;
