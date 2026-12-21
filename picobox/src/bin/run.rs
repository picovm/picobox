//! CLI flags and API requests meet at launch, before image resolution.
use super::args::{reference, usage, value};
use super::{pbox_oci, pid, print_name, stat_form};
use picobox::{Run, Source};
use picobox_client::Request;
use picobox_runtime::env::{self, Foreground, Saved, ServerMode};
use picobox_runtime::{journal, store};
use std::error::Error;
use std::io;
use std::path::Path;
use std::process;
use std::time::Instant;

enum Mode {
    Serve(ServerMode),
    Foreground(Foreground),
}

/// One JSON line on stdin. An owned start becomes the server.
pub(super) fn request(data: &Path, owner: Option<u32>) -> Result<(), Box<dyn Error>> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let start = ServerMode::api(owner);
    match serde_json::from_str(&line)? {
        Request::Run(env) => launch(data, env, &[], Mode::Serve(start)),
        Request::Branch { path, at } => {
            print_name(Saved { file: &path, at }.branch(data, start)?.name())
        }
        Request::Snapshot { path, at } => {
            print_name(Saved { file: &path, at }.snapshot(data, start)?.name())
        }
    }
}

/// `pbox run`: its flags up to the image, the rest the command's.
pub(super) fn run_command(data: &Path, rest: &[&str]) -> Result<(), Box<dyn Error>> {
    let mut env = Run::default();
    let mut foreground = Foreground::default();
    let mut detach = false;
    let mut owner = None;
    let mut vars = Vec::new();
    let mut args = rest.iter().copied();
    env.image = loop {
        match args.next() {
            Some("-i") => foreground.stdin = true,
            Some("-d") => detach = true,
            Some("--console") => env.console = true,
            Some("--trace") => foreground.trace = true,
            Some(flag) if let Some(form) = stat_form(flag) => {
                foreground.stat = Some(form);
            }
            Some("--rm") => {} // an environment leaves nothing
            Some("--journal") => env.journal = Some(value(&mut args).into()),
            Some("--entrypoint") => env.entrypoint = Some(value(&mut args).into()),
            Some("--name") => env.name = Some(value(&mut args).into()),
            Some("--no-publish") => env.publish = Some(false),
            Some("-w") => env.workdir = Some(value(&mut args).into()),
            Some("-e") => vars.push(value(&mut args)),
            Some("-m") => env.memory = Some(value(&mut args).into()),
            Some("--end-with") => owner = Some(pid(value(&mut args))?),
            Some(image) => break reference(image).into(),
            None => usage(),
        }
    };
    env.args = args.map(String::from).collect();
    let mode = if detach {
        if foreground.trace {
            return Err("--trace traces a run, not an environment (-d)".into());
        }
        if foreground.stat.is_some() {
            return Err("--stat counts a run, not an environment (-d)".into());
        }
        Mode::Serve(ServerMode::api(owner))
    } else {
        if env.publish == Some(false) {
            return Err("--no-publish is for an environment (-d)".into());
        }
        if owner.is_some() {
            return Err("--end-with is for an environment (-d)".into());
        }
        Mode::Foreground(foreground)
    };
    launch(data, env, &vars, mode)
}

fn launch(data: &Path, env: Run, vars: &[&str], mode: Mode) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let reference = &env.image;
    let image = if let Some(image) = store::local(data, reference)? {
        image
    } else {
        // Pull a missing image or rebuild its files with the current init.
        let status = pbox_oci()?.args(["local", reference]).status()?;
        if !status.success() {
            process::exit(status.code().unwrap_or(1));
        }
        store::local(data, reference)?.ok_or("the image made local is gone")?
    };
    let (image, mut header) = env::plan(data, image, &env)?;
    // An environment (-d) with none runs none; a run needs one.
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
        Mode::Serve(start) => print_name(env::run(data, &image, header, env, start)?.name()),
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
