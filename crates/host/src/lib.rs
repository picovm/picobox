//! The host's side, but for the VMM: images (pulling them into the data
//! directory and converting their layers to our format), journals, live
//! environments and their checkpoints, and the kernel a VM boots. The `nook` command
//! (main.rs) runs them. The VMM (`kernook_vmm`) is ours alone: what its
//! users need of it, we re-export.

pub mod checkpoint;
pub mod env;
mod import;
pub mod journal;
pub mod profile;
pub mod store;

use kernook_abi::{BOOT, KERNEL_ADDR};
pub use kernook_vmm::{Exit, Host, Log, Mmap, Net, Ran, Reply, Run, Snapshot, Vm};
use std::error::Error;

/// The guest kernel, built for its own target by build.rs: a `nook` always
/// runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(env!("KERNOOK_KERNEL"));
// The boot block follows the kernel.
const _: () = assert!(KERNEL.len() <= (BOOT - KERNEL_ADDR) as usize);

/// RAM unless a run asks for another size (`nook run -m`). The host
/// allocates only what the guest touches. Files aren't in it: SWE-bench
/// Multilingual's tokio builds and tests in 1 GiB, ruff in 2.
pub const RAM_SIZE: u64 = 2 << 30;

/// A fresh VM, with our kernel, to do `run` on an image's files `layers`
/// (its layers, oldest first, then its metadata); the kernel sends its log as
/// `log` says.
pub fn boot(layers: &[Mmap], run: &Run, log: Log) -> Result<Vm, Box<dyn Error>> {
    Vm::new(KERNEL, layers, run, log)
}

/// A VM where a run of `header` starts, on its image's files `layers`:
/// booted, its kernel logging as the run did or as `log` asks, whichever
/// logs more (without the run's level, a replay's kernel heap differs, and
/// a run that ran out of memory ends elsewhere).
pub fn start(layers: &[Mmap], header: &journal::Header, log: Log) -> Result<Vm, Box<dyn Error>> {
    boot(layers, &header.run, header.log.max(log))
}

#[cfg(test)]
mod kernel {
    include!("../sources.rs");

    /// Cargo may keep a kernel built from other sources (another tree's,
    /// in a shared target dir): the tree is the test's directory's, not
    /// the one env! built in.
    #[test]
    fn built_from_this_tree() {
        let now = sources_hash(std::path::Path::new("../..")).to_string();
        assert_eq!(env!("KERNOOK_SOURCES"), now, "the kernel embedded is stale");
    }
}
