//! What both binaries parse their arguments with, `pbox` and
//! `pbox-images` (pbox-images.rs), and the usage of both: a user types `pbox`
//! for either's commands.

use std::error::Error;
use std::process;

pub const USAGE: &str = "usage: pbox pull <image> | pbox load <image> (docker save's, on stdin) | pbox gc [--dry-run] [--blobs] [<image>...]
       pbox build [-t <image>] [-f <Dockerfile>] [--build-arg K=V]... [--no-cache] [-m <size>] <context> | pbox build --replay sha256:<hex>
       pbox run [-i] [-d] [--publish <127.x.y.z> | --no-publish] [--console] [--trace[=syscalls|summary|allocs|frames|faults]] [--stat[=json]] [--name <name>] [-w <dir>] [-e K=V]... [-m <size>]
                [--journal <file>] [--sample <samples>] [--entrypoint <cmd>] [--end-with <pid>] <image> [args]...
       pbox exec [-i] [-t] [-u <user>[:<group>]] [-w <dir>] [-e K=V]... [--index <file>] [--stat[=json]] <name> <cmd>...
       pbox snapshot <name> (a live environment to a snapshot: read-only, point in time, copy-on-write, in memory)
       pbox branch <snapshot> [--copies <n>] (to a live environment; of an environment, a copy of it; --copies, n at one pause)
       pbox checkpoint <snapshot> <checkpoint> (to bytes, <journal>.<checkpoint>.checkpoint beside its journal; of an environment, its snapshot's) | pbox restore <file> [--end-with <pid>] (bytes to a snapshot)
       pbox replay <journal> --at <index> [--end-with <pid>] (a journal's first events to a snapshot)
       pbox branch <file> | pbox branch <journal> --at <index> [--end-with <pid>] (a restore or a replay, branched, the snapshot then stopped)
       pbox image <name> <image> | pbox cp <name>:<path> <dest>
       pbox stop <name> | pbox rm -f <name> | pbox ps [--json] (or ls)
       pbox replay [--console] [--trace[=syscalls|summary|allocs|frames|faults]] [--stat[=json]] [--sample <samples>] <journal>
       pbox report <samples> (its kernel functions, of a run's or replay's --sample)
       pbox journal [-v] <file> | pbox journal --flatten <file>
       pbox --version (the commit it was built from, -dirty if with uncommitted changes)";

/// The value of an option that takes one: the next argument.
pub fn value<'a>(args: &mut impl Iterator<Item = &'a str>) -> &'a str {
    args.next().unwrap_or_else(|| usage())
}

/// `arg` as an image reference, never an option: one pbox doesn't know
/// (`pbox run --bogus`) would otherwise be pulled, `docker.io/library/--bogus`.
pub fn reference(arg: &str) -> &str {
    if arg.starts_with('-') {
        eprintln!("pbox: {arg}: unknown option");
        process::exit(2);
    }
    arg
}

pub fn usage() -> ! {
    eprintln!("{USAGE}");
    process::exit(2);
}

/// A size as docker's `-m` takes it: bytes, or with b, k, m, or g.
pub fn memory(size: &str) -> Result<u64, Box<dyn Error>> {
    let digits = size.find(|c: char| !c.is_ascii_digit()).unwrap_or(size.len());
    let unit = match &size[digits..].to_ascii_lowercase()[..] {
        "" | "b" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return Err(format!("{size}: not a size (512m, 2g)").into()),
    };
    let n: u64 = size[..digits].parse().map_err(|_| format!("{size}: not a size"))?;
    Ok(n.checked_mul(unit).ok_or(format!("{size}: too large"))?)
}
