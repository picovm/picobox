//! The host's side, but for the VMM: images (pulling them into the data
//! directory and converting their layers to our format), journals, live
//! environments and their checkpoints, and the kernel a VM boots. The `pbox` command
//! (bin/pbox.rs) runs them. The VMM (`picobox_vmm`) is ours alone: what its
//! users need of it, we re-export.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub mod build;
pub mod checkpoint;
pub mod env;
pub mod journal;
pub mod oci;
pub mod profile;
pub mod record;
pub mod replay;
pub mod stat;
pub mod store;
mod symbols;

use picobox_abi::*;
use picobox_init::{COUNTS, FLAGS};
pub use picobox_vmm::live::{Input, Live, Net, Source};
pub use picobox_vmm::{Exit, Frozen, Ran, Responder, Then, Vm};
use picobox_vmm::{Image, Mmap};
pub use profile::{Counted, Tracing};
use profile::{Profile, Trace};
use stat::{Calls, Counting};
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The commit this was built from (build.rs), "-dirty" after it for a
/// tree with changes: `pbox --version`'s, the binding's `commit()`.
pub const COMMIT: &str = env!("PICOBOX_COMMIT");
/// The guest kernel, built for its own target and copied flat by build.rs:
/// a `pbox` always runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/picobox-kernel.bin"));
/// Its ELF's .symtab and .strtab, for its functions' names (`symbols`).
const KERNEL_SYMTAB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/picobox-kernel.symtab"));
const KERNEL_STRTAB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/picobox-kernel.strtab"));
/// KERNEL's digest (build.rs): what a samples file is checked by.
pub const KERNEL_DIGEST: &str = env!("PICOBOX_KERNEL_DIGEST");
/// Our init (picobox-init), built for its own target, as the kernel is: a
/// file of our layer (`import::ours`, /pbox-init), which the kernel
/// boots as pid 1.
pub const INIT: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_PICOBOX_INIT"));
/// INIT's file in our layer, zeros after it: one length whatever its bytes,
/// so our layer's changeset, and so every image's metadata, stay the same as
/// init changes, and only our layer's blocks are kept per init
/// (`store::ours`, by `INIT_DIGEST`).
pub const INIT_ROOM: usize = 32 << 10;
const _: () = assert!(
    INIT.len() <= INIT_ROOM,
    "init outgrew INIT_ROOM: raise INIT_ROOM, and bump store.rs's META (every image's metadata changes)"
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

/// RAM unless a run asks for another size (`pbox run -m`). The host
/// allocates only what the guest touches. Files aren't in it: SWE-bench
/// Multilingual's tokio builds and tests in 1 GiB, ruff in 2.
pub const RAM_SIZE: u64 = 2 << 30;
// RAM is whole 2 MiB pages, the host's unit of it (`-m` is rounded up to one too).
const _: () = assert!(RAM_SIZE.is_multiple_of(HUGE_PAGE_SIZE));

/// What a VM runs: a command, as `docker run` gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// The command (argv), its environment, and its directory (created if
    /// missing).
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    /// Who it runs as, as docker's `--user` names one (the image's USER;
    /// empty: root), and every later command unless it names its own.
    pub user: String,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// RAM, in bytes, a whole number of pages: 64 MiB at least.
    pub ram: u64,
    /// A live environment's (`pbox run -d`): our init runs `cmd` in the
    /// background, its stdio /dev/null, and serves commands on CONTROL
    /// (`env/`); else init execs `cmd` in its place, its stdin and output
    /// the run's.
    pub serve: bool,
}

impl Run {
    /// The boot block that starts this run, the kernel logging as `log`
    /// says.
    pub fn boot_block(&self, console: bool) -> Vec<u8> {
        let flags = if self.serve { picobox_init::BACKGROUND } else { 0 };
        let entry = exec_message(flags, &self.cwd, &self.user, &self.cmd, &self.env);
        let head = Boot {
            boot_time_ns: self.boot_time_ns,
            control: entry.len() as u32,
            console: console as u8,
            ram: self.ram,
        };
        boot_block(head, &entry)
    }
}

/// An EXEC for our init (picobox-init's): its `flags`, then a command's
/// payload, its directory `cwd`, its `user`, `argv`, and its variables
/// `env`.
pub fn exec_message(flags: u8, cwd: &str, user: &str, argv: &[String], env: &[String]) -> Vec<u8> {
    let mut strings = Vec::new();
    for s in [cwd, user].into_iter().chain(argv.iter().chain(env).map(String::as_str)) {
        strings.extend(s.as_bytes());
        strings.push(0);
    }
    let counts = [argv.len(), env.len()].map(|n| (n as u32).to_le_bytes());
    let len = picobox_init::FLAGS + picobox_init::COUNTS + strings.len();
    let head = picobox_init::head(picobox_init::EXEC, len);
    [&head[..], &[flags], counts.as_flattened(), &strings].concat()
}

