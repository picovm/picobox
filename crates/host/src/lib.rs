//! The host's side, but for the VMM: images (pulling them into the data
//! directory and converting their layers to our format), journals and their
//! traces, live environments, and the kernel a VM boots. The `nook` command
//! (main.rs) runs them. The VMM (`kernook_vmm`) is ours alone: what its
//! users need of it, we re-export.

pub mod env;
mod import;
pub mod journal;
pub mod store;
pub mod trace;

pub use kernook_vmm::{Exit, Host, Mmap, Run, Vm};
use std::error::Error;

/// The guest kernel, built for its own target by build.rs: a `nook` always
/// runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(env!("KERNOOK_KERNEL"));

/// RAM unless a run asks for another size (`nook run -m`). The host
/// allocates only what the guest touches. Files aren't in it: SWE-bench
/// Multilingual's tokio builds and tests in 1 GiB, ruff in 2.
pub const RAM_SIZE: u64 = 2 << 30;

/// A fresh VM, with our kernel, to do `run` on an image's files `layers`
/// (its layers, oldest first, then its index); the kernel sends its log if
/// `log`.
pub fn boot(layers: &[Mmap], run: &Run, log: bool) -> Result<Vm, Box<dyn Error>> {
    Vm::new(KERNEL, layers, run, log)
}
