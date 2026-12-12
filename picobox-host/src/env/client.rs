//! The client: requests on an environment's or a snapshot's API
//! socket.

use super::list::{Listing, listed, remove_with_record};
use super::protocol::{self, Exited, MOST_STDIN, Reply, Request, message, read_message};
use super::{name_of, readable};
use picobox_init::{HEAD, STDIN, head};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A live environment, what `pbox exec`, `pbox branch`, `pbox snapshot`,
/// `pbox checkpoint`, and `pbox stop` take: requests on its API
/// socket, `<name>.sock`.
#[derive(Clone)]
pub struct Env {
    pub socket: PathBuf,
}

/// A state held read-only, at a point in time, copy-on-write, in memory:
/// a live environment's (`Env::snapshot`), a checkpoint's (`restore`), or
/// a recording's (`replay`). It runs nothing, and makes environments in
/// its state (`branch`) and checkpoints of it until it is stopped. Its
/// API socket is `<name>.snap`.
pub struct Snapshot {
    pub socket: PathBuf,
}

impl Env {
    /// The live environment `name`, in the data directory `data` (a
    /// snapshot's name is none).
    pub fn open(data: &Path, name: &str) -> io::Result<Env> {
        Ok(Env { socket: socket(data, name, "sock")? })
    }

    pub fn name(&self) -> &str {
        name_of(&self.socket)
    }

    /// Its record (`pbox ps`'s), if its server is there.
    pub fn status(&self) -> Option<Listing> {
        listed(&self.socket.with_extension("json"))
    }

    /// Run `argv` in directory `cwd`, as `user` (docker's `--user`; each
    /// empty: the environment's), with `env` added to the environment's
    /// variables, `stdin` its input (none: no input), sent as it is read,
    /// writing its output to `out` and its errors to `err` as they come;
    /// returns its exit code, the journal index after it (`Server::at`),
    /// and with `COUNTED` among `flags` (`pbox exec --stat`) its guest
    /// instructions (else none). With `TERMINAL`, it runs on a terminal
    /// (`pbox exec -t`): `stdin` is typed there, and what it shows, its
    /// output and errors, is `out`'s. Past `deadline`, if any, it fails
    /// `TimedOut`, hanging up, which kills the command (the server's watch).
    #[allow(clippy::too_many_arguments)] // an exec's parts, each its own
    pub fn exec(
        &self,
        cwd: &str,
        user: &str,
        argv: &[String],
        env: &[String],
        flags: u8,
        deadline: Option<Instant>,
        stdin: Option<Box<dyn Read + Send>>,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<Exited> {
        let mut s = connect(&self.socket)?;
        let mut request = protocol::exec(cwd, user, argv, env, flags)?;
        // No input: its end, an empty STDIN, goes with the request, and the
        // command runs on this thread alone (a thread cost a warm exec of
        // `true` a third, on one core).
        if stdin.is_none() {
            request.extend_from_slice(&head(STDIN, 0));
        }
        s.write_all(&request)?;
        // Its stdin, on a thread of its own, so its output never waits for
        // it, in STDIN messages, an empty one last; it ends early once the
        // connection does (the command ended without reading it all).
        if let Some(mut stdin) = stdin {
            let mut to = s.try_clone()?;
            std::thread::spawn(move || {
                let mut buf = vec![0; HEAD + MOST_STDIN];
                loop {
                    // A read that fails ends the input, as its end does.
                    let n = loop {
                        match stdin.read(&mut buf[HEAD..]) {
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            read => break read.unwrap_or(0),
                        }
                    };
                    buf[..HEAD].copy_from_slice(&head(STDIN, n));
                    if to.write_all(&buf[..HEAD + n]).is_err() || n == 0 {
                        break;
                    }
                }
            });
        }
        let ran = replies(&mut s, out, err, deadline);
        let _ = s.shutdown(std::net::Shutdown::Both);
        ran
    }

    /// A new environment beside this one, in its state between commands.
    pub fn branch(&self) -> io::Result<Env> {
        Ok(self.branches(1)?.remove(0))
    }

    /// `copies` new environments beside this one, each in its state between
    /// commands, all at one pause (`branches`).
    pub fn branches(&self, copies: u32) -> io::Result<Vec<Env>> {
        branches(&self.socket, copies)
    }

    /// A snapshot of the environment, which makes environments in this
    /// state: it can be branched, checkpointed, or stopped, and runs no
    /// command.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        let mut s = ask(&self.socket, Request::Snapshot, &[])?;
        let mut name = String::new();
        s.read_to_string(&mut name)?;
        match name.trim_end() {
            "" => Err(io::Error::other("the snapshot failed")),
            name => Ok(Snapshot { socket: self.socket.with_file_name(format!("{name}.snap")) }),
        }
    }

    /// The environment's state, between commands, as a checkpoint named
    /// `name`: its snapshot's (`Snapshot::checkpoint`), the snapshot then
    /// stopped.
    pub fn checkpoint(&self, name: &str) -> io::Result<PathBuf> {
        let snapshot = self.snapshot()?;
        let written = snapshot.checkpoint(name);
        let stopped = snapshot.stop();
        let file = written?;
        stopped.map(|()| file)
    }

