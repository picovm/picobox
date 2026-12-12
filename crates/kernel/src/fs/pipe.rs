//! Pipes and socketpairs: byte streams inside the guest, with what a
//! socketpair's write passes besides (files, credentials); named pipes
//! open onto one.

use super::Kind;
use crate::{BLOCK, Result};
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::ucred;

/// What a pipe holds, as Linux's.
pub const CAPACITY: usize = 64 << 10;

/// The counts are of open files (shared by dup and fork) on each end. A
/// named pipe's ends open one at a time: until a writer has, a read waits
/// rather than ending; until a reader has, a write goes in rather than
/// failing (Linux's open waits for the other end instead).
#[derive(Default)]
pub struct Pipe {
    pub buf: VecDeque<u8>,
    pub readers: usize,
    pub writers: usize,
    had_reader: bool,
    had_writer: bool,
    /// A socketpair's: each write's message, in order (a pipe keeps none).
    messages: Option<VecDeque<Message>>,
    /// SOCK_SEQPACKET's: a read takes one message, dropping what doesn't fit.
    packets: bool,
    /// SO_PASSCRED, set on the reading end: reads come with credentials.
    pub passcred: bool,
}

impl Pipe {
    fn no_reader(&self) -> bool {
        self.readers == 0 && self.had_reader
    }
}

/// What a socketpair's write sent besides its bytes: the files it passed
/// (SCM_RIGHTS) and its sender's credentials.
struct Message {
    /// Its bytes not yet read.
    len: usize,
    files: Vec<crate::file::FileRef>,
    cred: ucred,
}

/// What a receive gives besides the bytes: the files passed with them, and
/// the sender's credentials if the reader asked for them (SO_PASSCRED).
#[derive(Default)]
pub struct Passed {
    pub files: Vec<crate::file::FileRef>,
    pub cred: Option<ucred>,
}

fn same_sender(a: &ucred, b: &ucred) -> bool {
    a.pid == b.pid && a.uid == b.uid && a.gid == b.gid
}

pub type PipeRef = Rc<RefCell<Pipe>>;

impl Pipe {
    pub fn new() -> PipeRef {
        let pipe = Pipe::fifo();
        pipe.borrow_mut().open(true, true);
        pipe
    }

    /// One direction of a socketpair: its writes are messages.
    pub fn socket(packets: bool) -> PipeRef {
        let pipe = Pipe::new();
        pipe.borrow_mut().messages = Some(VecDeque::new());
        pipe.borrow_mut().packets = packets;
        pipe
    }

    /// For a named pipe: no end open yet.
    pub fn fifo() -> PipeRef {
        Rc::new(RefCell::new(Pipe::default()))
    }

    /// One more end, to read or to write.
    fn open(&mut self, read: bool, write: bool) {
        if read {
            self.readers += 1;
            self.had_reader = true;
        }
        if write {
            self.writers += 1;
            self.had_writer = true;
        }
    }
}

/// Opening a named pipe: an end of its pipe, as `access` asks. A new pipe
/// once both ends have opened and all have closed, as on Linux; not
/// before, since our open doesn't wait for the other end: a writer done
/// before the reader opens (`echo hi > p & cat p`) leaves what it wrote,
/// and the end, for the reader, as Linux's waiting open would.
pub fn open_fifo(pipe: &mut PipeRef, access: u32) -> Kind {
    let done = |p: &Pipe| p.readers == 0 && p.writers == 0 && p.had_reader && p.had_writer;
    if done(&pipe.borrow()) {
        *pipe = Pipe::fifo();
    }
    let (read, write) = (access != O_WRONLY, access != O_RDONLY);
    pipe.borrow_mut().open(read, write);
    crate::proc::notify(); // a reader waiting for a writer
    Kind::Pipe(Stream { rx: read.then(|| pipe.clone()), tx: write.then(|| pipe.clone()) })
}

/// Copy the first bytes of `buf` into all of `out`, a slice at a time:
/// byte by byte, the cost hung on what the compiler inlined (tar | gzip
/// took 6% more instructions).
fn copy_front(buf: &VecDeque<u8>, out: &mut [u8]) {
    let (front, back) = buf.as_slices();
    let k = front.len().min(out.len());
    out[..k].copy_from_slice(&front[..k]);
    let rest = out.len() - k;
    out[k..].copy_from_slice(&back[..rest]);
}

/// One end of a byte stream inside the guest: a pipe's end reads or writes
/// its buffer; a socketpair's end, or a loopback connection's, reads one
/// and writes the other's.
pub struct Stream {
    pub rx: Option<PipeRef>,
    pub tx: Option<PipeRef>,
}

impl Stream {
    /// Read into `out`; None if nothing is there yet but may come. Files
    /// passed with the bytes are dropped, as Linux closes them.
    pub fn read(&self, out: &mut [u8]) -> Option<usize> {
        self.recv(out).map(|(n, _)| n)
    }

