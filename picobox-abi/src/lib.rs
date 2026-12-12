//! The interface between the VMM and the guest kernel. Both depend on this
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
// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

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

#[cfg(kani)]
mod proofs;
