//! The local Picobox client. Use the socket handles for live operations.
//! A start asks a separate pbox process to boot or load the VM, so it
//! also works from a multithreaded application.
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod client;
mod exec;
#[doc(hidden)]
pub mod protocol;
#[doc(hidden)]
pub mod registry;
mod transfer;

pub use client::{Env, ExecOptions, Snapshot, Source, open};
pub use exec::Exec;
pub use protocol::{Count, Counts, Exited};
pub use registry::{Listing, list};
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
pub use transfer::{Failed, Packed};

/// Settings for a live environment. The image supplies omitted defaults.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub image: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub memory: Option<String>,
    pub publish: Option<bool>,
    pub journal: Option<String>,
    pub name: Option<String>,
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub console: bool,
}

/// The executable protocol. Live servers use the socket API.
#[doc(hidden)]
#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum Request {
    Version,
    Digest { image: String },
    Gc { image: String },

    Run(Run),
    Branch { path: String, at: Option<usize> },
    Snapshot { path: String, at: Option<usize> },
}

impl Request {
    /// Start the executable with one request. A run with an owner
    /// serves the VM itself. The others exit after printing the reply.
    pub fn spawn(self, pbox: &mut Command, owner: Option<u32>) -> io::Result<Child> {
        let request = serde_json::to_string(&self)?;
        pbox.arg("api");
        if let Some(pid) = owner {
            pbox.arg("--end-with").arg(pid.to_string());
        }
        let mut child = pbox.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        if let Err(e) = writeln!(child.stdin.take().unwrap(), "{request}") {
            let _ = child.kill();
            child.wait()?;
            return Err(e);
        }
        Ok(child)
    }

    /// Start a detached server via pbox on PATH. The caller stops it.
    fn launch(self) -> io::Result<String> {
        let mut pbox = Command::new("pbox");
        let child = self.spawn(pbox.stderr(Stdio::piped()), None)?;
        let reply = child.wait_with_output()?;
        if !reply.status.success() {
            let text = String::from_utf8_lossy(&reply.stderr);
            return Err(io::Error::other(text.trim().to_owned()));
        }
        Ok(String::from_utf8_lossy(&reply.stdout).trim().to_owned())
    }
}

impl Run {
    /// Start an environment using the installed pbox. Stop it with Source::stop.
    pub fn start(self) -> io::Result<Env> {
        let name = Request::Run(self).launch()?;
        Env::open(&data_dir(), &name)
    }
}

/// A live branch of a checkpoint, or of a journal at an index.
pub fn branch(path: &str, at: Option<usize>) -> io::Result<Env> {
    let name = Request::Branch { path: path.into(), at }.launch()?;
    Env::open(&data_dir(), &name)
}

/// A retained snapshot of a checkpoint, or of a journal at an index.
pub fn snapshot(path: &str, at: Option<usize>) -> io::Result<Snapshot> {
    let name = Request::Snapshot { path: path.into(), at }.launch()?;
    Snapshot::open(&data_dir(), &name)
}

/// Where images live: one place whatever directory `pbox` runs in, as docker's;
/// `$XDG_DATA_HOME/picobox`, else `~/.local/share/picobox`.
pub fn data_dir() -> PathBuf {
    let share = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/share"),
    };
    share.join("picobox")
}

#[doc(hidden)]
/// Whether `fd` is readable within `ms` milliseconds (-1: waiting as long
/// as it takes; false if a signal cut the wait short).
pub fn is_readable(fd: i32, ms: i32) -> bool {
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, `ready`.
    unsafe { libc::poll(&mut ready, 1, ms) > 0 }
}
