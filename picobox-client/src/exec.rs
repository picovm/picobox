//! Command execution on an environment's socket.

use crate::protocol::{self, Exited, read_message, reply};
use crate::{Check, Env, Exec, Source, Waiting};
use picobox_abi::control::{HEAD, MOST_STDIN, STDIN, TERMINAL, head};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

/// Input already in memory can travel with the command. A reader may block.
pub enum Stdin<'a> {
    Slices(&'a [&'a [u8]]),
    Stream(Box<dyn Read + Send>),
    /// A GET feeding a PUT in another environment.
    #[doc(hidden)]
    Transfer(&'a mut crate::transfer::Input),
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
        self.run(command, options, 0, |mut replies| {
            while let Some(bytes) = replies.stdout(err)? {
                out.write_all(&bytes)?;
                out.flush()?;
            }
            Ok(replies.exit.take().unwrap())
        })
    }

    pub(crate) fn run<'a, T>(
        &self,
        command: &Exec,
        options: ExecOptions<'a>,
        flags: u8,
        receive: impl FnOnce(Replies<'a>) -> io::Result<T>,
    ) -> io::Result<T> {
        let ExecOptions { terminal, stat, stdin: mut input, deadline, check } = options;
        if deadline.is_some_and(|at| at <= Instant::now()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut s = self.socket().connect()?;
        command.validate()?;
        let tty = if terminal { TERMINAL } else { 0 };
        let counts = if stat { protocol::COUNTED } else { 0 };
        let mut request = command.message(flags | tty | counts);
        if let Some(Stdin::Slices(parts)) = &input {
            let len = parts.iter().map(|part| part.len()).sum::<usize>();
            if len <= MOST_STDIN {
                if len != 0 {
                    request.extend_from_slice(&head(STDIN, len));
                    for part in *parts {
                        request.extend_from_slice(part);
                    }
                }
                input = None;
            }
        }
        if input.is_none() {
            request.extend_from_slice(&head(STDIN, 0));
        }
        // Never block a caller sending input while the command waits for it to read output.
        s.set_nonblocking(true)?;
        let sent = match s.write(&request) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            wrote => wrote?,
        };
        s.set_nonblocking(false)?;
        let receive =
            |s| receive(Replies { s, waiting: Waiting::new(deadline, check), exit: None });
        if sent == request.len() && input.is_none() {
            return receive(s);
        }
        let mut to = s.try_clone()?;
        let send = move |input: Option<Stdin<'_>>| -> io::Result<()> {
            to.write_all(&request[sent..])?;
            drop(request);
            let Some(input) = input else { return Ok(()) };
            let mut buf = vec![0; HEAD + MOST_STDIN];
            let mut forward = |reader: &mut dyn Read| -> io::Result<()> {
                loop {
                    let n = match reader.read(&mut buf[HEAD..]) {
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Ok(0) | Err(_) => return Ok(()),
                        Ok(n) => n,
                    };
                    buf[..HEAD].copy_from_slice(&head(STDIN, n));
                    to.write_all(&buf[..HEAD + n])?;
                }
            };
            match input {
                Stdin::Transfer(reader) => forward(reader)?,
                Stdin::Stream(mut reader) => forward(&mut reader)?,
                Stdin::Slices(parts) => {
                    for mut part in parts.iter().copied() {
                        forward(&mut part)?;
                    }
                }
            }
            to.write_all(&head(STDIN, 0))
        };
        let thread = std::thread::Builder::new();
        // A stream can block on input even after the command exits.
        match input {
            Some(Stdin::Stream(reader)) => {
                thread.spawn(move || send(Some(Stdin::Stream(reader))))?;
                receive(s)
            }
            _ => std::thread::scope(|scope| {
                thread.spawn_scoped(scope, move || send(input))?;
                receive(s)
            }),
        }
    }
}

pub(crate) struct Replies<'a> {
    s: UnixStream,
    waiting: Waiting<'a>,
    pub exit: Option<Exited>,
}

// Unblock a scoped sender before joining it, even if an output writer panics.
impl Drop for Replies<'_> {
    fn drop(&mut self) {
        let _ = self.s.shutdown(std::net::Shutdown::Both);
    }
}

impl Replies<'_> {
    pub fn stdout(&mut self, err: &mut dyn Write) -> io::Result<Option<Vec<u8>>> {
        while self.exit.is_none() {
            self.waiting.readable(self.s.as_raw_fd())?;
            let ended =
                || io::Error::new(io::ErrorKind::UnexpectedEof, "the command ended unfinished");
            let (kind, payload) = read_message(&mut self.s).map_err(|_| ended())?;
            match kind {
                reply::EXITED => {
                    self.exit = Some(protocol::read_exited(&payload).ok_or_else(ended)?);
                }
                reply::FROZEN => {
                    return Err(io::Error::other(String::from_utf8_lossy(&payload).into_owned()));
                }
                reply::STDERR => {
                    err.write_all(&payload)?;
                    err.flush()?;
                }
                _ => return Ok(Some(payload)),
            }
        }
        Ok(None)
    }
}
