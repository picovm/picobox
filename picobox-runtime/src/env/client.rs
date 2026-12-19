//! The client: requests on an environment's or a snapshot's API
//! socket.

use super::list::{Listing, listed, remove_gone};
use super::protocol::{self, Exited, message, read_message, reply, request};
use super::{is_readable, name_of};
use crate::Exec;
use picobox_abi::control::{HEAD, MOST_STDIN, STDIN, TERMINAL, head};
use std::ffi::CString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A live environment, what `pbox exec`, `pbox branch`, `pbox snapshot`,
/// `pbox checkpoint`, and `pbox stop` take: requests on its API
/// socket, `<name>.sock`.
#[derive(Clone)]
pub struct Env {
    pub(super) socket: Socket,
}

/// A state held read-only in memory, copy-on-write: a live environment's
/// (`Env::snapshot`), a checkpoint's (`restore`), or a recording's
/// (`replay`). It runs nothing, and makes environments (`branch`) and
/// checkpoints until it is stopped. Its API socket is `<name>.snap`.
pub struct Snapshot {
    pub(super) socket: Socket,
}

/// An API socket, held open (O_PATH), so every request is to the server it
/// was opened to, or to none once that has gone: never to another that has
/// taken its name since.
#[doc(hidden)]
#[derive(Clone)]
pub struct Socket {
    path: PathBuf,
    file: Arc<std::fs::File>,
}

impl Socket {
    pub(super) fn open(path: PathBuf) -> io::Result<Socket> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // Not `File`'s open: musl counts O_PATH in O_ACCMODE, which its
        // `custom_flags` leaves out.
        // SAFETY: a NUL-terminated path that outlives the call.
        let fd = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd == -1 {
            let e = io::Error::last_os_error();
            return Err(if e.kind() == io::ErrorKind::NotFound { missing(&path) } else { e });
        }
        // SAFETY: a new fd, owned by nothing else.
        let file = Arc::new(unsafe { std::fs::File::from_raw_fd(fd) });
        Ok(Socket { path, file })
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

fn missing(socket: &Path) -> io::Error {
    let missing = format!("no such environment: {}", name_of(socket));
    io::Error::new(io::ErrorKind::NotFound, missing)
}

/// How `Env::exec` runs a command.
#[derive(Default)]
pub struct ExecOptions<'a> {
    /// Use a pseudo-terminal for the command (`pbox exec -t`).
    pub terminal: bool,
    /// Return guest counters in `Exited` (`pbox exec --stat`).
    pub stat: bool,
    /// Its input, sent as it is read.
    pub stdin: Option<Box<dyn Read + Send>>,
    /// Run at least every `CHECK_EVERY` while the command runs (a caller's
    /// deadline, its signals); its error ends the exec, hanging up, which
    /// kills the command.
    pub check: Option<&'a mut dyn FnMut() -> io::Result<()>>,
}

impl Env {
    /// The live environment `name`, in the data directory `data` (a
    /// snapshot's name is none).
    pub fn open(data: &Path, name: &str) -> io::Result<Env> {
        Ok(Env { socket: socket(data, name, "sock")? })
    }

    /// Reopen a client handle passed to another process. While the caller
    /// holds the socket file open its inode cannot be reused in this store.
    pub fn reopen(data: &Path, name: &str, inode: u64) -> io::Result<Env> {
        use std::os::unix::fs::MetadataExt;
        let env = Self::open(data, name)?;
        if env.socket.file.metadata()?.ino() != inode {
            return Err(missing(&env.socket.path));
        }
        Ok(env)
    }

    /// Its record (`pbox ps`'s), if its server is there.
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
        let ExecOptions { terminal, stat, stdin, check } = options;
        let mut s = self.socket.connect()?;
        command.validate()?;
        let tty = if terminal { TERMINAL } else { 0 };
        let counts = if stat { protocol::COUNTED } else { 0 };
        let mut request = command.message(tty | counts);
        // No input: its end, an empty STDIN, goes with the request, and the
        // command runs on this thread alone, as a thread is costly.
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
        let ran = replies(&mut s, out, err, check);
        let _ = s.shutdown(std::net::Shutdown::Both);
        ran
    }

    /// A snapshot of the environment, which makes environments in this
    /// state: it can be branched, checkpointed, or stopped, and runs no
    /// command.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        let name = ask_made_one(&self.socket, request::SNAPSHOT, &[], "snapshot")?;
        let path = self.socket.path.with_file_name(format!("{name}.snap"));
        Ok(Snapshot { socket: Socket::open(path)? })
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
            Ok(Env { socket: Socket::open(path)? })
        };
        let opened: io::Result<Vec<Env>> = names.iter().map(copy).collect();
        let why = match opened {
            Ok(made) if made.len() == copies as usize => return Ok(made),
            Ok(_) => why,
            Err(e) => e.to_string(),
        };
        // Opened again one at a time: the fds may have run out above.
        for env in names.iter().filter_map(|name| copy(name).ok()) {
            let _ = env.stop();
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
    fn stop(&self) -> io::Result<()> {
        let mut s = ask(self.socket(), request::STOP, &[])?;
        let server = peer(&s)?;
        s.set_read_timeout(Some(TAKEN_WITHIN))?;
        let name = self.name();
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
                let _ = remove_gone(&self.socket().path);
                let why = format!(
                    "{name} didn't take the stop within {} s and was killed; its journal may be cut short",
                    TAKEN_WITHIN.as_secs()
                );
                Err(io::Error::other(why))
            }
            Err(e) => Err(e),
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

/// How often `Env::exec`'s `check` runs while a command runs.
const CHECK_EVERY: Duration = Duration::from_millis(100);

/// A command's replies on `s`, its output to `out` and its errors to `err`
/// as they come, until its exit code, journal index, and count, if any;
/// `check`'s error, if it fails.
fn replies(
    s: &mut UnixStream,
    out: &mut dyn Write,
    err: &mut dyn Write,
    mut check: Option<&mut dyn FnMut() -> io::Result<()>>,
) -> io::Result<Exited> {
    let mut checked = Instant::now();
    loop {
        // Waited for a whole message at a time, as the server writes one,
        // and checked each `CHECK_EVERY`, replies or not: a command that
        // never stops writing (`yes`) always has one to read.
        if let Some(check) = check.as_deref_mut() {
            loop {
                let is_ready = is_readable(s.as_raw_fd(), CHECK_EVERY.as_millis() as i32);
                if is_ready && checked.elapsed() < CHECK_EVERY {
                    break;
                }
                check()?;
                checked = Instant::now();
            }
        }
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
    Socket::open(data.join("run").join(format!("{name}.{kind}")))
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
