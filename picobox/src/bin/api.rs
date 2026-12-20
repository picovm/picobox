//! The executable interface for clients. One JSON line on stdin, handled
//! by a fresh process. A run becomes the VM server. Live commands and
//! in-memory copies go straight to that server's Unix socket.
use super::{args, print_name, run};
use picobox::Source;
use picobox_client::Request;
use picobox_runtime::env::{self, Saved};
use picobox_runtime::{image, store};
use std::error::Error;
use std::io;
use std::path::Path;

fn saved(path: &str, at: Option<usize>) -> Saved<'_> {
    match at {
        Some(at) => Saved::Journal { file: path, at },
        None => Saved::Checkpoint(path),
    }
}

pub(super) fn request(data: &Path, owner: Option<u32>) -> Result<(), Box<dyn Error>> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let request = serde_json::from_str(&line)?;
    match request {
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
