//! Our image format: each layer of a container image is converted once on
//! the host into its blocks and its changeset, and the changesets are merged
//! into the image's metadata, which the guest kernel reads (`meta::Meta`),
//! with files' data in place in the blocks. Its layout and the reader live
//! here, the layout their contract with the writers, picobox-oci's (on the
//! host, `std`).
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
//! (picobox-oci's `Changeset`) is its paths and what each is, in JSON, kept
//! apart from the blocks so that the metadata's format can change without
//! converting the layers again.
//!
//! The formats have no magic or version: only this build writes and reads
//! them.
//!
//! An image's metadata is the image as the guest sees it, its layers merged
//! as the OCI image spec merges them (a whiteout leaves no name). The
//! layers' blocks lie oldest first from `picobox_abi::LAYERS`, each from a
//! 2 MiB boundary; the metadata is at `picobox_abi::META`.

#![no_std]
// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub mod meta;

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
