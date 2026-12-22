//! The `pbox` command (`args::USAGE`; the README's Commands table says what
//! each does, `docs/running.md` how), but for the commands of images,
//! which it execs `pbox-oci` for (pbox-oci.rs).

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod args;
mod envs;
mod exec;
mod launch;
mod run;

use launch::Mode;
use picobox::{Env, Source};
use picobox_client::Request;
use picobox_client::registry::if_there;
use picobox_runtime::counts;
use picobox_runtime::{COMMIT, store};
use std::error::Error;
use std::io::{self, Write};
use std::process;

fn main() {
    raise_fd_limit();
    if let Err(e) = pbox() {
        eprintln!("pbox: {e}");
        process::exit(1);
    }
}

/// Each guest socket is two host fds (the socket and its epoll), too many
/// for the usual soft limit of 1024; as docker and Go do, it goes up to
/// the hard one.
fn raise_fd_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: the kernel writes the rlimit `limit` is.
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    limit.rlim_cur = limit.rlim_max;
    // SAFETY: the kernel reads the rlimit `limit` is.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
}

fn pbox() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let data = &store::data_dir();
    match args.as_slice() {
        ["--launch", owner] => launch::managed(data, owner.parse()?),
        ["--version"] => {
            println!("pbox {}", COMMIT);
            Ok(())
        }
        ["--help" | "-h" | "help"] => {
            println!("{}", args::USAGE);
            Ok(())
        }
        // Environments
        ["run", rest @ ..] => run::run_command(data, rest, Mode::Foreground(Default::default())),
        ["create", rest @ ..] => run::run_command(data, rest, Mode::Serve(None)),
        ["exec", rest @ ..] => exec::exec_command(data, rest),
        ["stop", name] => Ok(Env::open(data, name)?.stop()?),
        ["cp", from, dest] => envs::cp(data, from, dest),
        ["ps"] => envs::ps(data),
        // Snapshots and branches
        [action @ ("branch" | "snapshot"), name]
            if !name.contains('/')
                && let Some(source) = if_there(Env::open(data, name))? =>
        {
            if *action == "branch" {
                let copy = source.branch()?;
                let unreachable = copy.status().map_or_default(|status| status.unreachable);
                for why in unreachable {
                    let _ = writeln!(io::stderr(), "{why}");
                }
                announce(copy)
            } else {
                announce(source.snapshot()?)
            }
        }
        [action @ ("branch" | "snapshot"), file, flags @ ..] => {
            let at = match flags {
                [] => None,
                ["--at", n] => Some(envs::at(n)?),
                _ => args::usage(),
            };
            let path = (*file).to_owned();
            let request = if *action == "branch" {
                Request::Branch { path, at }
            } else {
                Request::Snapshot { path, at }
            };
            launch::serve(data, request, None)
        }
        ["checkpoint", name, checkpoint] => {
            println!("{}", Env::open(data, name)?.checkpoint(checkpoint)?.display());
            Ok(())
        }
        // Journals
        ["replay", flags @ .., file] => run::replay(data, flags, file),
        ["journal", file] => run::journal(file),
        _ => exec_pbox_oci(),
    }
}

/// The commands of images (pull, load, build, local, and gc): exec
/// `pbox-oci`, so `pbox` links none of their code (running.md).
fn exec_pbox_oci() -> Result<(), Box<dyn Error>> {
    use std::os::unix::process::CommandExt;
    let e = launch::oci()?.args(std::env::args_os().skip(1)).exec();
    Err(format!("pbox-oci: {e}").into())
}

/// The stat a flag asks for, if it is `--stat` or `--stat=json`.
fn stat_form(flag: &str) -> Option<counts::Form> {
    match flag {
        "--stat" => Some(counts::Form::Lines),
        "--stat=json" => Some(counts::Form::Json),
        _ => None,
    }
}

/// The CLI owns only this copy. On error return and drop it. On success
/// exit with the copy still running for the caller that received its name.
fn announce(copy: impl Source) -> Result<(), Box<dyn Error>> {
    writeln!(io::stdout(), "{}", copy.name())?;
    process::exit(0)
}
