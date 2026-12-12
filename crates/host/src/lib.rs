//! The host side of images (pulling them into data/ and flattening them
//! into our format) and journals. The `wl` command (main.rs) runs them with
//! `worldline_vmm`.

pub mod env;
mod import;
pub mod journal;
pub mod store;
pub mod trace;

use import::import;
use std::error::Error;
use worldline_vmm::{Mmap, Run, Vm};

/// The guest kernel, built by cargo as an artifact dependency for its own
/// target: a `wl` always runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WORLDLINE_KERNEL"));

/// A fresh VM, with our kernel, to do `run` on `image`; the kernel sends its
/// log if `log`.
pub fn boot<'a>(image: &'a Mmap, run: &Run, log: bool) -> Result<Vm<'a>, Box<dyn Error>> {
    Vm::new(KERNEL, image, run, log)
}
