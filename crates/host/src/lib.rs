//! The host's side, but for the VMM: images (pulling them into the data
//! directory and flattening them into our format), journals and their
//! traces, live environments, and the kernel a VM boots. The `wl` command
//! (main.rs) runs them with `worldline_vmm`.

pub mod env;
mod import;
pub mod journal;
pub mod store;
pub mod trace;

use import::import;
use std::error::Error;
use worldline_abi::{BOOT, KERNEL_ADDR};
use worldline_vmm::{Mmap, Run, Vm};

/// The guest kernel, built for its own target by build.rs: a `wl` always
/// runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(env!("WORLDLINE_KERNEL"));
// The boot block follows the kernel in guest RAM.
const _: () = assert!(KERNEL.len() <= (BOOT - KERNEL_ADDR) as usize);

/// A fresh VM, with our kernel, to do `run` on `image`; the kernel sends its
/// log if `log`.
pub fn boot<'a>(image: &'a Mmap, run: &Run, log: bool) -> Result<Vm<'a>, Box<dyn Error>> {
    Vm::new(KERNEL, image, run, log)
}
