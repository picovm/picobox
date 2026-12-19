//! The executable interface for clients. One JSON line on stdin, followed
//! by raw bytes for write. A run becomes the VM server. Live commands and
//! in-memory copies go straight to that server's Unix socket.
use super::{args, print_name, run};
use picobox::Request;
use picobox_runtime::env::{self, Env, Saved, Source};
use picobox_runtime::{image, store};
use std::error::Error;
use std::io::{self, Read, Write};
use std::path::Path;

fn saved(path: &str, at: Option<usize>) -> Saved<'_> {
    match at {
        Some(at) => Saved::Journal { file: path, at },
        None => Saved::Checkpoint(path),
    }
}

pub(super) fn serve(data: &Path, flags: &[&str]) {
    let result = super::envs::end_with(flags).and_then(|owner| request(data, owner));
    if let Err(e) = result {
        let errno = e
            .downcast_ref::<env::Failed>()
            .and_then(|f| f.errno)
            .or_else(|| e.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error));
        let ended = e
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::NotFound && e.raw_os_error().is_none());
        eprintln!("{}", serde_json::json!({"error":e.to_string(),"errno":errno,"ended":ended}));
        std::process::exit(1);
    }
}

fn request(data: &Path, owner: Option<u32>) -> Result<(), Box<dyn Error>> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let request = serde_json::from_str(&line)?;
    match request {
        Request::Sweep => {
            env::sweep(data)?;
        }
        Request::Version => {
            let commit = picobox_runtime::COMMIT;
            let dirty = if commit.ends_with("-dirty") { ".dirty" } else { "" };
            println!("{}+g{}{dirty}", env!("CARGO_PKG_VERSION"), &commit[..7]);
        }
        Request::Run(run) => {
            let opts = env::Options {
                memory: run.memory.as_deref().map(args::memory).transpose()?,
                journal: run.journal.as_deref(),
                name: run.name.as_deref(),
                entrypoint: run.entrypoint.as_deref(),
                no_publish: run.publish == Some(false),
                console: run.console,
                owner,
                ..Default::default()
            };
            let argv = run.args.iter().map(String::as_str).collect::<Vec<_>>();
            return run::detached(data, &run.image, &argv, opts);
        }
        Request::Branch { path, at } => {
            return print_name(saved(&path, at).branch(data, owner)?.name());
        }
        Request::Snapshot { path, at } => {
            return print_name(saved(&path, at).snapshot(data, owner)?.name());
        }
        Request::Read { name, inode, path } => {
            io::stdout().write_all(&Env::reopen(data, &name, inode)?.read(&path)?)?;
        }
        Request::Write { name, inode, path } => {
            let mut bytes = Vec::new();
            io::stdin().read_to_end(&mut bytes)?;
            println!("{}", Env::reopen(data, &name, inode)?.write(&path, &bytes)?);
        }
        Request::Upload { name, inode, local, path } => {
            let packed = env::Packed::of(Path::new(&local))?;
            println!("{}", Env::reopen(data, &name, inode)?.upload(packed, &path)?);
        }
        Request::Download { name, inode, local, path } => {
            Env::reopen(data, &name, inode)?.download(&path, Path::new(&local))?;
        }
        Request::Digest { image } => {
            if let Some(hex) = image::resolve(data, &image)? {
                println!("sha256:{hex}");
            }
        }
        Request::Gc { image } => {
            let gone = store::gc(data, &[&image])?;
            println!("{}", gone.iter().map(|(_, size)| size).sum::<u64>());
        }
    }
    Ok(())
}
