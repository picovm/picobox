//! The executable interface for clients. One JSON line on stdin, handled
//! by a fresh process. An owned start becomes the server. Live commands and
//! in-memory copies go straight to that server's Unix socket.
use super::{print_name, run};
use picobox::Source;
use picobox_client::Request;
use picobox_runtime::env::{Saved, Start};
use std::error::Error;
use std::io;
use std::path::Path;

pub(super) fn request(data: &Path, owner: Option<u32>) -> Result<(), Box<dyn Error>> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let request = serde_json::from_str(&line)?;
    match request {
        Request::Run(env) => run::detached(data, env, owner),
        Request::Branch { path, at } => {
            print_name(Saved { file: &path, at }.branch(data, Start::api(owner))?.name())
        }
        Request::Snapshot { path, at } => {
            print_name(Saved { file: &path, at }.snapshot(data, Start::api(owner))?.name())
        }
    }
}
