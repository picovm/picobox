//! The `pbox` command (`args::USAGE`; the README's Commands table says what
//! each does, `docs/running.md` how), but for the commands of images,
//! which it execs `pbox-oci` for (pbox-oci.rs). It takes docker's
//! arguments for `run`, `run -d`, `exec`, `stop`, and `rm -f`, so harnesses
//! that drive docker's command line can drive this one.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod api;
mod args;
mod envs;
mod exec;
mod run;

use picobox::{Env, Source};
use picobox_runtime::counts;
use picobox_runtime::env::{Saved, Start::Detached};
use picobox_runtime::{COMMIT, store};
use std::error::Error;
use std::{io, process};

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
        ["api", flags @ ..] => api::request(data, envs::end_with(flags)?),
        ["--version"] => {
            println!("pbox {}", COMMIT);
            Ok(())
        }
        ["--help" | "-h" | "help"] => {
            println!("{}", args::USAGE);
            Ok(())
        }
        // Environments
        ["run", rest @ ..] => run::run_command(data, rest),
        ["exec", rest @ ..] => exec::exec_command(data, rest),
        ["stop", name] | ["rm", "-f", name] => Ok(picobox::open(data, name)?.stop()?),
        ["cp", from, dest] => envs::cp(data, from, dest),
        ["ps" | "ls"] => envs::ps(data),
        // Snapshots and branches
        ["snapshot", name] => print_name(Env::open(data, name)?.snapshot()?.keep().name()),
        ["branch", name] if let Ok(source) = picobox::open(data, name) => {
            envs::print_copy(&source.branch()?.keep())
        }
        ["branch", journal, "--at", n, owner @ ..] => {
            let start = Detached(envs::end_with(owner)?);
            let saved = Saved { file: journal, at: Some(envs::at(n)?) };
            print_name(saved.branch(data, start)?.name())
        }
        ["branch", file, owner @ ..] => print_name(
            Saved { file, at: None }.branch(data, Detached(envs::end_with(owner)?))?.name(),
        ),
        ["checkpoint", name, checkpoint] => {
            println!("{}", picobox::open(data, name)?.checkpoint(checkpoint)?.display());
            Ok(())
        }
        ["restore", file, owner @ ..] => print_name(
            Saved { file, at: None }.snapshot(data, Detached(envs::end_with(owner)?))?.name(),
        ),
        // Journals
        ["replay", journal, "--at", n, owner @ ..] => {
            let start = Detached(envs::end_with(owner)?);
            let saved = Saved { file: journal, at: Some(envs::at(n)?) };
            print_name(saved.snapshot(data, start)?.name())
        }
        ["replay", flags @ .., file] => run::replay(data, flags, file),
        ["journal", file] => run::journal(file),
        _ => exec_pbox_oci(),
    }
}

/// The commands of images (pull, load, build, local, and gc): exec
/// `pbox-oci`, so `pbox` links none of their code (running.md).
fn exec_pbox_oci() -> Result<(), Box<dyn Error>> {
    use std::os::unix::process::CommandExt;
    let e = pbox_oci()?.args(std::env::args_os().skip(1)).exec();
    Err(format!("pbox-oci: {e}").into())
}

/// `pbox-oci`, the binary beside this one (one build: running.md).
fn pbox_oci() -> io::Result<process::Command> {
    Ok(process::Command::new(std::env::current_exe()?.with_file_name("pbox-oci")))
}

/// The stat a flag asks for, if it is `--stat` or `--stat=json`.
fn stat_form(flag: &str) -> Option<counts::Form> {
    match flag {
        "--stat" => Some(counts::Form::Lines),
        "--stat=json" => Some(counts::Form::Json),
        _ => None,
    }
}

/// A process id, `--end-with`'s.
fn pid(n: &str) -> Result<u32, Box<dyn Error>> {
    Ok(n.parse().map_err(|_| format!("{n}: not a process id"))?)
}

/// A new environment's or snapshot's name, printed (as `pbox run -d`'s is).
fn print_name(name: &str) -> Result<(), Box<dyn Error>> {
    println!("{name}");
    Ok(())
}
