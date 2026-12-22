//! Starting an environment or a snapshot: a `pbox` process asked for one,
//! which watches this process through a pidfd.

use crate::env::Socket;
use crate::{Check, Env, Snapshot, Source, Waiting, data_dir};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{self, Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The command init starts before accepting exec requests.
#[derive(Default, Deserialize, Serialize)]
pub enum InitialCommand {
    #[default]
    Idle,
    /// Keep the image entrypoint. Empty arguments use its CMD.
    Image(Vec<String>),
    /// Ignore the image entrypoint and CMD.
    Exec(Vec<String>),
}

impl InitialCommand {
    /// Apply an explicit entrypoint before sending the command to the VM.
    pub fn from_image(mut args: Vec<String>, entrypoint: Option<String>) -> Self {
        let Some(program) = entrypoint else { return Self::Image(args) };
        if !program.is_empty() {
            args.insert(0, program);
        }
        Self::Exec(args)
    }
}

/// A size as docker's `-m` takes it: bytes, or with b, k, m, or g.
pub fn memory_size(size: &str) -> Result<u64, String> {
    let digits = size.find(|c: char| !c.is_ascii_digit()).unwrap_or(size.len());
    let unit = match &size[digits..].to_ascii_lowercase()[..] {
        "" | "b" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return Err(format!("{size}: not a size (512m, 2g)")),
    };
    let n: u64 = size[..digits].parse().map_err(|_| format!("{size}: not a size"))?;
    n.checked_mul(unit).ok_or_else(|| format!("{size}: too large"))
}

/// Settings for an environment. By default only init runs.
#[derive(Default, Deserialize, Serialize)]
pub struct EnvConfig {
    pub image: String,
    pub command: InitialCommand,
    /// Guest RAM in bytes, rounded up to whole huge pages at boot.
    pub memory: Option<u64>,
    /// Keep guest servers off the host network.
    pub no_publish: bool,
    pub journal: Option<String>,
    /// None: a random one.
    pub name: Option<String>,
    pub workdir: Option<String>,
    /// The kernel's console, in `run/<name>.console` (a foreground run's:
    /// on stderr).
    pub console: bool,
}

/// Internal startup request for a child server. Live servers use the socket API.
#[doc(hidden)]
#[derive(Deserialize, Serialize)]
pub enum Request {
    Create(EnvConfig),
    Branch { path: String, at: Option<usize> },
    Snapshot { path: String, at: Option<usize> },
}

// A pull can print progress and then stall. Keep the deadline and signal
// checks active until EOF, even after the first diagnostic.
fn read_pipe(mut pipe: impl Read + AsRawFd, wait: &mut Waiting<'_>) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    loop {
        wait.readable(pipe.as_raw_fd())?;
        match pipe.read(&mut buf) {
            Ok(0) => return String::from_utf8(bytes).map_err(io::Error::other),
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

impl Request {
    /// Read the single line written by the spawning client in `launch`.
    pub fn read_stdin() -> io::Result<Self> {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }

    pub fn start<S: Source>(
        self,
        pbox: &Path,
        limit: Option<Duration>,
        check: Option<Check>,
    ) -> io::Result<S> {
        let deadline = limit.and_then(|limit| Instant::now().checked_add(limit));
        let mut child = self.launch(Command::new(pbox))?;
        // Only the socket name goes to stdout. A diagnostic can fill stderr
        // before the child closes stdout, so drain stderr first.
        let stderr = child.stderr.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut wait = Waiting::new(deadline, check);
        let reply = || {
            let why = read_pipe(stderr, &mut wait)?;
            let name = read_pipe(stdout, &mut wait)?;
            Ok((name, why))
        };
        let reply = reply().map_err(|why: io::Error| {
            if why.kind() == io::ErrorKind::TimedOut
                && let Some(limit) = limit
            {
                let threads = threads(child.id());
                let limit = limit.as_secs_f64();
                return io::Error::new(
                    why.kind(),
                    format!("pbox startup passed {limit} s{threads}"),
                );
            }
            why
        });
        if let Ok((name, why)) = &reply
            && name.is_empty()
        {
            let _ = child.wait();
            let why = if why.is_empty() { "pbox ended without a reply" } else { why.trim() };
            return Err(io::Error::other(why.to_owned()));
        }
        let mut socket = reply
            .and_then(|(name, _)| Socket::named(&data_dir(), name.trim()))
            .inspect_err(|_| {
                let _ = child.kill();
                let _ = child.wait();
            })?;
        socket.adopt(child);
        Ok(socket.into())
    }

    /// `pbox` spawned and sent this.
    fn launch(self, mut pbox: Command) -> io::Result<Child> {
        let request = serde_json::to_string(&self)?;
        pbox.args(["--launch", "--end-with"]).arg(process::id().to_string());
        pbox.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let failed = |e| io::Error::other(format!("pbox not started: {e}"));
        let mut child = pbox.spawn().map_err(failed)?;
        // One that has ended already says why on stderr.
        let _ = writeln!(child.stdin.take().unwrap(), "{request}");
        Ok(child)
    }
}

impl EnvConfig {
    /// Start an environment with the `pbox` on PATH, stopped when dropped.
    /// The server watches this process at control waits.
    pub fn start(self) -> io::Result<Env> {
        Request::Create(self).start(Path::new("pbox"), None, None)
    }
}

/// A live branch of a checkpoint, or of a journal at an index.
pub fn branch(path: &str, at: Option<usize>) -> io::Result<Env> {
    Request::Branch { path: path.into(), at }.start(Path::new("pbox"), None, None)
}

/// A retained snapshot of a checkpoint, or of a journal at an index.
pub fn snapshot(path: &str, at: Option<usize>) -> io::Result<Snapshot> {
    let request = Request::Snapshot { path: path.into(), at };
    request.start(Path::new("pbox"), None, None)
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
