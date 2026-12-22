//! Recover guest state and its journal position before binding a new server.

use super::absolute;
use super::branch::BranchState;
use crate::checkpoint::Checkpoint;
use crate::journal::{self, Header, Prefix};
use crate::live::HostIo;
use crate::replay::Replay;
use crate::store;
use picobox_abi::Channel;
use picobox_vmm::{Ran, Vm, VmState};
use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::path::Path;

/// A saved point to branch once or keep as a snapshot.
pub struct Saved<'a> {
    pub file: &'a Path,
    /// An index selects a journal prefix. Without one, the file is a checkpoint.
    pub at: Option<usize>,
}

/// Replaying has already created the KVM VM a branch needs.
#[expect(clippy::large_enum_variant, reason = "one temporary on the host stack per start")]
pub(super) enum Loaded {
    Running(Vm),
    Frozen(VmState),
}

impl Saved<'_> {
    pub(super) fn load(&self, data: &Path) -> Result<(Loaded, BranchState), Box<dyn Error>> {
        let file = self.file;
        let (file, checkpoint, n) = if let Some(at) = self.at {
            let file = absolute(file)?;
            let nearest = nearest_checkpoint(&file, at as u64)?;
            (file, nearest, at as u64)
        } else {
            let input = File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
            let checkpoint = Checkpoint::open(input)?;
            let journal = file.with_file_name(&checkpoint.journal.name);
            let index = checkpoint.index;
            (absolute(&journal)?, Some(checkpoint), index)
        };
        // There, read or not: its branches' journals point at it.
        fs::metadata(&file).map_err(|e| format!("{file}: {e}"))?;
        let live_image = |header: &Header| {
            if !header.run.exec.argv.is_empty() {
                return Err("not a live environment's journal".into());
            }
            store::local_image(data, &header.image)
        };
        let (header, loaded, end, is_branch) = match checkpoint {
            None => {
                let recorded = journal::read_from(file.as_ref(), 0, Some(n))?;
                let (header, events) = journal::parse(&recorded.bytes)?;
                let image = live_image(&header)?;
                let vm = crate::boot(data, &image, &header.run, false)?;
                let replay = Replay::from_events(Quiet, events, 0, recorded.bytes.len() as u64);
                let (loaded, end) = replay_to(vm, replay, n)?;
                (header, loaded, end, recorded.is_branch)
            }
            Some(mut checkpoint) => {
                let image = live_image(&checkpoint.header)?;
                let state = checkpoint.read(data, &image)?;
                let (loaded, end) = if checkpoint.index < n {
                    let start = checkpoint.journal.end;
                    let count = n - checkpoint.index;
                    let suffix = journal::read_from(file.as_ref(), start, Some(count))?;
                    let end = start + suffix.bytes.len() as u64;
                    let replay =
                        Replay::from_events(Quiet, &suffix.bytes, checkpoint.index as usize, end);
                    replay_to(state.resume()?, replay, n)?
                } else {
                    (Loaded::Frozen(state), checkpoint.journal.end)
                };
                // A boot checkpoint can supply the prefix of a branch.
                let inherited = !Path::new(&file).ends_with(&checkpoint.journal.name);
                (checkpoint.header, loaded, end, inherited || checkpoint.journal.is_branch)
            }
        };
        let journal = Some(Prefix { name: file, end, is_branch });
        // Restores inherit no host listeners.
        let listeners = Vec::new();
        Ok((loaded, BranchState { header, journal, index: n, console: false, listeners }))
    }
}

/// The latest checkpoint on this history. A parent can keep recording
/// after a fork, so its index alone cannot tell whether we share it.
fn nearest_checkpoint(file: &str, n: u64) -> Result<Option<Checkpoint>, Box<dyn Error>> {
    let path = Path::new(file);
    let journal = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let dir = path.parent().unwrap();
    let mut candidates = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if name.ends_with(".checkpoint") && entry.file_type()?.is_file() {
            candidates.push(name);
        }
    }
    let mut nearest: Option<Checkpoint> = None;
    let mut name = journal.to_string_lossy().into_owned();
    let mut cut = u64::MAX;
    let mut may_branch = true;
    loop {
        let prefix = format!("{name}.");
        for found in &candidates {
            if !found.starts_with(&prefix) {
                continue;
            }
            // A root's prefix also matches unrelated branches.
            let Ok(file) = File::open(dir.join(found)) else { continue };
            let Ok(cp) = Checkpoint::open(file) else { continue };
            if cp.journal.name != name || cp.journal.end > cut || cp.index > n {
                continue;
            }
            if cp.index == n {
                return Ok(Some(cp));
            }
            if nearest.as_ref().is_none_or(|best| cp.index > best.index) {
                nearest = Some(cp);
            }
        }
        let path = dir.join(&name);
        if candidates.is_empty() || !may_branch || !path.is_file() {
            break;
        }
        let header = journal::read_field(&mut File::open(path)?)?;
        let Some(parent) = journal::parent(&header)? else { break };
        // A branch can rewind before its own parent's fork.
        cut = cut.min(parent.end);
        if nearest.as_ref().is_some_and(|cp| cp.journal.end >= cut) {
            break;
        }
        name = parent.name;
        may_branch = parent.is_branch;
    }
    Ok(nearest)
}

/// Stop at event count `n`, keeping the VM and its logical journal position.
fn replay_to(
    mut vm: Vm,
    replay: Replay<'_, Quiet>,
    n: u64,
) -> Result<(Loaded, u64), Box<dyn Error>> {
    let mut replay = replay.until(n as usize);
    if n != 0 {
        match crate::run(&mut vm, &mut replay) {
            Ok(Ran::Stopped) => {}
            Ok(_) => return Err(format!("the journal has no event {n}").into()),
            Err(e) => return Err(format!("replaying to event {n}: {e}").into()),
        }
    }
    Ok((Loaded::Running(vm), replay.end()))
}

/// A replay's host to its point (`replay`): output dropped, no stdin.
struct Quiet;

impl HostIo for Quiet {
    fn output(&mut self, _: Channel, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}