/// The arguments of the EXEC whose payload is `payload` (`exec_message`'s),
/// for people to read (what `env::doing_of` names).
pub fn argv(payload: &[u8]) -> Vec<String> {
    let Some(argc) = payload.get(FLAGS..FLAGS + 4) else { return Vec::new() };
    let argc = u32::from_le_bytes(argc.try_into().unwrap()) as usize;
    let strings = payload.get(FLAGS + COUNTS..).unwrap_or_default().split(|&b| b == 0);
    // After the directory and the user.
    strings.skip(2).take(argc).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

/// A fresh VM, with our kernel, to do `run` on an image's files `layers`
/// (its layers, oldest first, then its metadata); the kernel sends its log as
/// `log` says. Its RAM and image must be within abi's limits
/// (`within_limits`), and its command within the call area.
pub fn boot(layers: &[ImageFile], run: &Run, console: bool) -> Result<Vm, Box<dyn Error>> {
    let (meta_file, layer_files) = layers.split_last().unwrap();
    let layers_len = files_end(layer_files);
    within_limits(run.ram, layers_len, meta_file.len() as u64)?;
    let boot = run.boot_block(console);
    if boot.len() > (HYPERCALL_AREA.1 - HYPERCALL_AREA.0) as usize {
        return Err("the command and its environment are too long".into());
    }
    host_has_kernel_features()?;
    Vm::new(&image(layers)?, run.ram, &boot)
}

/// The host's support of each feature the kernel is built to use
/// (Cargo.toml's `target-feature`s, which the guest's pinned CPUID has
/// too).
fn kernel_features() -> [(&'static str, bool); 5] {
    [
        ("popcnt", is_x86_feature_detected!("popcnt")),
        ("lzcnt", is_x86_feature_detected!("lzcnt")),
        ("bmi1", is_x86_feature_detected!("bmi1")),
        ("bmi2", is_x86_feature_detected!("bmi2")),
        ("movbe", is_x86_feature_detected!("movbe")),
    ]
}

/// A host without one of the kernel's features is refused, by name, before
/// a VM boots or a checkpoint is restored: the kernel would fault at its
/// first use of it, or, for lzcnt and tzcnt (bmi1), which an older CPU
/// runs as bsr and bsf, compute wrongly.
pub(crate) fn host_has_kernel_features() -> Result<(), String> {
    match kernel_features().into_iter().find(|&(_, has)| !has) {
        Some((name, _)) => Err(format!("the host CPU lacks {name}, which pbox's kernel uses")),
        None => Ok(()),
    }
}

/// Whether `ram` bytes of RAM, and an image whose layers lie `layers` bytes
/// long and whose metadata is `meta` bytes, are within abi's limits (the
/// kernel's tables' room for RAM, guest memory's for the image). Its inodes were counted as it was
/// made (picobox-image's `write_meta` refuses past INODES_MAX): the
/// metadata's length can't bound them, as 1 GiB holds 32 million.
fn within_limits(ram: u64, layers: u64, meta: u64) -> Result<(), &'static str> {
    if !(64 << 20..=RAM_MAX).contains(&ram) {
        return Err("a VM's RAM is 64 MiB or more, and 63 GiB at most");
    }
    if layers > LAYERS_MAX || meta > META_MAX {
        return Err("an image's layers are 128 GiB at most, and its metadata 1 GiB");
    }
    Ok(())
}

/// Where an image's `files` end in its disk, each from a 2 MiB boundary (the
/// VMM's `map_image`).
fn files_end(files: &[ImageFile]) -> u64 {
    files.iter().fold(0u64, |end, f| end.next_multiple_of(HUGE_PAGE_SIZE) + f.len() as u64)
}

/// KERNEL's length in its file, page-padded.
const KERNEL_LEN: usize = KERNEL.len().next_multiple_of(PAGE_SIZE as usize);

/// KERNEL in a file of its own, KERNEL_LEN long, which each VM maps
/// copy-on-write into its slot (`Memory::new`): written once per kernel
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
/// synced, then linked unless one is there: runs and threads at once
/// each write their own, of the same bytes, and the first stays, as the
/// VMs of the run that wrote it map it: `store::install`).
fn kernel_file() -> io::Result<File> {
    let path = store::kernel_path(&store::data_dir());
    if let Ok(file) = File::open(&path) {
        return Ok(file);
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    let padded = [KERNEL, &[0; KERNEL_LEN - KERNEL.len()]].concat();
    // Synced before the link: a crash leaves the whole file or none,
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
pub struct ImageFile {
    map: Mmap,
    file: File,
    /// Where it was opened: a layer's changeset is beside its blocks.
    pub path: PathBuf,
}

impl ImageFile {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let map = Mmap::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())?;
        Ok(ImageFile { map, file, path: path.into() })
    }
}

impl std::ops::Deref for ImageFile {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.map
    }
}

