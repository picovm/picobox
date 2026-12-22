//! Command execution on an environment's socket.

use crate::protocol::{self, Exited, read_message, reply};
use crate::{Check, Env, Exec, Source, Waiting};
use picobox_abi::control::{EMPTY_STDIN, MOST_STDIN, TERMINAL};
use std::io::{self, IoSlice, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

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
        let tty = if terminal { TERMINAL } else { 0 };
        let counts = if stat { protocol::COUNTED } else { 0 };
        let empty = if stdin.is_none() { EMPTY_STDIN } else { 0 };
        let waiting = Waiting::new(deadline, check);
        let (mut replies, request) = self.request(command, tty | counts | empty, waiting)?;
        let mut receive = |mut replies: Replies<'_>| {
            while let Some(bytes) = replies.stdout(err)? {
                out.write_all(&bytes)?;
                out.flush()?;
            }
            Ok(replies.exit.take().unwrap())
        };

        let thread = std::thread::Builder::new();
        let bytes = match stdin {
            None => &[][..],
            Some(Stdin::Bytes(data)) => data,
            Some(Stdin::Stream(reader)) => {
                // The reader may block even after the command exits.
                let mut to = replies.s.try_clone()?;
                thread.spawn(move || {
                    to.write_all(&request)?;
                    drop(request);
                    let mut reader = io::BufReader::with_capacity(MOST_STDIN, reader);
                    let _ = io::copy(&mut reader, &mut to);
                    to.shutdown(std::net::Shutdown::Write)
                })?;
                return receive(replies);
            }
        };
        // Never wait for send space while the command might be writing.
        let mut parts = &mut [IoSlice::new(&request), IoSlice::new(bytes)][..];
        replies.s.set_nonblocking(true)?;
        match replies.s.write_vectored(parts) {
            Ok(n) => IoSlice::advance_slices(&mut parts, n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        replies.s.set_nonblocking(false)?;
        if parts.is_empty() {
            if empty == 0 {
                replies.s.shutdown(std::net::Shutdown::Write)?;
            }
            return receive(replies);
        }
        let mut to = replies.s.try_clone()?;
        std::thread::scope(|scope| {
            thread.spawn_scoped(scope, move || {
                for part in parts {
                    to.write_all(part)?;
                }
                to.shutdown(std::net::Shutdown::Write)
            })?;
            receive(replies)
        })
    }

    pub(super) fn request<'a>(
        &self,
        command: &Exec,
        flags: u8,
        waiting: Waiting<'a>,
    ) -> io::Result<(Replies<'a>, Vec<u8>)> {
        command.validate()?;
        let s = self.socket().connect()?;
        Ok((Replies { s, waiting, exit: None }, command.message(flags)))
    }
}

pub(crate) struct Replies<'a> {
    pub(crate) s: UnixStream,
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
