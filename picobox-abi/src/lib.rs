//! The interface between the VMM and the guest kernel; in `control` the
//! exec protocol between the host and our init, in `diff` the kinds of the
//! kernel's /proc/diff, which init reads, and in `tar` the tars init and
//! the host move files in. Each side depends on this
//! crate, so they can't disagree about it.
//!
//! The guest and the host exchange bytes on numbered channels by seven
//! synchronous calls: the guest's request in `CallArea::request`, a
//! `Request` head then the op's data; the VMM's response in
//! `CallArea::response`, a `Response` head then the op's data. The kernel
//! writes a `Hypercall` only by `encode`, and the VMM reads one only by
//! `decode`, which refuses any the kernel never makes. All little-endian.
//! docs/vmm.md's table of the calls is the one reference for what each
//! means.

#![no_std]
// What both sides read and write, each field little-endian at its offset:
// nothing here needs `unsafe` but `image`, which reads the image where it
// is mapped.
#![deny(unsafe_code)]

extern crate alloc;

// Each part its own module, all re-exported here, so a path is
// `picobox_abi::X` whichever holds X.
mod address;
mod boot;
mod hypercall;
mod memory;

pub use address::*;
pub use boot::*;
pub use hypercall::*;
pub use memory::*;

// Init's protocol, over a channel's bytes rather than the call area,
// /proc/diff's kinds, and the tar: their own namespaces, as their short
// names (HEAD, ADDED, FILE) would read as the calls' here.
pub mod control;
pub mod diff;
pub mod tar;

// Our image format: what the host writes and the VMM maps, and the kernel
// reads in place. Its own namespace too (ROOT, Meta, Inode).
pub mod image;

#[cfg(kani)]
mod proofs;