    /// End the environment (`stop`).
    pub fn stop(&self) -> io::Result<()> {
        stop(&self.socket)
    }
}

impl Snapshot {
    /// The snapshot `name`, in the data directory `data`.
    pub fn open(data: &Path, name: &str) -> io::Result<Snapshot> {
        Ok(Snapshot { socket: socket(data, name, "snap")? })
    }

    pub fn name(&self) -> &str {
        name_of(&self.socket)
    }

    /// A new environment in the snapshot's state.
    pub fn branch(&self) -> io::Result<Env> {
        Ok(self.branches(1)?.remove(0))
    }

    /// `copies` new environments in the snapshot's state (`branches`).
    pub fn branches(&self, copies: u32) -> io::Result<Vec<Env>> {
        branches(&self.socket, copies)
    }

    /// The snapshot as a checkpoint (`checkpoint`) named `name`, a new
    /// file beside its journal, `<journal>.<name>.checkpoint`: `pbox
    /// checkpoint`'s; its path returned. The snapshot's child makes the
    /// file and writes it, saying `Taken` and its path once the file is
    /// made, and `Written` once it is whole, or else why not (`Stderr`):
    /// refused (an unrecorded environment's, a name taken, or no file
    /// name) or failed. With no `Written` (failed, or the writer killed)
    /// the file is removed. Made new (O_EXCL), never into one there, which
    /// a restore may map (`checkpoint::read`). An error of kind Other (not
    /// AlreadyExists, which the binding would raise as FileExistsError,
    /// not picobox.Error).
    pub fn checkpoint(&self, name: &str) -> io::Result<PathBuf> {
        let mut reply = Vec::new();
        let asked = ask(&self.socket, Request::Checkpoint, name.as_bytes());
        let answered = asked.and_then(|mut s| s.read_to_end(&mut reply));
        let (mut path, mut why) = (None, "the checkpoint failed".to_owned());
        let mut replies = &reply[..];
        while let Ok((kind, payload)) = read_message(&mut replies) {
            match Reply::from_byte(kind) {
                Some(Reply::Taken) => path = Some(PathBuf::from(OsStr::from_bytes(&payload))),
                Some(Reply::Written) => return path.ok_or(io::ErrorKind::InvalidData.into()),
                Some(Reply::Stderr) => why = String::from_utf8_lossy(&payload).into_owned(),
                _ => {}
            }
        }
        if let Some(path) = path {
            let _ = fs::remove_file(path);
        }
        answered?;
        Err(io::Error::other(why))
    }

    /// End the snapshot, freeing its memory (`stop`).
    pub fn stop(&self) -> io::Result<()> {
        stop(&self.socket)
    }
}

/// `copies` new environments from the environment or snapshot at `socket`,
/// once each has answered with its name, a line (a copy's socket is
/// `<name>.sock`): the server forks them all at one point. If fewer
/// answer (a fork or a copy failed), those that did are stopped, and the
/// branch fails. None asked for is refused before the server pauses.
pub fn branches(socket: &Path, copies: u32) -> io::Result<Vec<Env>> {
    if copies == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a branch of no copies"));
    }
    let mut s = ask(socket, Request::Branch, &copies.to_le_bytes())?;
    let mut names = String::new();
    s.read_to_string(&mut names)?;
    let copy = |name: &str| Env { socket: socket.with_file_name(format!("{name}.sock")) };
    let made: Vec<Env> = names.lines().map(copy).collect();
    if made.len() < copies as usize {
        for env in &made {
            let _ = env.stop();
        }
        let why = format!("the branch failed: {} of {copies} copies made", made.len());
        return Err(io::Error::other(why));
    }
    Ok(made)
}

/// A command's replies on `s`, its output to `out` and its errors to `err`
/// as they come, until its exit code, journal index, and count, if any;
/// `TimedOut` past `deadline`.
fn replies(
    s: &mut UnixStream,
    out: &mut dyn Write,
    err: &mut dyn Write,
    deadline: Option<Instant>,
) -> io::Result<Exited> {
    loop {
        if let Some(deadline) = deadline {
            // A timeout of zero is refused: one passed waits a nanosecond.
            let left = deadline.saturating_duration_since(Instant::now());
            s.set_read_timeout(Some(left.max(Duration::from_nanos(1))))?;
        }
        let ended = || io::Error::other("the command ended unfinished");
        let (kind, payload) = read_message(s).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock => io::ErrorKind::TimedOut.into(),
            _ => ended(),
        })?;
        let to: &mut dyn Write = match Reply::from_byte(kind) {
            Some(Reply::Exited) => {
                return protocol::read_exited(&payload).ok_or_else(ended);
            }
            Some(Reply::Stderr) => err,
            _ => out,
        };
        to.write_all(&payload)?;
        to.flush()?;
    }
}

