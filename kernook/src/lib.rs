//! The host's side, but for the VMM: images (pulling them into the data
//! directory and converting their layers to our format), journals, live
//! environments and their checkpoints, and the kernel a VM boots. The `nook` command
//! (main.rs) runs them. The VMM (`kernook_vmm`) is ours alone: what its
//! users need of it, we re-export.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub mod checkpoint;
pub mod env;
pub mod journal;
pub mod oci;
pub mod profile;
pub mod respond;
pub mod store;
mod symbols;

use kernook_abi::*;
pub use kernook_vmm::{Exit, Frozen, Host, Ran, Then, Vm};
use kernook_vmm::{Image, Mmap};
pub use profile::Tracing;
use profile::{Profile, Trace};
pub use respond::{Input, Live, Net, Source};
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The guest kernel, built for its own target and copied flat by build.rs:
/// a `nook` always runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernook-kernel.bin"));
/// Its ELF's .symtab and .strtab, for its functions' names (`symbols`).
const KERNEL_SYMTAB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernook-kernel.symtab"));
const KERNEL_STRTAB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernook-kernel.strtab"));
/// KERNEL's digest (build.rs): what a samples file is checked by.
pub const KERNEL_DIGEST: &str = env!("KERNOOK_KERNEL_DIGEST");
/// Our init (kernook-init), built for its own target, as the kernel is: a
/// file of our layer (`import::ours`, /kernook-init), which the kernel
/// boots as pid 1.
pub const INIT: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_KERNOOK_INIT"));
/// INIT's file in our layer, zeros after it: one length whatever its bytes,
/// so our layer's changeset, and so every image's tree, stay the same as
/// init changes, and only our layer's blocks are kept per init
/// (`store::ours`, by `INIT_DIGEST`).
pub const INIT_ROOM: usize = 16 << 10;
const _: () = assert!(
    INIT.len() <= INIT_ROOM,
    "init outgrew INIT_ROOM: raise INIT_ROOM, and bump store.rs's TREE (every tree changes)"
);
/// INIT's FNV-1a, at compile time.
pub const INIT_DIGEST: u64 = {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut i = 0;
    while i < INIT.len() {
        hash = (hash ^ INIT[i] as u64).wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
};
// The kernel, its bss too (the flat binary holds it as zeros), fits its slot.
const _: () = assert!(KERNEL.len() <= (KERNEL_SLOT.1 - KERNEL_SLOT.0) as usize);

/// RAM unless a run asks for another size (`nook run -m`). The host
/// allocates only what the guest touches. Files aren't in it: SWE-bench
/// Multilingual's tokio builds and tests in 1 GiB, ruff in 2.
pub const RAM_SIZE: u64 = 2 << 30;
// The image starts on a 2 MiB boundary (`-m` is rounded up to one too).
const _: () = assert!(RAM_SIZE.is_multiple_of(HUGE_PAGE_SIZE));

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
    /// A live environment's (`nook run -d`): our init runs `cmd` detached,
    /// its stdio /dev/null, and serves commands on CONTROL (`env/`); else
    /// `cmd` is attached, its stdin and output the run's.
    pub serve: bool,
}

impl Run {
    /// The boot block that starts this run, on an image whose metadata is
    /// at `meta` (past its layers), the kernel logging as `log` says.
    pub fn boot_block(&self, meta: u64, log: bool) -> Vec<u8> {
        let flags = if self.serve { 0 } else { kernook_init::ATTACH };
        let start = message(kernook_init::START, &[flags], &self.cwd, &self.cmd, &self.env);
        let head = Boot {
            meta,
            boot_time_ns: self.boot_time_ns,
            seed: self.seed,
            control: start.len() as u32,
            log: log as u8,
            ram: self.ram,
        };
        boot_block(head, &start)
    }
}

