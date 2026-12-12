//! The host side of images (pulling them into data/ and flattening them
//! into our format) and journals. The `wl` command (main.rs) runs them with
//! `worldline_vmm`.

pub mod env;
mod import;
pub mod journal;
pub mod store;
pub mod trace;

use import::import;

/// The guest kernel, built by cargo as an artifact dependency for its own
/// target: a `wl` always runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WORLDLINE_KERNEL"));
