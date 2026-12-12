//! The client: requests on an environment's or a snapshot's control
//! socket.

use super::list::unpublish;
use super::protocol::{Ask, ExecReply, StopReply, request};
use super::server::readable;
use super::start::private_file;
use crate::checkpoint;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// A live environment, what `nook exec`, `nook branch`, `nook snapshot`,
/// `nook checkpoint`, and `nook stop` take: requests on its control
/// socket, `<id>.sock`.
#[derive(Clone)]
pub struct Env {
    pub socket: PathBuf,
}

/// A snapshot of a live environment (`Env::snapshot`): it runs nothing,
/// and makes environments in its state (`branch`) until it is stopped.
/// Its control socket is `<id>.snap`.
pub struct Snapshot {
    pub socket: PathBuf,
}

impl Env {
    /// The live environment `id`, in the data directory `data` (a
    /// snapshot's id is none).
    pub fn open(data: &Path, id: &str) -> io::Result<Env> {
        Ok(Env { socket: socket(data, id, "sock")? })
    }

    pub fn id(&self) -> &str {
        id(&self.socket)
    }

    /// Run `argv` in directory `cwd` (empty: the environment's), `stdin`
    /// its input, writing its output to `out` and its errors to `err` as
    /// they come; returns its exit code and the journal position after it
    /// (`Server::at`).
    pub fn exec(
        &self,
        cwd: &str,
        argv: &[String],
        stdin: &[u8],
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<(i32, u64)> {
        let mut s = ask(&self.socket, &request(cwd, argv, stdin)?)?;
        let mut tag = [0u8];
        let mut word = [0u8; 4];
        loop {
            let ended = "the command ended unfinished";
            s.read_exact(&mut tag).map_err(|_| io::Error::other(ended))?;
            s.read_exact(&mut word)?;
            let reply = ExecReply::from(tag[0]);
            if reply == Some(ExecReply::Exited) {
                let mut position = [0u8; 8];
                s.read_exact(&mut position)?;
                return Ok((i32::from_le_bytes(word), u64::from_le_bytes(position)));
            }
            let mut chunk = vec![0; u32::from_le_bytes(word) as usize];
            s.read_exact(&mut chunk)?;
            let to: &mut dyn Write = if reply == Some(ExecReply::Stderr) { err } else { out };
            to.write_all(&chunk)?;
            to.flush()?;
        }
    }

    /// A new environment beside this one, in its state between commands.
    pub fn branch(&self) -> io::Result<Env> {
        branch(&self.socket)
    }

    /// A snapshot of the environment, which makes environments in this
    /// state: it can be branched or stopped, and runs no command.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        Ok(Snapshot { socket: copy_of(&self.socket, Ask::Snapshot)? })
    }

    /// Write the environment's state, between commands (it goes on once
    /// the state is read), to `out` as a checkpoint (`checkpoint`); one
    /// that doesn't end in `checkpoint::END` was cut short (the writer
    /// failed, or was killed) or refused (an unrecorded environment's).
    pub fn checkpoint(&self, out: &mut dyn Write) -> io::Result<()> {
        let mut s = ask(&self.socket, &[Ask::Checkpoint as u8])?;
        let mut buf = vec![0; 1 << 16];
        let mut tail: Vec<u8> = Vec::new(); // the stream's last bytes
        loop {
            let n = s.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            tail.extend(&buf[..n]);
            tail.drain(..tail.len().saturating_sub(checkpoint::END.len()));
        }
        if tail != checkpoint::END {
            let why = "the checkpoint failed (only a recorded environment has one)";
            return Err(io::Error::other(why));
        }
        out.flush()
    }

    /// `checkpoint` to `file`, a new one as a journal is (it may be one):
    /// `nook checkpoint`'s. A file left by a failure is removed. One there
    /// already is an error of kind Other (not AlreadyExists, which the
    /// binding would raise as FileExistsError, not kernook.Error).
    pub fn checkpoint_to(&self, file: &Path) -> io::Result<()> {
        if file.exists() {
            let exists =
                format!("{} exists: a checkpoint is written to a new name", file.display());
            return Err(io::Error::other(exists));
        }
        let written = self.checkpoint(&mut private_file(file)?);
        if written.is_err() {
            let _ = fs::remove_file(file);
        }
        written
    }

    /// End the environment (`stop`).
    pub fn stop(&self) -> io::Result<()> {
        stop(&self.socket)
    }
}

