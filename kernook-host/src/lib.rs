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
pub mod respond;
pub mod store;
pub mod trace;

use kernook_abi::*;
pub use kernook_vmm::{Call, Exit, Host, Image, Mmap, Ran, State, Then, Vm, parse};
use profile::Profile;
pub use respond::{Live, Net, Source};
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use trace::Trace;

/// The guest kernel, built for its own target and copied flat by build.rs:
/// a `nook` always runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(concat!(env!("KERNOOK_KERNEL_ELF"), ".bin"));
/// The ELF it was copied from, with its symbols (the profiler).
pub const KERNEL_ELF: &str = env!("KERNOOK_KERNEL_ELF");
// The boot block follows the kernel.
const _: () = assert!(KERNEL.len() <= (BOOT_ADDR - KERNEL_ADDR) as usize);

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
    pub boot_time_ns: u64,
    /// The random stream's seed (the boot block's).
    pub seed: u32,
    /// RAM, in bytes, a whole number of pages: 64 MiB at least.
    pub ram: u64,
}

impl Run {
    /// The boot block that starts this run, on an image whose metadata is
    /// at `meta` (past its layers), the kernel logging as `log` says.
    pub fn boot_block(&self, meta: u64, log: bool) -> Vec<u8> {
        let head = Boot {
            meta,
            boot_time_ns: self.boot_time_ns,
            seed: self.seed,
            argc: self.cmd.len() as u32,
            envc: self.env.len() as u32,
            log: log as u8,
            ram: self.ram,
        };
        boot_block(head, self.cmd.iter().chain(&self.env).chain([&self.cwd]))
    }
}

/// A fresh VM, with our kernel, to do `run` on an image's files `layers`
/// (its layers, oldest first, then its metadata); the kernel sends its log as
/// `log` says. Its RAM and command must fit in guest memory.
pub fn boot(layers: &[Layer], run: &Run, log: bool) -> Result<Vm, Box<dyn Error>> {
    // Each file starts on a 2 MiB boundary (the VMM's `Mmap::memory`).
    let end = |files: &[Layer]| {
        files.iter().fold(0u64, |end, f| end.next_multiple_of(HUGE_PAGE_SIZE) + f.len() as u64)
    };
    let meta = end(&layers[..layers.len() - 1]).next_multiple_of(HUGE_PAGE_SIZE);
    let image_len = end(layers);
    if run.ram < 64 << 20 || run.ram + image_len > MEMORY_MAX {
        return Err("a VM's RAM is 64 MiB or more, and 512 GiB at most with the image".into());
    }
    let boot = run.boot_block(meta, log);
    if boot.len() > (HYPERCALL_BUF_ADDR - BOOT_ADDR) as usize {
        return Err("the command and its environment are too long".into());
    }
    Vm::new(KERNEL, &image(layers), &boot)
}

/// An image's file (a layer, or its metadata), open and mapped read-only,
/// rounded up to whole pages: each VM maps it again into its disk.
pub struct Layer {
    map: Mmap,
    file: File,
}

impl Layer {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let map = Mmap::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())?;
        Ok(Layer { map, file })
    }
}

impl std::ops::Deref for Layer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.map
    }
}

/// An image's files `layers` (its layers, then its metadata) as a VM maps
/// them: each one's fd and length, and the metadata's inode count.
pub fn image(layers: &[Layer]) -> Image {
    let meta = unsafe { kernook_image::meta::Meta::at(layers.last().unwrap().as_ptr()) };
    let files = layers.iter().map(|layer| (layer.file.as_raw_fd(), layer.len())).collect();
    Image { files, dinodes: meta.dinodes.len() as u64 }
}

/// The word of guest `memory` (`Vm::guest_memory`) at the kernel address
/// `addr` (KERNEL_VIRT maps physical 0: the kernel's image and stack), or
/// None where it isn't all in it: a taken-over kernel's registers can hold
/// any address.
pub fn kernel_word(memory: &[u8], addr: u64) -> Option<u64> {
    let offset = usize::try_from(addr.checked_sub(KERNEL_VIRT)?).ok()?;
    let word = memory.get(offset..)?.first_chunk()?;
    Some(u64::from_le_bytes(*word))
}

/// `vm.run` until it ends or `host` stops it: a signal that interrupted
/// it (`Ran::Signal`: one of no concern here, a terminal's Ctrl-Z and
/// `fg`, SIGSTOP and SIGCONT) is run on from.
pub fn run(vm: &mut Vm, host: &mut dyn Host) -> Result<Ran, Box<dyn Error>> {
    run_with(vm, host, None, None)
}

/// `run`, with a line per syscall to `trace` if it is given (`trace.rs`),
/// and a sample at each SIGPROF if `profile` is (any other signal run on
/// from too).
pub fn run_with(
    vm: &mut Vm,
    host: &mut dyn Host,
    trace: Option<&mut dyn Write>,
    mut profile: Option<&mut Profile>,
) -> Result<Ran, Box<dyn Error>> {
    let mut trace = trace.map(|out| Trace::start(vm, out)).transpose()?;
    loop {
        match vm.run(host)? {
            Ran::Probe(at) if let Some(trace) = &mut trace => trace.hit(vm, at)?,
            Ran::Signal if let Some(profile) = &mut profile => profile.sample(vm)?,
            Ran::Signal => {}
            ran => return Ok(ran),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kernel address's word is in memory or None, whatever the
    /// address, however it wraps.
    #[test]
    fn a_kernel_word_stays_in_memory() {
        let memory: Vec<u8> = (0..64).collect();
        let at = |offset: u64| KERNEL_VIRT.wrapping_add(offset);
        let word = |from: usize| u64::from_le_bytes(memory[from..][..8].try_into().unwrap());
        assert_eq!(kernel_word(&memory, at(0)), Some(word(0)));
        assert_eq!(kernel_word(&memory, at(56)), Some(word(56)));
        let outside = [at(57), at(64), at(1 << 40), 0, KERNEL_VIRT - 1, u64::MAX];
        let wrapping = [at(u64::MAX - 3), at(u64::MAX)];
        for addr in outside.into_iter().chain(wrapping) {
            assert_eq!(kernel_word(&memory, addr), None, "{addr:#x}");
        }
    }
}