    /// Copy what waits into `out`, leaving it there (MSG_PEEK); None if
    /// nothing is there yet but may come.
    pub fn peek(&self, out: &mut [u8]) -> Option<usize> {
        let Some(pipe) = &self.rx else { return Some(0) };
        let pipe = pipe.borrow();
        if pipe.buf.is_empty() {
            return if pipe.writers > 0 || !pipe.had_writer { None } else { Some(0) };
        }
        let n = pipe.buf.len().min(out.len());
        copy_front(&pipe.buf, &mut out[..n]);
        Some(n)
    }

    /// Read into `out`, with what was passed with the bytes: a message's
    /// files come with its first byte. A read stops before a message with
    /// files (unless it is the first) or from another sender, if
    /// credentials are asked for; a seqpacket read takes one message.
    pub fn recv(&self, out: &mut [u8]) -> Option<(usize, Passed)> {
        let Some(pipe) = &self.rx else { return Some((0, Default::default())) };
        let mut pipe = pipe.borrow_mut();
        if pipe.buf.is_empty() {
            let more = pipe.writers > 0 || !pipe.had_writer;
            return if more { None } else { Some((0, Default::default())) };
        }
        let Pipe { buf, messages, packets, passcred, .. } = &mut *pipe;
        let mut n = buf.len().min(out.len());
        let mut dropped = 0;
        let mut passed = Passed::default();
        if let Some(messages) = messages {
            let first = messages.front_mut().unwrap();
            passed = Passed {
                files: core::mem::take(&mut first.files),
                cred: passcred.then_some(first.cred),
            };
            let cred = first.cred;
            let along = messages.iter().enumerate().take_while(|(i, m)| {
                *i == 0
                    || !*packets
                        && m.files.is_empty()
                        && (!*passcred || same_sender(&m.cred, &cred))
            });
            let end: usize = along.map(|(_, m)| m.len).sum();
            n = n.min(end);
            if *packets {
                dropped = end - n;
            }
            let mut left = n + dropped;
            while left > 0 {
                let m = messages.front_mut().unwrap();
                let k = left.min(m.len);
                m.len -= k;
                left -= k;
                if m.len == 0 {
                    messages.pop_front();
                }
            }
        }
        copy_front(buf, &mut out[..n]);
        buf.drain(..n + dropped);
        crate::proc::notify(); // room for a writer
        Some((n, passed))
    }

    /// A writer ahead of its reader blocks once the pipe holds `CAPACITY`.
    /// Writes up to 4 KiB go in whole (POSIX's PIPE_BUF); larger ones take
    /// what fits, so poll's writable (4 KiB free) means any write makes
    /// progress.
    pub fn write(&self, bytes: &[u8]) -> Result<usize> {
        self.send(bytes, Vec::new())
    }

    /// A write passing `files` too; a seqpacket one goes in whole or not.
    pub fn send(&self, bytes: &[u8], files: Vec<crate::file::FileRef>) -> Result<usize> {
        let mut pipe = self.tx.as_ref().ok_or(EBADF)?.borrow_mut();
        if pipe.readers == 0 && pipe.had_reader {
            return Err(EPIPE); // and SIGPIPE: see signal::sigpipe
        }
        if pipe.packets && bytes.len() > CAPACITY {
            return Err(EMSGSIZE);
        }
        let room = CAPACITY - pipe.buf.len();
        let whole = pipe.packets || bytes.len() <= 4096;
        if room == 0 || whole && bytes.len() > room {
            return Err(BLOCK);
        }
        let n = bytes.len().min(room);
        pipe.buf.extend(&bytes[..n]);
        if let Some(messages) = &mut pipe.messages
            && n > 0
        {
            messages.push_back(Message { len: n, files, cred: crate::proc::cred::current() });
        }
        crate::proc::notify();
        Ok(n)
    }

    /// How much a write may put in now (no limit with no reader left: it
    /// fails, EPIPE).
    pub fn room(&self) -> usize {
        let room = |p: &Pipe| if p.no_reader() { usize::MAX } else { CAPACITY - p.buf.len() };
        self.tx.as_ref().map_or(0, |p| room(&p.borrow()))
    }

    /// Whether what this writes to has no reader left: poll's POLLERR, by
    /// which asyncio learns a child's stdin closed (python-chess waits for
    /// that after its engine quits).
    pub fn broken(&self) -> bool {
        self.tx.as_ref().is_some_and(|p| p.borrow().no_reader())
    }

    /// Whether a read, and a write, would go ahead now.
    pub fn ready(&self) -> (bool, bool) {
        let read = self.rx.as_ref().is_some_and(|p| {
            let p = p.borrow();
            !p.buf.is_empty() || p.writers == 0 && p.had_writer
        });
        let write = self.room() >= 4096; // or no reader left: EPIPE
        (read, write)
    }
}

/// Closing an end may unblock a reader or writer on the other.
impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(rx) = &self.rx {
            rx.borrow_mut().readers -= 1;
        }
        if let Some(tx) = &self.tx {
            tx.borrow_mut().writers -= 1;
        }
        crate::proc::notify();
    }
}
