//! `pbox`'s commands of environments and snapshots but `run`, `exec`, and `stop`:
//! snapshot, branch, checkpoint, restore, `replay --at`, ps, and cp (both ways).

use super::args::usage;
use super::{pid, print_name};
use picobox_runtime::env::{Env, Packed, Snapshot, branches};
use std::error::Error;
use std::path::Path;

/// `pbox cp <name>:<path> <dest>`: the environment's `path` copied out
/// (`Env::download`). As docker cp: into a directory there under the
/// path's name, but a `dir/.`'s contents into it. `pbox cp <src>
/// <name>:<path>`: the host's `src` copied in (`Env::upload`): a file to
/// `path`, or into it if a directory there; a directory's contents into
/// `path`, as docker cp's `dir/.`.
pub(super) fn cp(data: &Path, from: &str, dest: &str) -> Result<(), Box<dyn Error>> {
    let Some((env, path)) = from.split_once(':') else {
        let Some((env, path)) = dest.split_once(':') else { usage() };
        return Env::open(data, env)?.upload(Packed::of(Path::new(from))?, path).map(drop);
    };
    let file_name = Path::new(path).file_name().unwrap_or_default();
    let dest = Path::new(dest);
    let into = dest.is_dir() && !path.ends_with("/.");
    let dest = if into { dest.join(file_name) } else { dest.to_owned() };
    Env::open(data, env)?.download(path, &dest)
}

/// `pbox snapshot <name>`: the live environment frozen in memory.
pub(super) fn snapshot(data: &Path, name: &str) -> Result<(), Box<dyn Error>> {
    print_name(Env::open(data, name)?.snapshot()?.name())
}

/// `pbox branch <name>`: a live copy of the environment or snapshot at `socket`.
pub(super) fn branch(socket: &Path) -> Result<(), Box<dyn Error>> {
    print_copy(&branches(socket, 1)?[0])
}

/// `pbox branch <journal> --at <index>`.
pub(super) fn branch_at(
    data: &Path,
    journal: &str,
    n: &str,
    owner: &[&str],
) -> Result<(), Box<dyn Error>> {
    let end_with = end_with(owner)?;
    branched(&picobox_runtime::env::replay(data, journal, at(n)?, end_with, false)?)
}

/// `pbox branch <file>`, a checkpoint's.
pub(super) fn branch_checkpoint(
    data: &Path,
    file: &str,
    owner: &[&str],
) -> Result<(), Box<dyn Error>> {
    let end_with = end_with(owner)?;
    branched(&picobox_runtime::env::restore(data, file, end_with, false)?)
}

/// `pbox checkpoint <name> <checkpoint>`: the snapshot's or the
/// environment's (`Snapshot::checkpoint`), its file's path printed.
pub(super) fn checkpoint(data: &Path, name: &str, checkpoint: &str) -> Result<(), Box<dyn Error>> {
    let file = match Env::open(data, name) {
        Ok(env) => env.checkpoint(checkpoint)?,
        Err(_) => Snapshot::open(data, name)?.checkpoint(checkpoint)?,
    };
    println!("{}", file.display());
    Ok(())
}

/// `pbox restore <file>`: the checkpoint back to a snapshot.
pub(super) fn restore(data: &Path, file: &str, owner: &[&str]) -> Result<(), Box<dyn Error>> {
    let end_with = end_with(owner)?;
    print_name(picobox_runtime::env::restore(data, file, end_with, true)?.name())
}

/// `pbox replay <journal> --at <index>`: its first events to a snapshot.
pub(super) fn replay_at(
    data: &Path,
    journal: &str,
    n: &str,
    owner: &[&str],
) -> Result<(), Box<dyn Error>> {
    let end_with = end_with(owner)?;
    print_name(picobox_runtime::env::replay(data, journal, at(n)?, end_with, true)?.name())
}

/// `pbox ps` (or `ls`): the environments and snapshots there are
/// (`picobox_runtime::env::list`), oldest first, a line each: its name,
/// image, memory, address, and the source it was copied from and at what
/// index. With `--json`, a record a line, as it is.
pub(super) fn ps(data: &Path, json: bool) -> Result<(), Box<dyn Error>> {
    let mut all = picobox_runtime::env::list(data)?;
    all.sort_by_key(|status| status.started);
    if json {
        all.iter().for_each(|status| println!("{}", serde_json::to_string(status).unwrap()));
        return Ok(());
    }
    for status in all {
        let mib = status.memory as f64 / (1 << 20) as f64;
        let addr = status.addr.map_or(String::new(), |addr| format!("  {addr}"));
        let from = status
            .parent
            .map_or(String::new(), |parent| format!("  from {} at {}", parent.name, parent.index));
        println!("{}  {}  {mib:.1} MiB{addr}{from}", status.name, status.image);
    }
    Ok(())
}

/// `pbox branch` of a checkpoint or `--at`: a new environment from the
/// restored or replayed `snapshot`, which is then stopped (its name
/// printed even if the stop fails, so it can be stopped).
fn branched(snapshot: &Snapshot) -> Result<(), Box<dyn Error>> {
    let branched = snapshot.branch();
    let stopped = snapshot.stop();
    print_copy(&branched?)?;
    Ok(stopped?)
}

/// A branch's name, printed, and on stderr why each listener the host
/// couldn't take at its address is the guest's alone (`Listing::unreachable`).
fn print_copy(copy: &Env) -> Result<(), Box<dyn Error>> {
    let unreachable = copy.status().map_or_default(|status| status.unreachable);
    for why in unreachable {
        eprintln!("{why}");
    }
    print_name(copy.name())
}

/// `restore`'s, `replay --at`'s, and `branch <file>`'s or `--at`'s owner: none,
/// or `--end-with <pid>`.
fn end_with(owner: &[&str]) -> Result<Option<u32>, Box<dyn Error>> {
    match owner {
        [] => Ok(None),
        ["--end-with", n] => Ok(Some(pid(n)?)),
        _ => usage(),
    }
}

/// `--at`'s index.
fn at(n: &str) -> Result<usize, Box<dyn Error>> {
    Ok(n.parse().map_err(|_| format!("{n}: not an index"))?)
}
