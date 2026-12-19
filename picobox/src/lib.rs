//! The local Picobox client. Use the socket handles for live operations.
//! A start asks a separate pbox process to boot or load the VM, so it
//! also works from a multithreaded application.
pub use picobox_runtime::Exec;
pub use picobox_runtime::env::{Env, ExecOptions, Exited, Snapshot, Source, list, open};
pub use picobox_runtime::store::data_dir;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::process::{Command, Stdio};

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
    Sweep,
    Read { name: String, inode: u64, path: String },
    Write { name: String, inode: u64, path: String },
    Upload { name: String, inode: u64, local: String, path: String },
    Download { name: String, inode: u64, local: String, path: String },
    Digest { image: String },
    Gc { image: String },

    Run(Run),
    Branch { path: String, at: Option<usize> },
    Snapshot { path: String, at: Option<usize> },
}

impl Request {
    /// Start a detached server via pbox on PATH. The caller stops it.
    fn launch(self) -> io::Result<String> {
        let request = serde_json::to_string(&self)?;
        let mut child = Command::new("pbox")
            .arg("api")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let sent = writeln!(child.stdin.take().unwrap(), "{request}");
        let reply = child.wait_with_output()?;
        if !reply.status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&reply.stderr).into_owned()));
        }
        sent?;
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