/// A message of `kind` for our init (kernook-init's): `before` (START's
/// flags), then a command's payload, its directory `cwd`, `argv`, and its
/// variables `env`.
pub fn message(kind: u8, before: &[u8], cwd: &str, argv: &[String], env: &[String]) -> Vec<u8> {
    let mut strings = Vec::new();
    for s in [cwd].into_iter().chain(argv.iter().chain(env).map(String::as_str)) {
        strings.extend(s.as_bytes());
        strings.push(0);
    }
    let counts = [argv.len(), env.len()].map(|n| (n as u32).to_le_bytes());
    let len = before.len() + kernook_init::COUNTS + strings.len();
    [&kernook_init::head(kind, len)[..], before, counts.as_flattened(), &strings].concat()
}

/// A run's stdin as our init takes it: a STDIN message in `buf` of what
/// `read` puts after its head, its length; 0, `read`'s end, is CONTROL's.
pub fn stdin_message(
    buf: &mut [u8],
    read: impl FnOnce(&mut [u8]) -> io::Result<usize>,
) -> io::Result<usize> {
    let (head, bytes) = buf.split_at_mut(kernook_init::HEAD);
    let n = read(bytes)?;
    head.copy_from_slice(&kernook_init::head(kernook_init::STDIN, n));
    Ok(if n == 0 { 0 } else { kernook_init::HEAD + n })
}

/// A fresh VM, with our kernel, to do `run` on an image's files `layers`
/// (its layers, oldest first, then its metadata); the kernel sends its log as
/// `log` says. Its RAM and command must fit in guest memory.
pub fn boot(layers: &[Layer], run: &Run, log: bool) -> Result<Vm, Box<dyn Error>> {
    let meta = files_end(&layers[..layers.len() - 1]).next_multiple_of(HUGE_PAGE_SIZE);
    let image_len = files_end(layers);
    if run.ram < 64 << 20 || run.ram + image_len > MEMORY_MAX {
        return Err("a VM's RAM is 64 MiB or more, and 512 GiB at most with the image".into());
    }
    let boot = run.boot_block(meta, log);
    if boot.len() > (HYPERCALL_AREA.1 - HYPERCALL_AREA.0) as usize {
        return Err("the command and its environment are too long".into());
    }
    Vm::new(&image(layers, run.ram)?, &boot)
}

/// Where an image's `files` end in its disk, each from a 2 MiB boundary (the
/// VMM's `Mmap::memory`).
fn files_end(files: &[Layer]) -> u64 {
    files.iter().fold(0u64, |end, f| end.next_multiple_of(HUGE_PAGE_SIZE) + f.len() as u64)
}

/// KERNEL's length in its file, page-padded.
const KERNEL_LEN: usize = KERNEL.len().next_multiple_of(PAGE_SIZE as usize);

/// KERNEL in a file of its own, KERNEL_LEN long, which each VM maps
/// copy-on-write into its slot (`Mmap::memory`): written once per kernel
/// (its digest) into the data directory, opened once per process.
fn kernel() -> io::Result<(RawFd, usize)> {
    static FILE: OnceLock<File> = OnceLock::new();
    if let Some(file) = FILE.get() {
        return Ok((file.as_raw_fd(), KERNEL_LEN));
    }
    let file = kernel_file()?;
    Ok((FILE.get_or_init(|| file).as_raw_fd(), KERNEL_LEN))
}

/// `kernel`'s file, written unless there (in the same directory aside,
/// synced, then renamed: runs and threads at once each write their own,
/// and every rename has the same bytes).
fn kernel_file() -> io::Result<File> {
    let path = store::data_dir().join(format!("kernel/{KERNEL_DIGEST}"));
    if let Ok(file) = File::open(&path) {
        return Ok(file);
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    let padded = [KERNEL, &[0; KERNEL_LEN - KERNEL.len()]].concat();
    // Synced before the rename: a crash leaves the whole file or none,
    // never a short one that every boot would then map.
    let write = |f: &mut File| {
        f.write_all(&padded)?;
        Ok(f.sync_all()?)
    };
    let written = store::write_aside(&path, write);
    written.map_err(|e| io::Error::other(e.to_string()))?;
    File::open(&path)
}

/// An image's file (a layer, or its metadata), open and mapped read-only,
/// rounded up to whole pages: each VM maps it again into its disk.
pub struct Layer {
    map: Mmap,
    file: File,
    /// Where it was opened: a layer's changeset is beside its blocks.
    pub path: PathBuf,
}

impl Layer {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let map = Mmap::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())?;
        Ok(Layer { map, file, path: path.into() })
    }
}

