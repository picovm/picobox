//! Environment and snapshot handles, their ownership and control requests.

use crate::is_readable;
use crate::protocol::{message, read_message, reply, request};
use crate::registry::{Listing, listed, name_of, remove_gone};
use crate::start::threads;
use std::ffi::CString;
use std::io::{self, Write};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{self, Child};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// A live environment, what `pbox exec`, `pbox branch`, `pbox snapshot`,
/// `pbox checkpoint`, and `pbox stop` take: requests on its API
/// socket, `<name>.sock`. One this process made (`Run::start`, a branch)
/// is stopped when its last clone is dropped, unless kept
/// (`Source::keep`); one found by name (`Env::open`) runs on.
#[derive(Clone)]
pub struct Env {
    socket: Arc<Socket>,
}

/// A state held read-only in memory, copy-on-write: a live environment's
/// (`Env::snapshot`), a checkpoint's (`restore`), or a recording's
/// (`replay`). It runs nothing, and makes environments (`branch`) and
/// checkpoints until it is stopped, or dropped if this process made it, as
/// an `Env`. Its API socket is `<name>.snap`.
pub struct Snapshot {
    socket: Socket,
}

/// An API socket, held open (O_PATH), so every request is to the server it
/// was opened to, or to none once that has gone: never to another that has
/// taken its name since.
#[doc(hidden)]
pub struct Socket {
    path: PathBuf,
    file: OwnedFd,
    /// The process that opened it: one forked from it stops nothing it drops.
    opener: u32,
    ownership: Mutex<Ownership>,
}

/// Who stops and reaps the server when the last handle goes away.
enum Ownership {
    /// Another's: found by name, or kept running.
    Borrowed,
    /// A copy forked by a live environment or a snapshot.
    Detached,
    /// This process's child, to reap too.
    Child(Child),
    Stopped,
}

impl Socket {
    fn open(path: PathBuf, ownership: Ownership) -> io::Result<Socket> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // Not `File`'s open: musl counts O_PATH in O_ACCMODE, which its
        // `custom_flags` leaves out.
        // SAFETY: a NUL-terminated path that outlives the call.
        let fd = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd == -1 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e);
            }
            // An exec by name can find a killed snapshot's files instead.
            let snapshot = path.with_extension("snap");
            if snapshot != path && snapshot.exists() {
                let _ = remove_gone(&snapshot);
            }
            return Err(missing(&path));
        }
        // SAFETY: a new fd, owned by nothing else.
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Socket { path, file, opener: process::id(), ownership: Mutex::new(ownership) })
    }

    pub(super) fn adopt(&self, child: Child) {
        *self.ownership.lock().unwrap() = Ownership::Child(child);
    }

    /// A forked process borrows the server. Never take a lock inherited held.
    fn owned(&self) -> Option<MutexGuard<'_, Ownership>> {
        if self.opener != process::id() {
            return None;
        }
        let ownership = self.ownership.lock().unwrap();
        (!matches!(*ownership, Ownership::Borrowed)).then_some(ownership)
    }

    fn stop(&self, owned_only: bool) -> io::Result<()> {
        let owner = self.owned().map(|mut s| mem::replace(&mut *s, Ownership::Stopped));
        match owner.unwrap_or(Ownership::Borrowed) {
            Ownership::Stopped => Err(missing(&self.path)),
            Ownership::Borrowed if owned_only => Ok(()),
            Ownership::Borrowed | Ownership::Detached => self.ask_stop(),
            Ownership::Child(mut child) => {
                let stopped = self.ask_stop();
                if stopped.is_err() {
                    let _ = child.kill();
                }
                let _ = child.wait();
                stopped
            }
        }
    }

    fn ask_stop(&self) -> io::Result<()> {
        let mut s = ask(self, request::STOP, &[])?;
        let server = peer(&s)?;
        s.set_read_timeout(Some(TAKEN_WITHIN))?;
        let name = name_of(&self.path);
        match read_message(&mut s) {
            Ok(_) => {
                s.set_read_timeout(None)?;
                let stopped = read_message(&mut s).map(|(kind, _)| kind);
                if stopped.ok() != Some(reply::STOPPED) {
                    let why =
                        format!("{name} failed as it stopped: its journal, if any, is cut short");
                    return Err(io::Error::other(why));
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                kill(&server);
                // A pidfd reads as ready once its process has exited.
                is_readable(server.as_raw_fd(), -1);
                // Its files stay for a sweep if the lock can't be taken; the
                // stop fails either way.
                let _ = remove_gone(&self.path);
                let why = format!(
                    "{name} didn't take the stop within {} s and was killed; its journal may be cut short",
                    TAKEN_WITHIN.as_secs()
                );
                Err(io::Error::other(why))
            }
            Err(e) => Err(e),
        }
    }
    /// A connection to its server.
    pub(super) fn connect(&self) -> io::Result<UnixStream> {
        let file = format!("/proc/self/fd/{}", self.file.as_raw_fd());
        UnixStream::connect(file).map_err(|e| {
            if e.kind() != io::ErrorKind::ConnectionRefused {
                return e;
            }
            // An abruptly killed server can leave its socket behind.
            let _ = remove_gone(&self.path);
            missing(&self.path)
        })
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = self.stop(true);
    }
}