impl Snapshot {
    /// The snapshot `id`, in the data directory `data`.
    pub fn open(data: &Path, id: &str) -> io::Result<Snapshot> {
        Ok(Snapshot { socket: socket(data, id, "snap")? })
    }

    pub fn id(&self) -> &str {
        id(&self.socket)
    }

    /// A new environment in the snapshot's state.
    pub fn branch(&self) -> io::Result<Env> {
        branch(&self.socket)
    }

    /// End the snapshot, freeing its memory (`stop`).
    pub fn stop(&self) -> io::Result<()> {
        stop(&self.socket)
    }
}

/// The id of the environment or snapshot whose control socket is `socket`.
pub(super) fn id(socket: &Path) -> &str {
    socket.file_stem().unwrap().to_str().unwrap()
}

/// A new environment from the one or the snapshot at `socket`.
fn branch(socket: &Path) -> io::Result<Env> {
    Ok(Env { socket: copy_of(socket, Ask::Branch)? })
}

/// `ask`'s answer from the server at `socket` (a branch or a snapshot),
/// the id of a copy, whose socket is `<id>.sock` or `<id>.snap` (none: the
/// copy failed).
fn copy_of(socket: &Path, ask: Ask) -> io::Result<PathBuf> {
    let (kind, what) = if ask == Ask::Branch { ("sock", "branch") } else { ("snap", "snapshot") };
    let mut id = String::new();
    self::ask(socket, &[ask as u8])?.read_to_string(&mut id)?;
    if id.is_empty() {
        return Err(io::Error::other(format!("the {what} failed")));
    }
    Ok(socket.with_file_name(format!("{id}.{kind}")))
}

/// End the environment or snapshot at `socket` (`Env::stop`,
/// `Snapshot::stop`), returning once its journal is whole and its socket
/// gone (its VM torn down after), or the snapshot's memory freed. An
/// environment busy with a command that never ends (a harness gave up on
/// it) never takes the request: after a second without `Taken`, its
/// process is killed. One that took it is waited for however long it
/// takes (its journal's end slow to write), and fails if it ends without
/// `Stopped` (that end not written).
fn stop(socket: &Path) -> io::Result<()> {
    let mut s = ask(socket, &[Ask::Stop as u8])?;
    let server = peer(&s)?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
    match s.read(&mut [0]) {
        Ok(_) => {
            s.set_read_timeout(None)?;
            let mut end = Vec::new();
            s.read_to_end(&mut end)?;
            let stopped = match end[..] {
                [byte] => StopReply::from(byte),
                _ => None,
            };
            if stopped != Some(StopReply::Stopped) {
                let why = format!(
                    "{} failed as it stopped: its journal, if any, is cut short",
                    id(socket)
                );
                return Err(io::Error::other(why));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            kill(&server);
            // A pidfd reads as ready once its process has exited.
            readable(server.as_raw_fd(), -1);
            unpublish(socket)
        }
        Err(e) => Err(e),
    }
}

/// The control socket of `id` in the data directory `data`, `<id>.<kind>`.
fn socket(data: &Path, id: &str, kind: &str) -> io::Result<PathBuf> {
    let socket = data.join("run").join(format!("{id}.{kind}"));
    if !socket.exists() {
        let missing = format!("no such environment: {id}");
        return Err(io::Error::new(io::ErrorKind::NotFound, missing));
    }
    Ok(socket)
}

/// Send `request` to the server at `socket`; the connection, for the answer.
fn ask(socket: &Path, request: &[u8]) -> io::Result<UnixStream> {
    let mut s = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) => {
            match e.kind() {
                io::ErrorKind::NotFound => {} // stopped since it was opened
                // No server listens on it: its server was killed (SIGKILL,
                // as `end_with`'s), so it couldn't remove the socket.
                io::ErrorKind::ConnectionRefused => _ = unpublish(socket),
                _ => return Err(e),
            }
            let missing = format!("no such environment: {}", id(socket));
            return Err(io::Error::new(io::ErrorKind::NotFound, missing));
        }
    };
    s.write_all(request)?;
    s.shutdown(std::net::Shutdown::Write)?;
    Ok(s)
}

/// Whether `socket`, an environment's or a snapshot's, is one no server
/// listens on any more (`nook gc` sweeps those; `ask` removes one it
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
