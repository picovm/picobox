//! CLI and client starts meet at launch, before image resolution.
use super::args::{reference, usage, value};
use super::{pbox_oci, pid, stat_form};
use picobox::{EnvConfig, InitialCommand};
use picobox_client::Request;
use picobox_runtime::env::{self, Foreground, Saved, ServerMode};
use picobox_runtime::journal;
use std::error::Error;
use std::io;
use std::path::Path;
use std::process;
use std::time::Instant;

pub(super) enum Mode {
    Serve(ServerMode),
    Foreground(Foreground),
}

/// The client sends one request on stdin. This process becomes its server.
pub(super) fn request(data: &Path, owner: u32) -> Result<(), Box<dyn Error>> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let start = ServerMode::Child(owner);
    match serde_json::from_str(&line)? {
        Request::Create(env) => launch(data, env, &[], Mode::Serve(start)),
        Request::Branch { path, at } => Saved { file: &path, at }.branch(data, start),
        Request::Snapshot { path, at } => Saved { file: &path, at }.snapshot(data, start),
    }
}

/// Shared flags precede the image. Only run reads stdin or collects stats.
pub(super) fn run_command(
    data: &Path,
    rest: &[&str],
    mut mode: Mode,
) -> Result<(), Box<dyn Error>> {
    let mut env = EnvConfig::default();
    let mut entrypoint = None;
    let mut image_cmd = matches!(mode, Mode::Foreground(_));
    let mut vars = Vec::new();
    let mut args = rest.iter().copied();
    env.image = loop {
        let arg = args.next().unwrap_or_else(|| usage());
        match (arg, &mut mode) {
            ("-i", Mode::Foreground(f)) => f.stdin = true,
            ("--trace", Mode::Foreground(f)) => f.trace = true,
            (flag, Mode::Foreground(f)) if let Some(form) = stat_form(flag) => f.stat = Some(form),
            ("--entrypoint", Mode::Foreground(_)) => entrypoint = Some(value(&mut args).into()),
            ("--image-cmd", Mode::Serve(_)) => image_cmd = true,
            ("--name", Mode::Serve(_)) => env.name = Some(value(&mut args).into()),
            ("--no-publish", Mode::Serve(_)) => env.no_publish = true,
            ("--end-with", Mode::Serve(start)) => {
                *start = ServerMode::Child(pid(value(&mut args))?);
            }
            ("--console", _) => env.console = true,
            ("--journal", _) => env.journal = Some(value(&mut args).into()),
            ("-w", _) => env.workdir = Some(value(&mut args).into()),
            ("-e", _) => vars.push(value(&mut args)),
            ("-m", _) => env.memory = Some(picobox_client::memory_size(value(&mut args))?),
            (image, _) => break reference(image).into(),
        }
    };
    let args: Vec<_> = args.map(String::from).collect();
    if image_cmd || !args.is_empty() {
        env.command = InitialCommand::from_image(args, entrypoint);
    }
    launch(data, env, &vars, mode)
}

fn launch(
    data: &Path,
    mut env: EnvConfig,
    vars: &[&str],
    mode: Mode,
) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let (image, mut header) = if let Some(plan) = env::plan(data, &mut env)? {
        plan
    } else {
        // Pull a missing image or rebuild its files with the current init.
        let status = pbox_oci()?.args(["local", &env.image]).status()?;
        if !status.success() {
            process::exit(status.code().unwrap_or(1));
        }
        env::plan(data, &mut env)?.ok_or("the image made local is gone")?
    };
    if header.run.exec.argv.is_empty() && matches!(mode, Mode::Foreground(_)) {
        eprintln!("pbox: the image has no command; give one");
        process::exit(2);
    }
    for var in vars {
        let pair = var.split_once('=').filter(|(name, _)| !name.is_empty());
        let (name, value) = pair.ok_or_else(|| format!("-e {var}: not K=V"))?;
        picobox_runtime::set_var(&mut header.run.exec.env, name, value);
    }
    match mode {
        Mode::Serve(start) => env::run(data, image, header, env, start),
        Mode::Foreground(foreground) => foreground.run(data, &image, header, env, started),
    }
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