fn missing(socket: &Path) -> io::Error {
    let missing = format!("no such environment: {}", name_of(socket));
    io::Error::new(io::ErrorKind::NotFound, missing)
}

impl Env {
    /// The live environment `name`, in the data directory `data` (a
    /// snapshot's name is none).
    pub fn open(data: &Path, name: &str) -> io::Result<Env> {
        Ok(Env { socket: socket(data, name, "sock")?.into() })
    }

    /// The record (`pbox ps`'s) of the environment that has its name now, if
    /// its server is there.
    pub fn status(&self) -> Option<Listing> {
        listed(&self.socket.path.with_extension("json"))
    }

    /// A snapshot of the environment, which makes environments in this
    /// state: it can be branched, checkpointed, or stopped, and runs no
    /// command.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        let name = ask_made_one(&self.socket, request::SNAPSHOT, &[], "snapshot")?;
        let path = self.socket.path.with_file_name(format!("{name}.snap"));
        Ok(Snapshot { socket: Socket::open(path, Ownership::Detached)? })
    }
}

impl Snapshot {
    /// The snapshot `name`, in the data directory `data`.
    pub fn open(data: &Path, name: &str) -> io::Result<Snapshot> {
        Ok(Snapshot { socket: socket(data, name, "snap")? })
    }
}

/// What a live environment and a snapshot share: a name, the environments
/// and checkpoints made of them, and their end.
pub trait Source {
    /// Its API socket, for this trait's own methods: no caller needs it.
    #[doc(hidden)]
    fn socket(&self) -> &Socket;

    /// Its state as a checkpoint named `name`, a new file beside its
    /// journal, `<journal>.<name>.checkpoint` (`pbox checkpoint`'s); its
    /// path returned.
    fn checkpoint(&self, name: &str) -> io::Result<PathBuf> {
        let path = ask_made_one(self.socket(), request::CHECKPOINT, name.as_bytes(), "checkpoint")?;
        Ok(path.into())
    }

    fn name(&self) -> &str {
        name_of(&self.socket().path)
    }

    /// A new environment in its state, an environment's between commands.
    fn branch(&self) -> io::Result<Env> {
        Ok(self.branches(1)?.remove(0))
    }

    /// `copies` new environments in its state, forked at one pause, once
    /// each has answered with its name. If fewer answer, those that did are
    /// stopped, and the branch fails. None asked for is refused
    /// before the server pauses.
    fn branches(&self, copies: u32) -> io::Result<Vec<Env>> {
        if copies == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a branch of no copies"));
        }
        let (names, why) = ask_made(self.socket(), request::BRANCH, &copies.to_le_bytes())?;
        let copy = |name: &String| {
            let path = self.socket().path.with_file_name(format!("{name}.sock"));
            Ok(Env { socket: Socket::open(path, Ownership::Detached)?.into() })
        };
        let opened: io::Result<Vec<Env>> = names.iter().map(copy).collect();
        let why = match opened {
            Ok(made) if made.len() == copies as usize => return Ok(made),
            Ok(_) => why,
            Err(e) => e.to_string(),
        };
        // Opened again one at a time, each stopped as it is dropped: the
        // fds may have run out above.
        for name in &names {
            let _ = copy(name);
        }
        let made = names.len();
        Err(io::Error::other(format!("the branch failed: {made} of {copies} copies made: {why}")))
    }

    /// End it, returning once its journal is whole and its socket gone, or
    /// the snapshot's memory freed. One that doesn't take the request
    /// within `TAKEN_WITHIN` (busy with a command that never ends) is
    /// killed, and the stop fails: its journal may be cut short. One that
    /// took it is waited for however long it takes, and fails if it ends
    /// without `STOPPED`.
    /// One this process made is stopped once, and reaped if its child.
    fn stop(&self) -> io::Result<()> {
        self.socket().stop(false)
    }

    #[doc(hidden)]
    fn stop_owned(&self) -> io::Result<()> {
        self.socket().stop(true)
    }

    /// Leave it running when dropped. Its owner pidfd stays the same.
    /// Fails if a direct child's waiter thread cannot start.
    fn keep(self) -> io::Result<Self>
    where
        Self: Sized,
    {
        if let Some(mut owner) = self.socket().owned() {
            if let Ownership::Child(child) = &*owner {
                // Keep ownership until a waiter exists. A pidfd alone cannot reap a child.
                let pid = child.id() as libc::pid_t;
                std::thread::Builder::new().spawn(move || {
                    // SAFETY: wait only for this child, without a status buffer.
                    while unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } == -1 {
                        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                            break;
                        }
                    }
                })?;
            }
            *owner = Ownership::Borrowed;
        }
        Ok(self)
    }

    /// Whether this process made it, so stops it.
    #[doc(hidden)]
    fn is_ours(&self) -> bool {
        self.socket().owned().is_some()
    }

    /// What its server's threads are doing (`threads`), if it is this
    /// process's child.
    #[doc(hidden)]
    fn threads(&self) -> String {
        match self.socket().owned().as_deref() {
            Some(Ownership::Child(child)) => threads(child.id()),
            _ => String::new(),
        }
    }
}

