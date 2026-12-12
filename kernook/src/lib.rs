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
mod import;
pub mod journal;
pub mod profile;
pub mod respond;
pub mod store;
mod symbols;

use kernook_abi::*;
use kernook_image::tree::{ROOT, Tree};
use kernook_image::{S_IFMT, S_IFREG};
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
/// The commit this build is of (build.rs; `nook --version`).
pub const COMMIT: &str = env!("KERNOOK_COMMIT");
/// KERNEL's digest (build.rs): what a samples file is checked by.
pub const KERNEL_DIGEST: &str = env!("KERNOOK_KERNEL_DIGEST");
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
    /// A live environment's (`nook run -d`): the kernel runs `cmd` in the
    /// background and serves commands on stdin (`env.rs`).
    pub serve: bool,
}

impl Run {
    /// The boot block that starts this run, on an image whose metadata is
    /// at `meta` (past its layers), its command the program at `program`
    /// (`kernook::program`), the kernel logging as `log` says.
    pub fn boot_block(&self, meta: u64, log: bool, program: &str) -> Vec<u8> {
        let head = Boot {
            meta,
            boot_time_ns: self.boot_time_ns,
            seed: self.seed,
            argc: self.cmd.len() as u32,
            envc: self.env.len() as u32,
            log: log as u8,
            serve: self.serve as u8,
            ram: self.ram,
        };
        let strings = self.cmd.iter().chain(&self.env).chain([&self.cwd]).map(String::as_str);
        boot_block(head, strings.chain([program]))
    }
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
    let tree = Tree::new(layers.last().unwrap());
    let boot = run.boot_block(meta, log, &program(&tree, run));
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

/// The path of the program `run`'s command names in the image `tree`: a
/// command with a slash as it is; otherwise the first of `PATH`'s entries
/// (in `run.env`) whose `<entry>/<command>` is a regular file with an
/// exec bit, relative entries from the working directory (an empty entry
/// is then `/<command>`, not the working directory's, as the kernel's
/// search was); empty if none, which the kernel can't exec (ENOENT: exit
/// 127, a shell's "command not found"). Done on the host, as the image's
/// files are all there is at boot.
fn program(tree: &Tree, run: &Run) -> String {
    let cmd = &run.cmd[0];
    if cmd.contains('/') {
        return cmd.clone();
    }
    let path = run.env.iter().find_map(|e| e.strip_prefix("PATH=")).unwrap_or("");
    // None if the working directory is missing: the kernel makes it, empty.
    let cwd = tree.walk(ROOT, run.cwd.as_bytes());
    let is_program = |candidate: &String| {
        let from = if candidate.starts_with('/') { Some(ROOT) } else { cwd };
        let found = from.and_then(|from| tree.walk(from, candidate.as_bytes()));
        let mode = found.map(|ino| tree.mode(ino));
        mode.is_some_and(|mode| {
            let is_file = mode & S_IFMT == S_IFREG;
            let executable = mode & 0o111 != 0;
            is_file && executable
        })
    };
    let mut candidates = path.split(':').map(|dir| format!("{dir}/{cmd}"));
    candidates.find(is_program).unwrap_or_default()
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
    fn output(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        self.host.output(stream, bytes)
    }

    fn respond(&mut self, call: Hypercall, data: &mut [u8]) -> io::Result<(Response, usize, Then)> {
        self.responses += 1;
        self.host.respond(call, data)
    }

    fn drop_released(&self) -> bool {
        self.host.drop_released()
    }
}