/// An image's files `layers` (its layers, then its metadata) as a VM maps
/// them: each one's fd and length, and the kernel's file (`kernel`).
pub fn image(layers: &[ImageFile]) -> io::Result<Image> {
    let (meta, rest) = layers.split_last().unwrap();
    let file = |layer: &ImageFile| (layer.file.as_raw_fd(), layer.len());
    let layers = rest.iter().map(file).collect();
    Ok(Image { layers, meta: file(meta), kernel: kernel()? })
}

/// `vm.run` until it ends or `host` stops it: a signal that interrupted
/// it (`Ran::Signal`: one of no concern here, a terminal's Ctrl-Z and
/// `fg`, SIGSTOP and SIGCONT) is run on from.
pub fn run(vm: &mut Vm, host: &mut dyn Responder) -> Result<Ran, Box<dyn Error>> {
    Ok(run_with(vm, host, None, None)?.0)
}

/// `run`, traced as `trace` says if it is given (profile.rs's `Trace`),
/// and a sample at each SIGPROF if `profile` is (any other signal run on
/// from too). If the kernel panics, the guest is refused (an exit the VM
/// never makes, a bad request), or the run ends in an error (a replay's
/// divergence),
/// where the guest was goes to stderr first (`profile::report`). With how it
/// ran, what `host` saw of its calls (`stat::Calls`, a stat's).
pub fn run_with(
    vm: &mut Vm,
    host: &mut dyn Responder,
    trace: Option<(Tracing, &mut dyn Write)>,
    mut profile: Option<&mut Profile>,
) -> Result<(Ran, Calls), Box<dyn Error>> {
    let mut trace = trace.map(|(tracing, out)| Trace::start(vm, tracing, out)).transpose()?;
    let mut host = Counting { host, calls: Calls::default() };
    loop {
        let ran = vm.run(&mut host);
        let failed =
            matches!(ran, Err(_) | Ok(Ran::Exited(Exit::KernelPanic | Exit::Violation(_))));
        if failed && let Ok(report) = profile::report(vm) {
            eprint!("pbox: where the guest was:\n{report}");
        }
        match ran {
            Ok(Ran::Debug { pc, dr6 }) if let Some(trace) = &mut trace => {
                if let Some(at) = profile::debugged(vm, pc, dr6)? {
                    trace.hit(vm, at, host.calls.responses as usize)?
                }
            }
            Ok(Ran::Signal) if let Some(profile) = &mut profile => profile.sample(vm)?,
            Ok(Ran::Signal) => {}
            ran => {
                // A failed run's summary too: it is the one to look at.
                trace.map(Trace::finish).transpose()?;
                return Ok((ran?, host.calls));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host is checked for exactly the features the kernel is built
    /// with (Cargo.toml's two kernel profiles), which this host has.
    #[test]
    fn the_host_check_names_the_kernels_features() {
        let manifest = include_str!("../../Cargo.toml");
        let kernel = |line: &&str| line.contains("-Ctarget-feature=+popcnt");
        let built: Vec<&str> = manifest.lines().filter(kernel).collect();
        let names = kernel_features().map(|(name, _)| format!("+{name}"));
        let checked = format!("rustflags = [\"-Ctarget-feature={}\"]", names.join(","));
        assert_eq!(built, [checked.as_str(); 2], "the dev and release kernel profiles");
        host_has_kernel_features().unwrap();
    }

    /// Each limit is the most it takes, and one past it is refused.
    #[test]
    fn a_vm_fits_up_to_each_limit() {
        let most = (RAM_MAX, LAYERS_MAX, META_MAX);
        assert_eq!(within_limits(most.0, most.1, most.2), Ok(()));
        assert!(within_limits(64 << 20, 0, 0).is_ok());
        assert!(within_limits((64 << 20) - 1, 0, 0).is_err());
        assert!(within_limits(most.0 + 1, 0, 0).is_err());
        assert!(within_limits(most.0, most.1 + 1, 0).is_err());
        assert!(within_limits(most.0, 0, most.2 + 1).is_err());
    }
}
