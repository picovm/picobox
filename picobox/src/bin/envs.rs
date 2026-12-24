//! `pbox ps`, file transfers, and options shared by branch and load.

use super::args::usage;
use picobox::{Env, Upload};
use std::error::Error;
use std::path::Path;

/// Both directions use the final destination path.
pub(super) fn cp(data: &Path, from: &str, dest: &str) -> Result<(), Box<dyn Error>> {
    if let Some((env, path)) = from.split_once(':') {
        Env::open(data, env)?.download(path, Path::new(dest))?;
    } else if let Some((env, path)) = dest.split_once(':') {
        Env::open(data, env)?.upload(Upload::from_path(Path::new(from))?, path)?;
    } else {
        usage()
    }
    Ok(())
}

/// `pbox ps`: the environments and snapshots there are
/// (`picobox::list`), oldest first, a line each: its name,
/// image, memory, address, and the source it was copied from and at what
/// index.
pub(super) fn ps(data: &Path) -> Result<(), Box<dyn Error>> {
    let mut all = picobox::list(data)?;
    all.sort_by_key(|status| status.started);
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

/// `--at`'s index.
pub(super) fn at(n: &str) -> Result<u64, Box<dyn Error>> {
    Ok(n.parse().map_err(|_| format!("{n}: not an index"))?)
}
