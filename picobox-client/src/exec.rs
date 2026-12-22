//! Command encoding and execution on an environment's socket.

use crate::protocol::{self, Exited, read_message, reply};
use crate::{Check, Env, Source, Waiting};
use picobox_abi::control::{self, HEAD, MOST_STDIN, STDIN, TERMINAL, head};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

/// A command as our init's EXEC carries it (picobox-abi's `control`), an
/// image's or one in an environment (`Env::exec`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exec {
    /// Its directory (empty: the environment's).
    pub cwd: String,
    /// Who it runs as, as docker's `--user` names one (empty: an image's
    /// root, an environment's entrypoint's user).
    pub user: String,
    pub argv: Vec<String>,
    /// Its variables, `K=V`s (in an environment, added to the environment's).
    pub env: Vec<String>,
}

impl Exec {
    // An embedded NUL would shift every following field in init's EXEC.
    pub fn validate(&self) -> io::Result<()> {
        let Exec { cwd, user, argv, env } = self;
        let mut strings = [cwd, user].into_iter().chain(argv).chain(env);
        if strings.any(|s| s.contains('\0')) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(())
    }

    /// Its EXEC: `flags` (an entrypoint's `BACKGROUND`, a command's
    /// `TERMINAL` and `COUNTED`, or 0), then the command. A client's ask
    /// on the API socket too, which the server puts through to init,
    /// `COUNTED` taken off, as it does the STDIN messages after it (at most
    /// `MOST_STDIN` bytes each, an empty one last).
    pub fn message(&self, flags: u8) -> Vec<u8> {
        let Exec { cwd, user, argv, env } = self;
        control::Command::message(flags, cwd, user, argv, env)
    }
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
        let mut s = self.socket().connect()?;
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
            reply::FROZEN => {
                return Err(io::Error::other(String::from_utf8_lossy(&payload).into_owned()));
            }
            reply::STDERR => err,
            _ => out,
        };
        to.write_all(&payload)?;
        to.flush()?;
    }
}
