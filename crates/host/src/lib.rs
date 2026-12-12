//! The host's side, but for the VMM: images (pulling them into the data
//! directory and converting their layers to our format), journals, live
//! environments and their checkpoints, and the kernel a VM boots. The `nook` command
//! (main.rs) runs them. The VMM (`kernook_vmm`) is ours alone: what its
//! users need of it, we re-export.

pub mod answer;
pub mod checkpoint;
pub mod env;
mod import;
pub mod journal;
pub mod profile;
pub mod store;
pub mod trace;

pub use answer::{Live, Net, Source};
use kernook_abi::*;
pub use kernook_vmm::{Call, Exit, Host, Mmap, Ran, Reply, Snapshot, Vm, parse};
use std::error::Error;

/// The guest kernel, built for its own target and copied flat by build.rs:
/// a `nook` always runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(concat!(env!("KERNOOK_KERNEL_ELF"), ".bin"));
/// The ELF it was copied from, with its symbols (the profiler).
pub const KERNEL_ELF: &str = env!("KERNOOK_KERNEL_ELF");
// The boot block follows the kernel.
const _: () = assert!(KERNEL.len() <= (BOOT - KERNEL_ADDR) as usize);

/// RAM unless a run asks for another size (`nook run -m`). The host
/// allocates only what the guest touches. Files aren't in it: SWE-bench
/// Multilingual's tokio builds and tests in 1 GiB, ruff in 2.
pub const RAM_SIZE: u64 = 2 << 30;

/// What a VM runs: a command, as `docker run` gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// The command (argv), its environment, and its directory (created if
    /// missing).
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    /// The wall clock at boot, in ns since 1970.
    pub time: u64,
    /// The random stream's seed (the boot block's).
    pub seed: u32,
    /// RAM, in bytes: 64 MiB at least.
    pub memory: u64,
}

impl Run {
    /// The VM's RAM, `memory` rounded up to a page.
    pub fn ram(&self) -> u64 {
        self.memory.next_multiple_of(PAGE_SIZE)
    }

    /// The boot block that starts this run, on an image whose metadata is
    /// at `meta` (past its layers), the kernel logging as `log` says.
    pub fn boot_block(&self, meta: u64, log: bool) -> Vec<u8> {
        let head = Boot {
            meta,
            boot_time_ns: self.time,
            seed: self.seed,
            argc: self.cmd.len() as u32,
            envc: self.env.len() as u32,
            log,
            ram: self.ram(),
        };
        boot_block(head, self.cmd.iter().chain(&self.env).chain([&self.cwd]))
    }
}

/// A fresh VM, with our kernel, to do `run` on an image's files `layers`
/// (its layers, oldest first, then its metadata); the kernel sends its log as
/// `log` says.
pub fn boot(layers: &[Mmap], run: &Run, log: bool) -> Result<Vm, Box<dyn Error>> {
    let meta = layers[..layers.len() - 1].iter().map(|f| f.len() as u64).sum();
    Vm::new(KERNEL, layers, &run.boot_block(meta, log))
}

/// `vm.run` until it ends or `host` stops it: a signal that interrupted
/// it (`Ran::Signal`: one of no concern here, a terminal's Ctrl-Z and
/// `fg`, SIGSTOP and SIGCONT) is run on from.
pub fn run(vm: &mut Vm, host: &mut dyn Host) -> Result<Ran, Box<dyn Error>> {
    loop {
        match vm.run(host)? {
            Ran::Signal => {}
            ran => return Ok(ran),
        }
    }
}
