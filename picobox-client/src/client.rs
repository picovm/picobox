//! The client: requests on an environment's or a snapshot's API
//! socket.

use super::is_readable;
use super::protocol::{self, Exited, message, read_message, reply, request};
use super::registry::{Listing, listed, name_of, remove_gone};
use crate::Exec;
use crate::start::{Launched, threads};
use picobox_abi::control::{HEAD, MOST_STDIN, STDIN, TERMINAL, head};
use std::ffi::CString;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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
    pub(crate) server: Mutex<Server>,
}

/// Whose a handle's server is to stop.
pub(crate) enum Server {
    /// Another's: found by name, or kept running.
    Borrowed,
    /// A copy forked by a live environment or a snapshot.
    Detached,
    /// This process's child, to reap too.
    Child(Launched),
    Stopped,
}

impl Socket {
    fn open(path: PathBuf, server: Server) -> io::Result<Socket> {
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
        Ok(Socket { path, file, opener: process::id(), server: Mutex::new(server) })
    }

    /// A forked process borrows the server. Never take a lock inherited held.
    fn owned(&self) -> Option<MutexGuard<'_, Server>> {
        if self.opener != process::id() {
            return None;
        }
        let server = self.server.lock().unwrap();
        (!matches!(*server, Server::Borrowed)).then_some(server)
    }

    fn release(&self, next: Server) -> Server {
        self.owned().map_or(Server::Borrowed, |mut s| mem::replace(&mut *s, next))
    }

    fn stop(&self, owned_only: bool) -> io::Result<()> {
        match self.release(Server::Stopped) {
            Server::Stopped => Err(missing(&self.path)),
            Server::Borrowed if owned_only => Ok(()),
            Server::Borrowed | Server::Detached => self.ask_stop(),
            Server::Child(mut launched) => {
                let stopped = self.ask_stop();
                if stopped.is_err() {
                    let _ = launched.child.kill();
                }
                let _ = launched.child.wait();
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
    fn connect(&self) -> io::Result<UnixStream> {
        let file = format!("/proc/self/fd/{}", self.file.as_raw_fd());
        UnixStream::connect(file).map_err(|e| {
            if e.kind() != io::ErrorKind::ConnectionRefused {
                return e;
            }
            // No server listens on it: stopped, or killed (SIGKILL, as
            // `end_with`'s), its files then still there.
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

/// Input already in memory can travel with the command. A reader may block.
pub enum Stdin<'a> {
    Bytes(&'a [u8]),
    Stream(Box<dyn Read + Send>),
}

/// How `Env::exec` runs a command.
#[derive(Default)]
pub struct ExecOptions<'a> {
    /// Use a pseudo-terminal for the command (`pbox exec -t`).
    pub terminal: bool,
    /// Return guest counters in `Exited` (`pbox exec --stat`).
    pub stat: bool,
    /// Its input, sent as it is read.
    pub stdin: Option<Stdin<'a>>,
    /// Stop waiting at this instant, even while sending argv or streaming output.
    pub deadline: Option<Instant>,
    /// Check for cancellation (for example a Python signal) while waiting.
    /// An error ends the exec and hangs up on the command.
    pub check: Option<Check<'a>>,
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

    /// Run `command`, its output to `out` and errors to `err` as they come.
    pub fn exec(
        &self,
        command: &Exec,
        options: ExecOptions,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<Exited> {
        let ExecOptions { terminal, stat, stdin, deadline, check } = options;
        if deadline.is_some_and(|at| at <= Instant::now()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut s = self.socket.connect()?;
        command.validate()?;
        let tty = if terminal { TERMINAL } else { 0 };
        let counts = if stat { protocol::COUNTED } else { 0 };
        let mut request = command.message(tty | counts);
        let stdin: Option<Box<dyn Read + Send>> = match stdin.unwrap_or(Stdin::Bytes(&[])) {
            Stdin::Stream(reader) => Some(reader),
            Stdin::Bytes(bytes) if bytes.len() > MOST_STDIN => {
                Some(Box::new(io::Cursor::new(bytes.to_vec())))
            }
            Stdin::Bytes(bytes) => {
                if !bytes.is_empty() {
                    request.extend_from_slice(&head(STDIN, bytes.len()));
                    request.extend_from_slice(bytes);
                }
                request.extend_from_slice(&head(STDIN, 0));
                None
            }
        };
        // Never block a caller sending input while the command waits for it to read output.
        s.set_nonblocking(true)?;
        let sent = match s.write(&request) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            wrote => wrote?,
        };
        s.set_nonblocking(false)?;
        if sent < request.len() || stdin.is_some() {
            let mut to = s.try_clone()?;
            std::thread::Builder::new().spawn(move || {
                if to.write_all(&request[sent..]).is_err() {
                    return;
                }
                drop(request);
                let Some(mut stdin) = stdin else { return };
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
            })?;
        }
        let ran = replies(&mut s, out, err, Waiting::new(deadline, check));
        let _ = s.shutdown(std::net::Shutdown::Both);
        ran
    }

    /// A snapshot of the environment, which makes environments in this
    /// state: it can be branched, checkpointed, or stopped, and runs no
    /// command.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        let name = ask_made_one(&self.socket, request::SNAPSHOT, &[], "snapshot")?;
        let path = self.socket.path.with_file_name(format!("{name}.snap"));
        Ok(Snapshot { socket: Socket::open(path, Server::Detached)? })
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
            Ok(Env { socket: Socket::open(path, Server::Detached)?.into() })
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

    /// It, left running when dropped. One `Run::start` started still ends
    /// with this process.
    fn keep(self) -> Self
    where
        Self: Sized,
    {
        if let Server::Child(launched) = self.socket().release(Server::Borrowed) {
            let _ = launched.spawner.send(launched.child);
        }
        self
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
            Some(Server::Child(launched)) => threads(launched.child.id()),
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

/// How often a `check` runs while a command runs, or a start is waited for.
const CHECK_EVERY: Duration = Duration::from_millis(100);

/// A wait for a reply, up to a deadline and while a check passes, if any.
pub(crate) struct Waiting<'a> {
    deadline: Option<Instant>,
    check: Option<Check<'a>>,
    next_check: Instant,
}

/// Run while waiting (for a Python signal, say); its error ends the wait.
pub type Check<'a> = &'a mut dyn FnMut() -> io::Result<()>;

impl<'a> Waiting<'a> {
    pub(crate) fn new(deadline: Option<Instant>, check: Option<Check<'a>>) -> Waiting<'a> {
        Waiting { deadline, check, next_check: Instant::now() + CHECK_EVERY }
    }

    /// Wait for `fd` to be readable. With no deadline or check, the read
    /// itself waits.
    pub(crate) fn readable(&mut self, fd: i32) -> io::Result<()> {
        if self.deadline.is_none() && self.check.is_none() {
            return Ok(());
        }
        loop {
            // Check even when stdout never runs dry. Do not round a short
            // deadline up to the signal polling interval.
            let now = Instant::now();
            if self.deadline.is_some_and(|at| at <= now) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if now >= self.next_check {
                if let Some(check) = self.check.as_deref_mut() {
                    check()?;
                }
                self.next_check = now + CHECK_EVERY;
            }
            let until = self.deadline.map_or(self.next_check, |at| at.min(self.next_check));
            let wait = (until - now).as_micros().div_ceil(1000) as i32;
            if is_readable(fd, wait) && self.deadline.is_none_or(|at| Instant::now() < at) {
                return Ok(());
            }
        }
    }
}

/// A command's replies on `s`, its output to `out` and its errors to `err`
/// as they come, until its exit code, journal index, and count, if any;
/// an error if `waiting` ends first.
fn replies(
    s: &mut UnixStream,
    out: &mut dyn Write,
    err: &mut dyn Write,
    mut waiting: Waiting,
) -> io::Result<Exited> {
    loop {
        waiting.readable(s.as_raw_fd())?;
        // Of kind UnexpectedEof, as the environment's end is.
        let ended = || io::Error::new(io::ErrorKind::UnexpectedEof, "the command ended unfinished");
        let (kind, payload) = read_message(s).map_err(|_| ended())?;
        let to: &mut dyn Write = match kind {
            reply::EXITED => {
                return protocol::read_exited(&payload).ok_or_else(ended);
            }
            reply::STDERR => err,
            _ => out,
        };
        to.write_all(&payload)?;
        to.flush()?;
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
    Socket::open(data.join("run").join(format!("{name}.{kind}")), Server::Borrowed)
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
    use std::os::unix::net::UnixListener;

    // A previous command still owns the server. A second command's
    // arguments alone can fill the socket before it can wait for replies.
    #[test]
    fn deadline_while_sending_exec() {
        let path = std::env::temp_dir().join(format!("busy-client-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let env = Env { socket: Socket::open(path.clone(), Server::Borrowed).unwrap().into() };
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
