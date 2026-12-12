//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! The guest and the host exchange bytes on numbered channels, by seven
//! calls (docs/vmm.md), each synchronous: the guest's request in
//! `CallArea::request`, a `Request` head (op, channel, arg, flags: four u32s)
//! then the op's data; the response in `CallArea::response`, which the VMM
//! writes, a `Response` head (the request's op and channel; the result, an
//! i64 count or -errno; the host's time, a u64, only on a response that
//! brings input) then the op's data. A request is a `Hypercall`: the kernel
//! writes one only by `encode`, and the VMM reads one only by `decode`,
//! which refuses any the kernel never makes, so every `Hypercall` is valid.
//! All little-endian (`Request::read` and `write`, and `Response`'s, read
//! and write the heads a field at a time). What each call's fields and
//! data mean, and its response, is docs/vmm.md's table of the calls, the
//! one reference for them.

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
