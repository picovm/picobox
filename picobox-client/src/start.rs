//! Starting an environment or a snapshot: a `pbox` process asked for one,
//! which ends with this process.

use crate::client::{Check, Env, Server, Snapshot, Source, Waiting};
use crate::data_dir;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{self, Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// Settings for a live environment. The image supplies omitted defaults.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub image: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// RAM's size, as docker's `-m` takes it (`memory_size`).
    pub memory: Option<String>,
    /// False: the guest's servers its own, at no address on the host.
    pub publish: Option<bool>,
    pub journal: Option<String>,
    /// None: a random one.
    pub name: Option<String>,
    pub entrypoint: Option<String>,
    pub workdir: Option<String>,
    /// The kernel's console, in `run/<name>.console` (a foreground run's:
    /// on stderr).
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

/// A `pbox` asked for a server.
pub(crate) struct Launched {
    pub(crate) child: Child,
    /// Hand a kept child back to its spawning thread to reap. Linux ends
    /// a server with the thread that spawned it (PR_SET_PDEATHSIG), and a
    /// caller's may end before the server should.
    pub(crate) spawner: Sender<Child>,
}

/// How a kind of server is opened by name: `Env::open`, `Snapshot::open`.
type Open<S> = fn(&Path, &str) -> io::Result<S>;

impl Request {
    /// The environment or snapshot this asks for, started by `pbox` (a path
    /// or a name on PATH) and stopped when dropped. A start that passes
    /// `limit`, or that `check` ends, leaves none.
    pub fn start<S: Source + 'static>(
        self,
        pbox: &Path,
        limit: Option<Duration>,
        check: Option<Check>,
        open: Open<S>,
    ) -> io::Result<S> {
        let is_server = matches!(self, Request::Run(_));
        let deadline = limit.and_then(|limit| Instant::now().checked_add(limit));
        let mut launched = self.launch(Command::new(pbox))?;
        let stdout = launched.child.stdout.as_ref().unwrap().as_raw_fd();
        let Err(why) = Waiting::new(deadline, check).readable(stdout) else {
            return launched.opened(is_server, open);
        };
        let threads = threads(launched.child.id());
        if is_server {
            let _ = launched.child.kill();
            let _ = launched.child.wait();
        } else {
            // A launcher killed could leave the server it made running.
            thread::spawn(move || drop(launched.opened(is_server, open)));
        }
        if why.kind() != io::ErrorKind::TimedOut {
            return Err(why);
        }
        let limit = limit.unwrap().as_secs_f64();
        Err(io::Error::new(why.kind(), format!("pbox run passed {limit} s{threads}")))
    }

    /// `pbox` spawned and sent this.
    fn launch(self, mut pbox: Command) -> io::Result<Launched> {
        let request = serde_json::to_string(&self)?;
        pbox.args(["api", "--end-with"]).arg(process::id().to_string());
        pbox.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let (spawned, child) = mpsc::channel();
        let (spawner, kept) = mpsc::channel::<Child>();
        thread::Builder::new().spawn(move || {
            let _ = spawned.send(pbox.spawn());
            if let Ok(mut child) = kept.recv() {
                let _ = child.wait();
            }
        })?;
        let failed = |e| io::Error::other(format!("pbox not started: {e}"));
        let mut child = child.recv().unwrap().map_err(failed)?;
        // One that has ended already says why on stderr.
        let _ = writeln!(child.stdin.take().unwrap(), "{request}");
        Ok(Launched { child, spawner })
    }
}

impl Launched {
    /// The server it names once up, `is_server` if it serves it itself.
    fn opened<S: Source>(mut self, is_server: bool, open: Open<S>) -> io::Result<S> {
        let mut stderr = self.child.stderr.take().unwrap();
        let mut name = String::new();
        BufReader::new(self.child.stdout.take().unwrap()).read_line(&mut name)?;
        if name.is_empty() {
            let mut why = String::new();
            stderr.read_to_string(&mut why)?;
            let _ = self.child.wait();
            let why = if why.is_empty() { "pbox ended without a reply" } else { why.trim() };
            return Err(io::Error::other(why.to_owned()));
        }
        let opened = open(&data_dir(), name.trim());
        if is_server && opened.is_err() {
            let _ = self.child.kill();
        }
        if !is_server || opened.is_err() {
            // An error if the caller's process reaps its children itself.
            let _ = self.child.wait();
        }
        let server = if is_server { Server::Child(self) } else { Server::Detached };
        opened.inspect(|source| _ = source.socket().hold(server))
    }
}

impl Run {
    /// Start an environment with the `pbox` on PATH, stopped when dropped.
    /// It ends with this process either way: `pbox run -d` starts one that
    /// doesn't.
    pub fn start(self) -> io::Result<Env> {
        Request::Run(self).start(Path::new("pbox"), None, None, Env::open)
    }
}

/// A live branch of a checkpoint, or of a journal at an index.
pub fn branch(path: &str, at: Option<usize>) -> io::Result<Env> {
    Request::Branch { path: path.into(), at }.start(Path::new("pbox"), None, None, Env::open)
}

/// A retained snapshot of a checkpoint, or of a journal at an index.
pub fn snapshot(path: &str, at: Option<usize>) -> io::Result<Snapshot> {
    let request = Request::Snapshot { path: path.into(), at };
    request.start(Path::new("pbox"), None, None, Snapshot::open)
}

/// What each thread of process `pid` is doing, for a start or a command
/// stuck past its limit: after "; its threads:", a line each of its ids,
/// state, kernel wait, and CPU ticks.
pub(crate) fn threads(pid: u32) -> String {
    let mut said = String::from("; its threads:");
    for task in fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
        let stat = fs::read_to_string(task.path().join("stat")).unwrap_or_default();
        let wait = fs::read_to_string(task.path().join("wchan")).unwrap_or_default();
        // After the command's name, which may hold spaces: the state
        // first, user and system ticks 12th and 13th.
        let fields = stat.rsplit_once(") ").map_or("", |(_, fields)| fields);
        let fields: Vec<&str> = fields.split(' ').collect();
        let tick = |i: usize| fields.get(i).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        let ticks = tick(11) + tick(12);
        let tid = task.file_name();
        said += &format!("\n{pid}/{} {} {wait} {ticks}", tid.display(), fields[0]);
    }
    said
}
