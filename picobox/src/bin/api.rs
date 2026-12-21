//! The executable interface for clients. One JSON line on stdin, handled
//! by a fresh process. An owned start becomes the server. Live commands and
//! in-memory copies go straight to that server's Unix socket.
use super::{print_name, run};
use picobox::Source;
use picobox_client::Request;
use picobox_runtime::env::{Saved, Start};
use picobox_runtime::{image, store};
use std::error::Error;
use std::io;
use std::path::Path;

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
        Request::Run(env) => {
            return run::detached(data, env, owner);
        }
        Request::Branch { path, at } => {
            return print_name(Saved { file: &path, at }.branch(data, Start::api(owner))?.name());
        }
        Request::Snapshot { path, at } => {
            return print_name(Saved { file: &path, at }.snapshot(data, Start::api(owner))?.name());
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
