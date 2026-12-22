//! Command-line options for running an image or replaying a journal.
use super::args::{reference, usage, value};
use super::launch;
use super::{pid, stat_form};
use picobox::EnvConfig;
use picobox_runtime::env::{Foreground, Mode, ServerMode};
use picobox_runtime::journal;
use std::error::Error;
use std::path::Path;

/// Shared flags precede the image. Only run reads stdin or collects stats.
pub(super) fn run_command(
    data: &Path,
    rest: &[&str],
    mut mode: Mode,
) -> Result<(), Box<dyn Error>> {
    let mut env = EnvConfig::default();
    let mut vars = Vec::new();
    let mut args = rest.iter().copied();
    env.image = loop {
        let arg = args.next().unwrap_or_else(|| usage());
        match (arg, &mut mode) {
            ("-i", Mode::Foreground(f)) => f.stdin = true,
            ("--trace", Mode::Foreground(f)) => f.trace = true,
            (flag, Mode::Foreground(f)) if let Some(form) = stat_form(flag) => f.stat = Some(form),
            ("--entrypoint", Mode::Foreground(f)) => f.entrypoint = Some(value(&mut args).into()),
            ("--name", Mode::Serve(_)) => env.name = Some(value(&mut args).into()),
            ("--no-publish", _) => env.no_publish = true,
            ("--end-with", Mode::Serve(start)) => {
                *start = ServerMode::Detached(Some(pid(value(&mut args))?));
            }
            ("--console", _) => env.console = true,
            ("--journal", _) => env.journal = Some(value(&mut args).into()),
            ("-w", _) => env.workdir = Some(value(&mut args).into()),
            ("-e", _) => {
                let var = value(&mut args);
                let pair = var.split_once('=').filter(|(name, _)| !name.is_empty());
                vars.push(pair.ok_or_else(|| format!("-e {var}: not K=V"))?);
            }
            ("-m", _) => env.memory = Some(picobox_client::memory_size(value(&mut args))?),
            (image, _) => break reference(image).into(),
        }
    };
    match &mut mode {
        Mode::Foreground(f) => f.args = args.map(String::from).collect(),
        Mode::Serve(_) if args.next().is_some() => usage(),
        Mode::Serve(_) => {}
    }
    launch::image(data, env, &vars, mode)
}

/// `pbox replay [flags] <journal>`: run a journal's run again, offline,
/// checking it asks for as many responses as were recorded and exits as
/// it did, looked at as the flags say.
pub(super) fn replay(data: &Path, flags: &[&str], file: &str) -> Result<(), Box<dyn Error>> {
    let (mut console, mut foreground) = (false, Foreground::default());
    for &flag in flags {
        match flag {
            "--console" => console = true,
            "--trace" => foreground.trace = true,
            _ if let Some(form) = stat_form(flag) => foreground.stat = Some(form),
            _ => usage(),
        }
    }
    foreground.replay(data, file, console)
}

/// `pbox journal <file>`: the journal's events, a line each.
pub(super) fn journal(file: &str) -> Result<(), Box<dyn Error>> {
    print!("{}", journal::show(&journal::read(file.as_ref())?)?);
    Ok(())
}
