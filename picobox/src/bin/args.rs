//! What both binaries parse their arguments with, `pbox` and `pbox-oci`
//! (pbox-oci.rs), and the usage of both: a user types `pbox` for either's
//! commands.

use std::error::Error;
use std::process;

pub const USAGE: &str = "usage: pbox <command> (docs/running.md and environments.md say more)

Environments:
  pbox run [-i] [-d] [--name <name>] [-e K=V]... [-w <dir>] [-m <size>]
           [--publish <127.x.y.z> | --no-publish] [--entrypoint <cmd>] [--journal <file>]
           [--console] [--trace] [--stat[=json]] <image> [args]...
  pbox exec [-i] [-t] [-u <user>[:<group>]] [-w <dir>] [-e K=V]... [--index <file>]
            [--stat[=json]] <name> <cmd>...
  pbox cp <name>:<path> <dest> | pbox cp <src> <name>:<path>
  pbox stop <name> | pbox rm -f <name>
  pbox ps [--json]                      (or ls)

Snapshots and branches:
  pbox snapshot <name>                  a live environment, frozen in memory
  pbox branch <snapshot>                a live copy of it
  pbox checkpoint <snapshot> <name>     the snapshot to bytes, beside its journal
  pbox restore <file>                   bytes back to a snapshot
  pbox branch <file> | <journal> --at <index>   restored or replayed, then branched

Journals:
  pbox replay [--console] [--trace] [--stat[=json]] <journal>
  pbox replay <journal> --at <index>    its first events to a snapshot
  pbox journal <file>

Images:
  pbox pull <image>
  pbox load <image>                     docker save's output, on stdin
  pbox build [-t <image>] [-f <Dockerfile>] [--build-arg K=V]... [--no-cache] [-m <size>]
             <context>
  pbox gc [<image>...]

pbox --version, pbox --help";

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
