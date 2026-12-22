//! Start a VM in this process or a detached child. The CLI and SDK
//! share this path after decoding their arguments or request.

use picobox::EnvConfig;
use picobox_client::Request;
use picobox_runtime::env::{self, Foreground, Saved, ServerMode};
use std::error::Error;
use std::path::Path;
use std::time::Instant;
use std::{io, process};

pub(super) enum Mode {
    Serve(ServerMode),
    Foreground(Foreground),
}

pub(super) fn serve(
    data: &Path,
    request: Request,
    start: ServerMode,
) -> Result<(), Box<dyn Error>> {
    match request {
        Request::Create(env) => image(data, env, &[], Mode::Serve(start)),
        Request::Branch { path, at } => Saved { file: &path, at }.branch(data, start),
        Request::Snapshot { path, at } => Saved { file: &path, at }.snapshot(data, start),
    }
}

pub(super) fn image(
    data: &Path,
    mut env: EnvConfig,
    vars: &[(&str, &str)],
    mode: Mode,
) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let (image, mut header) = if let Some(plan) = env::plan(data, &mut env)? {
        plan
    } else {
        // Pull a missing image or rebuild its files with the current init.
        let status = oci()?.args(["local", &env.image]).status()?;
        if !status.success() {
            process::exit(status.code().unwrap_or(1));
        }
        env::plan(data, &mut env)?.ok_or("the image made local is gone")?
    };
    if header.run.exec.argv.is_empty() && matches!(mode, Mode::Foreground(_)) {
        eprintln!("pbox: the image has no command; give one");
        process::exit(2);
    }
    for &(name, value) in vars {
        picobox_runtime::set_var(&mut header.run.exec.env, name, value);
    }
    match mode {
        Mode::Serve(start) => env::run(data, image, header, env, start),
        Mode::Foreground(foreground) => foreground.run(data, &image, header, env, started),
    }
}

/// `pbox-oci`, the binary beside this one (one build: running.md).
pub(super) fn oci() -> io::Result<process::Command> {
    Ok(process::Command::new(std::env::current_exe()?.with_file_name("pbox-oci")))
}
