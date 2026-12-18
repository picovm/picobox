//! The host's side, but for the VMM, in two layers over the store of
//! images (`store`, `image`: the data directory, as picobox-oci pulls and
//! converts them into it):
//! - `env`, the environments and snapshots that `pbox`'s commands, the
//!   Python binding and any other caller start, open, list, and ask over
//!   their API sockets; and the server behind each socket, a process that
//!   runs on the engine.
//! - the engine: a VM with our kernel, booted (`boot`) and run (`run`) with
//!   what answers its calls, a `picobox_vmm::Responder`: a live host,
//!   recorded (`record`) to a journal (`journal`), or a journal's
//!   (`replay`); checkpoints, counts and traces of it. `pbox`'s foreground
//!   run and replay use it too. The VM's own types are `picobox_vmm`'s.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub mod checkpoint;
pub mod counts;
pub mod env;
pub mod image;
pub mod journal;
pub mod record;
pub mod replay;
pub mod store;
pub mod trace;

use counts::{Calls, Counting};
use picobox_abi::*;
use picobox_vmm::{Exit, Image, Mmap, Ran, Responder, Vm};
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use trace::Trace;

/// The commit this was built from (build.rs), "-dirty" after it for a
/// tree with changes: `pbox --version`'s, and the binding's `__version__`'s
/// local label.
pub const COMMIT: &str = env!("PICOBOX_COMMIT");
/// The guest kernel, built for its own target and copied flat by build.rs:
/// a `pbox` always runs the kernel it was built with.
pub const KERNEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/picobox-kernel.bin"));
/// KERNEL's digest (build.rs): the store keeps its files by it (`store::kernel_path`).
pub const KERNEL_DIGEST: &str = env!("PICOBOX_KERNEL_DIGEST");
/// Our init (picobox-init), built for its own target, as the kernel is: a
/// file of our layer (picobox-oci's `ours`, /pbox-init), which the kernel
/// boots as pid 1.
pub const INIT: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_PICOBOX_INIT"));
/// INIT's FNV-1a, at compile time.
pub(crate) const INIT_DIGEST: u64 = {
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
/// allocates only what the guest touches. Files aren't in it.
pub const RAM_SIZE: u64 = 2 << 30;
// RAM is whole 2 MiB pages, the host's unit of it (`-m` is rounded up to one too).
const _: () = assert!(RAM_SIZE.is_multiple_of(HUGE_PAGE_SIZE));

/// What a VM runs: a command, as `docker run` gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// The command; its directory is made if missing, and its user is
    /// every later command's unless that command names its own.
    pub exec: Exec,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// RAM, in bytes, a whole number of pages: 64 MiB at least.
    pub ram: u64,
    /// A live environment's (`pbox run -d`): our init runs `exec` in the
    /// background, its stdio /dev/null, and serves commands on CONTROL
    /// (`env/`); else init execs it in its place, its stdin and output
    /// the run's.
    pub serve: bool,
}

impl Run {
    /// The boot block that starts this run, the kernel logging as `console`
    /// says.
    pub fn boot_block(&self, console: bool) -> Vec<u8> {
        let flags = if self.serve { control::BACKGROUND } else { 0 };
        let entry = self.exec.message(flags);
        let head = Boot { boot_time_ns: self.boot_time_ns, console, ram: self.ram };
        boot_block(head, &entry)
    }
}

/// Variable `name` set to `value` in `env` (`K=V`s, as a config's Env):
/// in its place if it has one, else last.
pub fn set_var(env: &mut Vec<String>, name: &str, value: &str) {
    let prefix = format!("{name}=");
    let var = format!("{prefix}{value}");
    match env.iter_mut().find(|e| e.starts_with(&prefix)) {
        Some(old) => *old = var,
        None => env.push(var),
    }
}

/// A command as our init's EXEC carries it (picobox-abi's `control`), an
/// image's or one in an environment (`env::Env::exec`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exec {
    /// Its directory (empty: the environment's).
    pub cwd: String,
    /// Who it runs as, as docker's `--user` names one (empty: an image's
    /// root, an environment's entrypoint's user).
    pub user: String,
    pub argv: Vec<String>,
    /// Its variables, `K=V`s (in an environment, added to the environment's).
    pub env: Vec<String>,
}

impl Exec {
    fn strings(&self) -> impl Iterator<Item = &String> {
        let Exec { cwd, user, argv, env } = self;
        [cwd, user].into_iter().chain(argv).chain(env)
    }

    // An embedded NUL would shift every following field in init's EXEC.
    fn validate(&self) -> io::Result<()> {
        if self.strings().any(|s| s.contains('\0')) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(())
    }

    /// Its EXEC: `flags` (an entrypoint's `BACKGROUND`, a command's
    /// `TERMINAL` and `COUNTED`, or 0), the counts, then the strings,
    /// each NUL-ended. A client's ask on the API socket too, which the
    /// server puts through to init, `COUNTED` taken off, as it does the
    /// STDIN messages after it (at most `MOST_STDIN` bytes each, an empty
    /// one last).
    pub fn message(&self, flags: u8) -> Vec<u8> {
        let bytes: usize = self.strings().map(|s| s.len() + 1).sum();
        let len = control::EXEC_PREFIX + bytes;
        let mut message = Vec::with_capacity(control::HEAD + len);
        message.extend(control::head(control::EXEC, len));
        message.push(flags);
        message.extend((self.argv.len() as u32).to_le_bytes());
        message.extend((self.env.len() as u32).to_le_bytes());
        for s in self.strings() {
            message.extend_from_slice(s.as_bytes());
            message.push(0);
        }
        message
    }