/// How long `stop` waits for `Taken` before it kills the server: a
/// healthy one on a loaded host can take seconds, and a kill may cut its
/// journal short. A command that never ends costs its harness these
/// seconds once.
const TAKEN_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// End the environment or snapshot at `socket` (`Env::stop`,
/// `Snapshot::stop`), returning once its journal is whole and its socket
/// gone (its VM torn down after), or the snapshot's memory freed. An
/// environment busy with a command that never ends (a harness gave up on
/// it), or whose journal's reader stalls before the stop's own response
/// is written, never takes the request: after `TAKEN_WITHIN` without `Taken`,
/// its process is killed, and the stop fails: its journal may be cut
/// short. One that took it is waited for however long it
/// takes (its journal's end slow to write), and fails if it ends without
/// `Stopped` (that end not written).
pub fn stop(socket: &Path) -> io::Result<()> {
    let mut s = ask(socket, Request::Stop, &[])?;
    let server = peer(&s)?;
    s.set_read_timeout(Some(TAKEN_WITHIN))?;
    match read_message(&mut s) {
        Ok(_) => {
            s.set_read_timeout(None)?;
            let stopped = read_message(&mut s).ok().and_then(|(kind, _)| Reply::from_byte(kind));
            if stopped != Some(Reply::Stopped) {
                let why = format!(
                    "{} failed as it stopped: its journal, if any, is cut short",
                    name_of(socket)
                );
                return Err(io::Error::other(why));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            kill(&server);
            // A pidfd reads as ready once its process has exited.
            readable(server.as_raw_fd(), -1);
            // Gone already if a sweep (`list`, another start's) met the
            // dead server first; the stop fails either way.
            let _ = remove_with_record(socket);
            let name = name_of(socket);
            let why = format!(
                "{name} didn't take the stop within {} s and was killed; its journal may be cut short",
                TAKEN_WITHIN.as_secs()
            );
            Err(io::Error::other(why))
        }
        Err(e) => Err(e),
    }
}

/// The API socket of the environment or the snapshot `name`, whichever
/// it is: what `pbox branch` and `pbox stop` take of either.
pub fn api_socket(data: &Path, name: &str) -> io::Result<PathBuf> {
    socket(data, name, "sock").or_else(|_| socket(data, name, "snap"))
}

/// The API socket of `name` in the data directory `data`, `<name>.<kind>`.
fn socket(data: &Path, name: &str, kind: &str) -> io::Result<PathBuf> {
    let socket = data.join("run").join(format!("{name}.{kind}"));
    if !socket.exists() {
        let missing = format!("no such environment: {name}");
        return Err(io::Error::new(io::ErrorKind::NotFound, missing));
    }
    Ok(socket)
}

/// Send `ask` with `payload` to the server at `socket`; the connection,
/// for the answer.
fn ask(socket: &Path, ask: Request, payload: &[u8]) -> io::Result<UnixStream> {
    let mut s = connect(socket)?;
    s.write_all(&message(ask as u8, payload))?;
    s.shutdown(std::net::Shutdown::Write)?;
    Ok(s)
}

/// A connection to the server at `socket`.
fn connect(socket: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(socket).map_err(|e| {
        match e.kind() {
            io::ErrorKind::NotFound => {} // stopped since it was opened
            // No server listens on it: its server was killed (SIGKILL,
            // as `end_with`'s), so it couldn't remove the socket.
            io::ErrorKind::ConnectionRefused => _ = remove_with_record(socket),
            _ => return e,
        }
        let missing = format!("no such environment: {}", name_of(socket));
        io::Error::new(io::ErrorKind::NotFound, missing)
    })
}

/// Whether `socket`, an environment's or a snapshot's, is one no server
/// listens on any more (`pbox gc` sweeps those; `ask` removes one it
/// meets).
pub fn stale(socket: &Path) -> bool {
    let refused = UnixStream::connect(socket).err().map(|e| e.kind());
    refused == Some(io::ErrorKind::ConnectionRefused)
}

/// Linux's since 6.5; not in libc yet.
const SO_PEERPIDFD: i32 = 77;

/// The process listening on `s`'s other end, as a pidfd: a signal through
/// it reaches that process or none, never another that took its pid after
/// it exited.
fn peer(s: &UnixStream) -> io::Result<OwnedFd> {
    let mut pidfd: i32 = -1;
    let mut len = size_of::<i32>() as libc::socklen_t;
    let fd = s.as_raw_fd();
    let opt = (&raw mut pidfd).cast();
    // SAFETY: the kernel writes at most `len` bytes, `pidfd`'s.
    match unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, SO_PEERPIDFD, opt, &mut len) } {
        // SAFETY: a new fd, owned by nothing else.
        0 => Ok(unsafe { OwnedFd::from_raw_fd(pidfd) }),
        _ => Err(io::Error::last_os_error()),
    }
}

/// SIGKILL the process `pidfd` is (if it still runs).
fn kill(pidfd: &OwnedFd) {
    let no_info = std::ptr::null::<libc::siginfo_t>();
    let fd = pidfd.as_raw_fd();
    // SAFETY: no memory involved (no siginfo).
    unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd, libc::SIGKILL, no_info, 0) };
}