impl std::ops::Deref for Layer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.map
    }
}

/// An image's files `layers` (its layers, then its metadata) as a VM of
/// `ram` bytes of RAM maps them: each one's fd and length, where guest
/// memory's 4 KiB pages end (`small_pages_end`, past the kernel's table
/// of the metadata's inodes), and the kernel's file (`kernel`).
pub fn image(layers: &[Layer], ram: u64) -> io::Result<Image> {
    // SAFETY: the last layer is the metadata, mapped from its start (a page
    // boundary), and `layers` holds it while `meta` is read.
    let meta = unsafe { kernook_image::tree::Tree::at(layers.last().unwrap().as_ptr()) };
    let files = layers.iter().map(|layer| (layer.file.as_raw_fd(), layer.len())).collect();
    let inodes = meta.dinodes.len() as u64;
    let small_pages_end = kernook_abi::small_pages_end(ram + files_end(layers), inodes);
    Ok(Image { files, small_pages_end, kernel: kernel()? })
}

/// `vm.run` until it ends or `host` stops it: a signal that interrupted
/// it (`Ran::Signal`: one of no concern here, a terminal's Ctrl-Z and
/// `fg`, SIGSTOP and SIGCONT) is run on from.
pub fn run(vm: &mut Vm, host: &mut dyn Host) -> Result<Ran, Box<dyn Error>> {
    run_with(vm, host, None, None)
}

/// `run`, traced as `trace` says if it is given (profile.rs's `Trace`),
/// and a sample at each SIGPROF if `profile` is (any other signal run on
/// from too). If the kernel panics, the guest is refused (an exit the VM
/// never makes, a bad request), or the run ends in an error (a replay's
/// divergence),
/// where the guest was goes to stderr first (`profile::report`).
pub fn run_with(
    vm: &mut Vm,
    host: &mut dyn Host,
    trace: Option<(Tracing, &mut dyn Write)>,
    mut profile: Option<&mut Profile>,
) -> Result<Ran, Box<dyn Error>> {
    let mut trace = trace.map(|(tracing, out)| Trace::start(vm, tracing, out)).transpose()?;
    let mut host = Counted { host, responses: 0 };
    loop {
        let ran = vm.run(&mut host);
        let failed = matches!(ran, Err(_) | Ok(Ran::Exited(Exit::KernelPanic | Exit::Refused(_))));
        if failed && let Ok(report) = profile::report(vm) {
            eprint!("nook: where the guest was:\n{report}");
        }
        match ran {
            Ok(Ran::Probe(at)) if let Some(trace) = &mut trace => {
                trace.hit(vm, at, host.responses)?
            }
            Ok(Ran::Signal) if let Some(profile) = &mut profile => profile.sample(vm)?,
            Ok(Ran::Signal) => {}
            ran => {
                // A failed run's summary too: it is the one to look at.
                trace.map(Trace::finish).transpose()?;
                return ran;
            }
        }
    }
}

/// A host counting its responses: the journal's position, for a trace's lines.
struct Counted<'a> {
    host: &'a mut dyn Host,
    responses: usize,
}

impl Host for Counted<'_> {
    fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    fn respond(&mut self, call: Hypercall, data: &mut [u8]) -> io::Result<(Response, usize, Then)> {
        self.responses += 1;
        self.host.respond(call, data)
    }

    fn drop_released(&self) -> bool {
        self.host.drop_released()
    }
}