    pub(crate) fn parse(command: control::Command<'_>) -> Exec {
        let control::Command { argc, envc, strings, .. } = command;
        let mut strings =
            strings.split(|&b| b == 0).map(|s| String::from_utf8(s.to_vec()).unwrap());
        let cwd = strings.next().unwrap();
        let user = strings.next().unwrap();
        let mut take = |n| strings.by_ref().take(n).collect::<Vec<_>>();
        Exec { cwd, user, argv: take(argc), env: take(envc) }
    }
}

/// A fresh VM, with our kernel, to do `run` on an image's files `layers`
/// (its layers, oldest first, then its metadata); the kernel sends its log as
/// `console` says. Its RAM and image must be within abi's limits
/// (`within_limits`), and its command within the call area. The kernel's
/// file is the data directory `data`'s (`kernel`).
pub fn boot(
    data: &Path,
    layers: &[ImageFile],
    run: &Run,
    console: bool,
) -> Result<Vm, Box<dyn Error>> {
    let (meta_file, layer_files) = layers.split_last().unwrap();
    let layers_len = files_end(layer_files);
    within_limits(run.ram, layers_len, meta_file.len() as u64)?;
    run.exec.validate()?;
    let boot = run.boot_block(console);
    if boot.len() > (HYPERCALL_AREA.1 - HYPERCALL_AREA.0) as usize {
        return Err("the command and its environment are too long".into());
    }
    host_has_kernel_features()?;
    Vm::new(&image(data, layers)?, &boot)
}

/// The host's support of each feature the kernel is built to use
/// (`.cargo/config.toml`'s `target-feature`s for bare metal, which the
/// guest's pinned CPUID has too).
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

/// Whether `ram` bytes of RAM, and an image whose layers are `layers` bytes
/// and whose metadata is `meta` bytes, are within abi's limits. Its inodes
/// were counted as it was made (picobox-oci's `write_meta` refuses past INODES_MAX).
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
/// (its digest) into the data directory `data`, opened once per process
/// (the first call's `data`).
fn kernel(data: &Path) -> io::Result<(RawFd, usize)> {
    static FILE: OnceLock<File> = OnceLock::new();
    if let Some(file) = FILE.get() {
        return Ok((file.as_raw_fd(), KERNEL_LEN));
    }
    let file = kernel_file(data)?;
    Ok((FILE.get_or_init(|| file).as_raw_fd(), KERNEL_LEN))
}

/// `kernel`'s file, written unless there (aside, synced, then linked
/// unless one is there: `store::install`).
fn kernel_file(data: &Path) -> io::Result<File> {
    let path = store::kernel_path(data);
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
/// them: each one's fd and length, and the kernel's file (`kernel`, in
/// `data`).
pub fn image(data: &Path, layers: &[ImageFile]) -> io::Result<Image> {
    let (meta, rest) = layers.split_last().unwrap();
    let file = |layer: &ImageFile| (layer.file.as_raw_fd(), layer.len());
    let layers = rest.iter().map(file).collect();
    Ok(Image { layers, meta: file(meta), kernel: kernel(data)? })
}

/// `vm.run` until it ends or `host` stops it: a signal that interrupted
/// it (`Ran::Signal`: a terminal's Ctrl-Z and `fg`, say) is run on from.
pub fn run(vm: &mut Vm, host: &mut dyn Responder) -> Result<Ran, Box<dyn Error>> {
    Ok(run_with(vm, host, None)?.0)
}

/// `run`, traced to `trace` if it is given (trace.rs's `Trace`). If the
/// kernel panics, the guest is refused, or the run ends in an error (a
/// replay's divergence), where the guest was goes to stderr first
/// (`trace::report`). Returns how it ran and what `host` saw of its calls.
pub fn run_with(
    vm: &mut Vm,
    host: &mut dyn Responder,
    trace: Option<&mut dyn Write>,
) -> Result<(Ran, Calls), Box<dyn Error>> {
    let mut trace = trace.map(|out| Trace::start(vm, out)).transpose()?;
    let mut host = Counting { host, calls: Calls::default() };
    loop {
        let ran = vm.run(&mut host);
        let failed =
            matches!(ran, Err(_) | Ok(Ran::Exited(Exit::KernelPanic | Exit::Violation(_))));
        if failed && let Ok(report) = trace::report(vm) {
            eprint!("pbox: where the guest was:\n{report}");
        }
        match ran {
            Ok(Ran::Debug { pc, dr6 }) if let Some(trace) = &mut trace => {
                if let Some(at) = trace::debugged(vm, pc, dr6)? {
                    trace.hit(vm, at, host.calls.responses as usize)?;
                }
            }
            Ok(Ran::Signal) => {}
            ran => return Ok((ran?, host.calls)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `test` (its path) in a process of its own, for a limit or fds
    /// the other tests mustn't share, and asserts it passed; true in that
    /// process, where the test goes on.
    pub(crate) fn run_alone(test: &str) -> bool {
        const ALONE: &str = "PBOX_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let mut alone = std::process::Command::new(std::env::current_exe().unwrap());
        let ran = alone.args(["--exact", test]).env(ALONE, "1").output().unwrap();
        let said = String::from_utf8_lossy(&ran.stdout);
        assert!(ran.status.success() && said.contains("1 passed"), "{said}");
        false
    }

    /// The host is checked for exactly the features the kernel is built
    /// with (`.cargo/config.toml`'s bare-metal flags), which this host has.
    #[test]
    fn the_host_check_names_the_kernels_features() {
        let config = include_str!("../../.cargo/config.toml");
        let built: Vec<&str> =
            config.lines().map(str::trim).filter(|l| l.contains("-Ctarget-feature=")).collect();
        let names = kernel_features().map(|(name, _)| format!("+{name}"));
        let checked = format!("\"-Ctarget-feature={}\",", names.join(","));
        assert_eq!(built, [checked.as_str()], "the bare-metal target's flags");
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