impl Source for Env {
    fn socket(&self) -> &Socket {
        &self.socket
    }
}

impl Source for Snapshot {
    fn socket(&self) -> &Socket {
        &self.socket
    }
}

/// How long `Source::stop` waits for `TAKEN` before it kills the server: a
/// healthy one on a loaded host can take seconds, and a kill may cut its
/// journal short.
const TAKEN_WITHIN: Duration = Duration::from_secs(10);

/// The environment or the snapshot `name`, whichever it is: what `pbox
/// branch`, `pbox checkpoint` and `pbox stop` take.
pub fn open(data: &Path, name: &str) -> io::Result<Box<dyn Source>> {
    match Env::open(data, name) {
        Ok(env) => Ok(Box::new(env)),
        Err(_) => Ok(Box::new(Snapshot::open(data, name)?)),
    }
}

/// The API socket of `name` in the data directory `data`, `<name>.<kind>`.
fn socket(data: &Path, name: &str, kind: &str) -> io::Result<Socket> {
    if name.contains('/') {
        return Err(io::Error::other("a name cannot contain '/'"));
    }
    Socket::open(data.join("run").join(format!("{name}.{kind}")), Ownership::Borrowed)
}

/// The names (a checkpoint's path) of what the server at `socket` made for
/// an ask of `kind` and `payload`, read to the connection's end, each
/// child's reply a message; and why one failed, for a caller that has fewer
/// than it asked for.
fn ask_made(socket: &Socket, kind: u8, payload: &[u8]) -> io::Result<(Vec<String>, String)> {
    let mut s = ask(socket, kind, payload)?;
    let (mut made, mut why) = (Vec::new(), "its server didn't say why".to_owned());
    loop {
        match read_message(&mut s) {
            Ok((kind, said)) => {
                let said = String::from_utf8_lossy(&said).into_owned();
                match kind {
                    reply::MADE => made.push(said),
                    _ => why = said,
                }
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok((made, why)),
            Err(e) => return Err(e),
        }
    }
}

/// `ask_made`, for an ask that makes one thing, `what`: its name, or an
/// error saying why it failed.
fn ask_made_one(socket: &Socket, kind: u8, payload: &[u8], what: &str) -> io::Result<String> {
    let (made, why) = ask_made(socket, kind, payload)?;
    let failed = || io::Error::other(format!("the {what} failed: {why}"));
    made.into_iter().next().ok_or_else(failed)
}

/// Send an ask, a message of `kind` (a `request`) and `payload`, to the
/// server at `socket`; the connection, for the answer.
fn ask(socket: &Socket, kind: u8, payload: &[u8]) -> io::Result<UnixStream> {
    let mut s = socket.connect()?;
    s.write_all(&message(kind, payload))?;
    s.shutdown(std::net::Shutdown::Write)?;
    Ok(s)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Exec, ExecOptions};
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    // A previous command still owns the server. A second command's
    // arguments alone can fill the socket before it can wait for replies.
    #[test]
    fn deadline_while_sending_exec() {
        let path = std::env::temp_dir().join(format!("busy-client-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let env = Env { socket: Socket::open(path.clone(), Ownership::Borrowed).unwrap().into() };
        let (done, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let _ = wait.recv_timeout(Duration::from_secs(2));
            drop(listener);
        });
        let argv = vec!["x".repeat(120_000); 12];
        let command = Exec { argv, ..Exec::default() };
        let deadline = Instant::now() + Duration::from_millis(20);
        let opts = ExecOptions { deadline: Some(deadline), ..ExecOptions::default() };
        let result = env.exec(&command, opts, &mut io::sink(), &mut io::sink());
        let _ = done.send(());
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
