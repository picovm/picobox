//! The host's side, but for the VMM, in two layers over the store of
//! images (`store`, `image`: the data directory, as picobox-oci pulls and
//! converts them into it):
//! - `env` starts and serves VMs and frozen snapshots. The CLI, Python
//!   and image builder reach them through `picobox-client`.
//! - the engine: a VM with our kernel, booted (`boot`) and run (`run`) with
//!   what answers its calls, a `picobox_vmm::Responder`: a live host (`live`),
//!   recorded (`record`) to a journal (`journal`), or a journal's
//!   (`replay`); checkpoints, counts and traces of it. `pbox`'s foreground
//!   run and replay use it too. The VM's own types are `picobox_vmm`'s.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub use picobox_client::protocol::Exec;
pub use store::mapped::{Image, ImageFile};
pub mod checkpoint;
pub mod counts;
pub mod env;
pub mod image;
pub mod journal;
pub mod live;
pub mod record;
pub mod replay;
pub mod store;
pub mod trace;

use counts::{Calls, Counting};
use picobox_abi::*;
use picobox_vmm::{Exit, Responder, RunOutcome, Vm};
use std::error::Error;
use std::io::{self, IoSlice, Write};
use std::path::Path;
use trace::Trace;

/// The build commit printed by `pbox --version`, with `-dirty` for local changes.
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

/// Write a frame without copying its parts into a contiguous allocation.
fn write_parts<const N: usize>(out: &mut impl Write, buffers: [&[u8]; N]) -> io::Result<()> {
    let mut slices = buffers.map(IoSlice::new);
    let mut parts = &mut slices[..];
    while !parts.is_empty() {
        let written = match out.write_vectored(parts) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            written => written?,
        };
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        IoSlice::advance_slices(&mut parts, written);
    }
    Ok(())
}

/// An empty argument list starts init as a command server.
#[derive(Clone, Debug, PartialEq)]
pub struct BootConfig {
    /// The command; its directory is made if missing, and its user is
    /// every later command's unless that command names its own.
    pub exec: Exec,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// RAM, in bytes, a whole number of pages: 64 MiB at least.
    pub ram: u64,
}

impl BootConfig {
    /// Encode once for the VM and its recording.
    pub fn boot_block(&self) -> io::Result<Vec<u8>> {
        let Exec { cwd, user, argv, env } = &self.exec;
        let head = Boot { boot_time_ns: self.boot_time_ns, console: false, ram: self.ram };
        control::Command::message(&head.header(), 0, cwd, user, argv, env)
            .ok_or(io::ErrorKind::InvalidInput.into())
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

/// A fresh VM, with our kernel, to do `run` on `image`. The kernel sends its log as
/// `console` says. Its RAM and image must be within abi's limits
/// (`within_limits`), and its command within the call area. The kernel's
/// file is the data directory `data`'s (`kernel`).
pub fn boot(data: &Path, image: &Image, boot: &[u8], console: bool) -> Result<Vm, Box<dyn Error>> {
    within_limits(read_boot(boot).0.ram, image.layers_end(), image.meta.mapped_len() as u64)?;
    if boot.len() > (HYPERCALL_AREA.1 - HYPERCALL_AREA.0) as usize {
        return Err("the command and its environment are too long".into());
    }
    host_has_kernel_features()?;
    let mut vm = Vm::new(&image.for_vm(data)?, boot)?;
    let block = &mut vm.memory.guest_bytes_mut()[HYPERCALL_AREA.0 as usize..];
    set_console(block, console);
    Ok(vm)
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

/// `vm.run` until it ends or `host` stops it: a signal that interrupted
/// it (`RunOutcome::Interrupted`: a terminal's Ctrl-Z and `fg`, say) is run on from.
/// On a kernel panic, guest violation or host error, report where the
/// guest stopped before returning.
pub fn run(vm: &mut Vm, host: &mut dyn Responder) -> Result<RunOutcome, Box<dyn Error>> {
    loop {
        let ran = vm.run(host);
        let failed =
            matches!(ran, Err(_) | Ok(RunOutcome::Exited(Exit::KernelPanic | Exit::Violation(_))));
        if failed && let Ok(report) = trace::report(vm) {
            eprint!("pbox: where the guest was:\n{report}");
        }
        if !matches!(ran, Ok(RunOutcome::Interrupted)) {
            return ran;
        }
    }
}

/// Count responses and first stdout for statistics. A trace also uses the
/// response count to label each hit.
pub fn run_with(
    vm: &mut Vm,
    host: &mut dyn Responder,
    trace: Option<&mut dyn Write>,
) -> Result<(RunOutcome, Calls), Box<dyn Error>> {
    let mut trace = trace.map(|out| Trace::start(vm, out)).transpose()?;
    let mut host = Counting { host, calls: Calls::default() };
    loop {
        match run(vm, &mut host)? {
            RunOutcome::Debug { pc, dr6 } if let Some(trace) = &mut trace => {
                if let Some(at) = trace::debugged(vm, pc, dr6)? {
                    trace.hit(vm, at, host.calls.responses as usize)?;
                }
            }
            ran => return Ok((ran, host.calls)),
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
