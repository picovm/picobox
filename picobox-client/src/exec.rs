//! Command execution on an environment's socket.

use crate::protocol::{self, Exited, reply};
use crate::{Check, Env, Exec, Source, Waiting};
use picobox_abi::control::{EMPTY_STDIN, MOST_STDIN, TERMINAL, payload_len};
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
        let mut waiting = Waiting::new(deadline, check);
        let (mut replies, request) = self.request(command, tty | counts | empty)?;
        let mut bufs;
        let mut pending = match stdin {
            Some(Stdin::Stream(reader)) => {
                // The reader may block even after the command exits.
                let mut to = replies.s.try_clone()?;
                std::thread::Builder::new().spawn(move || {
                    to.write_all(&request)?;
                    drop(request);
                    let mut reader = io::BufReader::with_capacity(MOST_STDIN, reader);
                    let _ = io::copy(&mut reader, &mut to);
                    to.shutdown(std::net::Shutdown::Write)
                })?;
                &mut [][..]
            }
            input => {
                let bytes = if let Some(Stdin::Bytes(data)) = input { data } else { &[] };
                bufs = [IoSlice::new(&request), IoSlice::new(bytes)];
                &mut bufs[..]
            }
        };
        // Try sending immediately. After a short write, service both
        // directions so neither a full socket nor continuous output stalls stdin.
        let mut ready = libc::POLLOUT;
        loop {
            if !pending.is_empty() && ready & libc::POLLOUT != 0 {
                replies.s.set_nonblocking(true)?;
                let sent = replies.s.write_vectored(pending);
                replies.s.set_nonblocking(false)?;
                match sent {
                    Ok(n) => {
                        IoSlice::advance_slices(&mut pending, n);
                        if pending.is_empty() && empty == 0 {
                            replies.s.shutdown(std::net::Shutdown::Write)?;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => pending = &mut [],
                    Err(e) => return Err(e),
                }
            }
            if ready & !libc::POLLOUT != 0 {
                if let Some(len) = replies.read_reply(err)? {
                    out.write_all(replies.read_payload(len)?)?;
                    out.flush()?;
                }
                if let Some(exit) = replies.exit.take() {
                    return Ok(exit);
                }
            }
            let events =
                if pending.is_empty() { libc::POLLIN } else { libc::POLLIN | libc::POLLOUT };
            ready = waiting.wait(replies.s.as_raw_fd(), events)?;
        }
    }

    pub(super) fn request(&self, command: &Exec, flags: u8) -> io::Result<(Replies, Vec<u8>)> {
        command.validate()?;
        let s = self.socket().connect()?;
        Ok((Replies::new(s), command.message(flags)))
    }
}

pub(crate) struct Replies {
    pub(crate) s: UnixStream,
    pub exit: Option<Exited>,
    buf: Vec<u8>,
}

// Hang up even while a stream reader still owns a copy of the socket.
impl Drop for Replies {
    fn drop(&mut self) {
        let _ = self.s.shutdown(std::net::Shutdown::Both);
    }
}

impl Replies {
    pub(crate) fn new(s: UnixStream) -> Self {
        Self { s, exit: None, buf: Vec::new() }
    }

    fn read_payload(&mut self, len: usize) -> io::Result<&[u8]> {
        self.buf.resize(len, 0);
        self.s.read_exact(&mut self.buf)?;
        Ok(&self.buf)
    }

    /// Leave stdout on the socket so a file reader can supply its own buffer.
    pub(crate) fn read_reply(&mut self, err: &mut dyn Write) -> io::Result<Option<usize>> {
        let ended = || io::Error::new(io::ErrorKind::UnexpectedEof, "the command ended unfinished");
        let head = protocol::read_head(&mut self.s).map_err(|_| ended())?;
        let len = payload_len(&head);
        match head[0] {
            reply::EXITED => {
                self.exit = Some(protocol::read_exited(self.read_payload(len)?).ok_or_else(ended)?);
            }
            reply::FROZEN => {
                return Err(io::Error::other(
                    String::from_utf8_lossy(self.read_payload(len)?).into_owned(),
                ));
            }
            reply::STDERR => {
                err.write_all(self.read_payload(len)?)?;
                err.flush()?;
            }
            _ => return Ok(Some(len)),
        }
        Ok(None)
    }
}
