//! Pipes: byte streams inside the guest, for pipes and named pipes, and
//! for sockets connected inside it (a socketpair, loopback, Unix), with
//! what a Unix socket's write passes besides (files, credentials).
//!
//! Sections, in order:
//! - A pipe: its bytes, its ends' counts, and its shape.
//! - Opening and closing: `pipe2`, named pipes, an end's drop.
//! - Reading and writing: an end's receive and send (`copy_front`), and its
//!   readiness.

use crate::fd::{self, install_target};
use crate::file::{OpenFileRef, Target};
use crate::sched::{self, Key, would_block};
use crate::{Global, Result, process};
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{MSG_PEEK, MSG_TRUNC, ucred};

// ## A pipe

/// What a pipe holds, as Linux's.
pub const CAPACITY: usize = 64 << 10;

/// The largest write that goes in whole (POSIX's), and the room poll calls
/// writable.
const PIPE_BUF: usize = 4096;

/// The largest blocking write that goes in whole, past CAPACITY if need
/// be (`write`); a larger one takes what fits, so a pipe holds at most
/// this past CAPACITY.
const WHOLE_WRITE: usize = 1 << 20;

/// The counts are of open files (shared by dup and fork) on each end,
/// None until one has opened. A named pipe's ends open one at a time:
/// until a writer has, a read waits rather than ending; until a reader
/// has, a write goes in rather than failing (Linux's open waits for the
/// other end instead).
pub struct Pipe {
    buf: VecDeque<u8>,
    readers: Option<usize>,
    writers: Option<usize>,
    shape: Shape,
    /// The writes that ever came, and the reads that made room where a
    /// writer may have lacked it: what an EPOLLET reader, and writer,
    /// report when moved (a writer told it is writable, then filled, is
    /// told again once a read makes room). Two, so a reader's own reads
    /// are no edge of its.
    writes: u64,
    reads: u64,
    /// Its number, which its ends' fstat gives (`file::object_ino`).
    pub ino: u64,
}

/// What a pipe's writes are besides its bytes: nothing, or each one's
/// message, in order.
enum Shape {
    /// A pipe's, a FIFO's, a pty half's, a loopback connection's.
    Bytes,
    /// A Unix stream's: a read goes on through messages (see `recv`).
    Stream(VecDeque<Message>),
    /// SOCK_SEQPACKET's, and a datagram or netlink socket's queue: a read
    /// takes one message, dropping what doesn't fit; a write goes in whole.
    Packets(VecDeque<Message>),
}

/// What a Unix socket's write sent besides its bytes: the files it passed
/// (SCM_RIGHTS) and its sender's credentials.
struct Message {
    /// Its bytes not yet read.
    len: usize,
    files: Vec<OpenFileRef>,
    cred: ucred,
}

pub type PipeRef = Rc<RefCell<Pipe>>;

/// Files of dropped pipes' messages, left for the outermost pipe's drop
/// to drop in a loop (None while no pipe's drop is emptying it): a file
/// passed may hold a socket whose pipe holds files passed in turn, as
/// deep as a program chains them (scmchain.rs).
static PASSED: Global<Option<Vec<OpenFileRef>>> = Global::new(None);

impl Drop for Pipe {
    fn drop(&mut self) {
        let (Shape::Stream(messages) | Shape::Packets(messages)) = &mut self.shape else { return };
        let files = messages.drain(..).flat_map(|m| m.files);
        let outermost = PASSED.get().is_none();
        PASSED.get().get_or_insert_default().extend(files);
        if !outermost {
            return;
        }
        while let Some(file) = PASSED.get().as_mut().unwrap().pop() {
            drop(file);
        }
        *PASSED.get() = None;
    }
}

impl Pipe {
    /// Its read side's key, by its number: a write, and its last writer's
    /// close, wake it.
    fn read_side(&self) -> Key {
        Key::Object(self.ino)
    }

    /// Its write side's: a read that leaves room for a write it lacked
    /// room for, and its last reader's close, wake it, as Linux's two wait
    /// queues (so a writable writer gets no wake, and no EPOLLET edge, from
    /// a read).
    fn write_side(&self) -> Key {
        Key::PipeRoom(self.ino)
    }

    fn no_reader(&self) -> bool {
        self.readers == Some(0)
    }

    /// No writer left: once empty, a read is the end.
    fn no_writer(&self) -> bool {
        self.writers == Some(0)
    }

    /// A pipe of `shape` with no end counted yet: `PipeEnd::open` counts
    /// each (a named pipe stays so until opened).
    fn with(shape: Shape) -> PipeRef {
        let ino = crate::file::object_ino();
        let buf = VecDeque::new();
        let pipe = Pipe { buf, readers: None, writers: None, shape, writes: 0, reads: 0, ino };
        Rc::new(RefCell::new(pipe))
    }

    pub fn new() -> PipeRef {
        Pipe::with(Shape::Bytes)
    }

    /// One direction of a Unix stream's connection: its writes are messages.
    pub fn stream() -> PipeRef {
        Pipe::with(Shape::Stream(VecDeque::new()))
    }

    /// One direction of a SOCK_SEQPACKET connection, or a netlink socket's
    /// queue: a read takes one message.
    pub fn packets() -> PipeRef {
        Pipe::with(Shape::Packets(VecDeque::new()))
    }

    /// A Unix datagram socket's queue, which any socket may send to: one
    /// writer more than its ends, never closed, so a read of none waits
    /// however the socket shuts its own write half.
    pub fn datagram() -> PipeRef {
        let pipe = Pipe::packets();
        pipe.borrow_mut().writers = Some(1);
        pipe
    }
}

// ## Opening and closing

/// A file's pipe ends in the guest (`rx`, `tx`): a pipe's end reads or
/// writes its buffer; a connected socket's (a socketpair's, a loopback
/// or Unix connection's) reads one and writes the other.
pub struct PipeEnd {
    pub rx: Option<PipeRef>,
    pub tx: Option<PipeRef>,
}

pub fn pipe2(fds: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    let pipe = Pipe::new();
    // Both ends opened before either is installed: should what follows the
    // first install fail (writing `fds`, the second install), that fd reads
    // the end, not a wait for a writer never opened.
    let reader = (open_end(&pipe, O_RDONLY), O_RDONLY);
    let writer = (open_end(&pipe, O_WRONLY), O_WRONLY);
    let install = |(end, access)| install_target(Target::Pipe(end), access, flags);
    fd::install_pair(fds, [reader, writer], install)
}

/// Opening a named pipe: an end of its pipe, as an open's `flags` ask. A
/// new pipe once both ends have opened and all have closed, as on Linux;
/// not before, since our open doesn't wait for the other end: a writer
/// done before the reader opens (`echo hi > p & cat p`) leaves what it
/// wrote, and the end, for the reader, as Linux's waiting open would.
/// Opening unblocks no one: a read waits for bytes or the last writer
/// gone, a write for room, and a pipe made anew has no one in it.
pub fn open_fifo(pipe: &mut PipeRef, flags: u32) -> PipeEnd {
    if pipe.borrow().no_reader() && pipe.borrow().no_writer() {
        *pipe = Pipe::new();
    }
    open_end(pipe, flags)
}

/// A new end of `pipe`, as `access` (an open's flags) asks: a named pipe's
/// open, or a pipe end's through /proc/self/fd/N.
pub fn open_end(pipe: &PipeRef, access: u32) -> PipeEnd {
    let access = access & O_ACCMODE;
    let (read, write) = (access != O_WRONLY, access != O_RDONLY);
    PipeEnd::open(read.then_some(pipe), write.then_some(pipe))
}

/// Closing an end may unblock a reader or writer on the other, and one
/// waiting in the end itself (a socket shut while a thread waits in it).
impl Drop for PipeEnd {
    fn drop(&mut self) {
        if let Some(rx) = &self.rx {
            *rx.borrow_mut().readers.as_mut().unwrap() -= 1;
            sched::wake(rx.borrow().write_side());
            sched::wake(rx.borrow().read_side());
        }
        if let Some(tx) = &self.tx {
            *tx.borrow_mut().writers.as_mut().unwrap() -= 1;
            sched::wake(tx.borrow().read_side());
            sched::wake(tx.borrow().write_side());
        }
    }
}

// ## Reading and writing

/// What a receive gives besides the bytes: the files passed with them, and
/// the sender's credentials if the reader asked for them (`passcred`:
/// its socket's SO_PASSCRED).
#[derive(Default)]
pub struct Passed {
    pub files: Vec<OpenFileRef>,
    pub cred: Option<ucred>,
}

/// Copy the first bytes of `buf` into all of `out` (a pipe's read,
/// stdin's), a slice at a time: byte by byte, the cost hung on what the
/// compiler inlined (tar | gzip took 6% more instructions).
pub fn copy_front(buf: &VecDeque<u8>, out: &mut [u8]) {
    let (front, back) = buf.as_slices();
    let k = front.len().min(out.len());
    out[..k].copy_from_slice(&front[..k]);
    let rest = out.len() - k;
    out[k..].copy_from_slice(&back[..rest]);
}

impl PipeEnd {
    /// The pipe it reads or writes (a pipe's end has one).
    pub fn pipe(&self) -> &PipeRef {
        self.rx.as_ref().or(self.tx.as_ref()).unwrap()
    }

    /// An end reading `rx` and writing `tx`, each counted open (`Drop`
    /// counts it closed).
    pub fn open(rx: Option<&PipeRef>, tx: Option<&PipeRef>) -> PipeEnd {
        if let Some(rx) = rx {
            *rx.borrow_mut().readers.get_or_insert(0) += 1;
        }
        if let Some(tx) = tx {
            *tx.borrow_mut().writers.get_or_insert(0) += 1;
        }
        PipeEnd { rx: rx.cloned(), tx: tx.cloned() }
    }

    /// Read into `out`, with what was passed with the bytes (a plain read
    /// drops the files, as Linux closes them): a message's files come with
    /// its first byte. A read goes up to a message with files and through
    /// it, and stops before another sender's if `passcred` asks for
    /// credentials, as Linux's; a packet's read takes one message. A peek
    /// (MSG_PEEK in `flags`) copies what the read would take and leaves it
    /// there, passing nothing. With MSG_TRUNC a packet's read says its
    /// whole length, however much was copied, as Linux's datagram sockets
    /// do (iproute2 sizes its buffer so). With nothing there yet but more
    /// to come, it waits, or fails if `nonblock`.
    pub fn recv(
        &self,
        out: &mut [u8],
        nonblock: bool,
        flags: u32,
        passcred: bool,
    ) -> Result<(usize, Passed)> {
        let Some(rx) = &self.rx else { return Ok((0, Default::default())) };
        let mut pipe = rx.borrow_mut();
        if pipe.buf.is_empty() {
            if pipe.no_writer() {
                return Ok((0, Default::default()));
            }
            sched::wait_on(pipe.read_side());
            return Err(would_block(nonblock));
        }
        let room = pipe.write_side();
        let Pipe { buf, shape, .. } = &mut *pipe;
        let packets = matches!(shape, Shape::Packets(_));
        // A writer may wait for room: one under `PIPE_BUF` (`send`, `room`),
        // or a packet's.
        let writer_may_wait = packets || CAPACITY.saturating_sub(buf.len()) < PIPE_BUF;
        let end = match shape {
            Shape::Bytes => buf.len(),
            Shape::Packets(messages) => messages.front().unwrap().len,
            Shape::Stream(messages) => {
                let ucred { pid, uid, gid } = messages.front().unwrap().cred;
                let mut end = 0;
                for m in messages.iter() {
                    let sender = (m.cred.pid, m.cred.uid, m.cred.gid);
                    if passcred && sender != (pid, uid, gid) {
                        break;
                    }
                    end += m.len;
                    if !m.files.is_empty() {
                        break;
                    }
                }
                end
            }
        };
        let n = end.min(out.len());
        copy_front(buf, &mut out[..n]);
        let said = if packets && flags & MSG_TRUNC != 0 { end } else { n };
        if flags & MSG_PEEK != 0 {
            return Ok((said, Default::default()));
        }
        // A packet goes whole, what didn't fit dropped.
        let taken = if packets { end } else { n };
        let mut passed = Passed::default();
        if let Shape::Stream(messages) | Shape::Packets(messages) = shape {
            passed.cred = passcred.then_some(messages.front().unwrap().cred);
            let mut left = taken;
            while left > 0 {
                let m = messages.front_mut().unwrap();
                passed.files.append(&mut m.files);
                let k = left.min(m.len);
                m.len -= k;
                left -= k;
                if m.len == 0 {
                    messages.pop_front();
                }
            }
        }
        buf.drain(..taken);
        // A write going in whole (up to WHOLE_WRITE) grows the buffer past
        // CAPACITY; one grown past 4 CAPACITY shrinks back once read under
        // CAPACITY, or a pipe kept its largest buffer for good. Below that
        // bar, a pipeline's writes (tar's 10 KiB, cat's 128 KiB) would grow
        // and shrink it, copying 64 KiB, each time it fills.
        if buf.capacity() > 4 * CAPACITY && buf.len() <= CAPACITY {
            buf.shrink_to(CAPACITY);
        }
        if writer_may_wait {
            pipe.reads += 1;
            sched::wake(room);
        }
        Ok((said, passed))
    }

    /// A write, passing `files` too. A writer ahead of its reader waits (or
    /// fails, if `nonblock`) once the pipe holds `CAPACITY`. Writes up to
    /// `PIPE_BUF` go in whole, a seqpacket one whatever its size; larger
    /// ones take what fits if `nonblock` or past `WHOLE_WRITE`, so poll's
    /// writable (`PIPE_BUF` free) means any write makes progress, and all
    /// of it if not.
    pub fn send(&self, bytes: &[u8], files: Vec<OpenFileRef>, nonblock: bool) -> Result<usize> {
        // No write half: a socket shut for writing (a pipe's read end
        // fails EBADF before here, by its mode).
        write(self.tx.as_ref().ok_or(EPIPE)?, bytes, files, nonblock)
    }

    /// How much waits to be read (all of it, a seqpacket's too, as Linux's
    /// FIONREAD says).
    pub fn unread(&self) -> usize {
        self.rx.as_ref().map_or(0, |p| p.borrow().buf.len())
    }

    /// How much a write may put in now (none with no write half), or
    /// EPIPE with no reader left, as the write would fail; the write side
    /// waited on whatever it finds (a poll's writable, a splice's room).
    pub fn room(&self) -> Result<usize> {
        let Some(tx) = &self.tx else { return Ok(0) };
        sched::wait_on(tx.borrow().write_side());
        let p = tx.borrow();
        if p.no_reader() { Err(EPIPE) } else { Ok(CAPACITY.saturating_sub(p.buf.len())) }
    }

    /// Whether what this writes to has no reader left: poll's POLLERR, by
    /// which asyncio learns a child's stdin closed (python-chess waits for
    /// that after its engine quits), watching it for EPOLLIN alone, so
    /// waited on even while writable.
    pub fn broken(&self) -> bool {
        let Some(tx) = &self.tx else { return false };
        sched::wait_on(tx.borrow().write_side());
        tx.borrow().no_reader()
    }

    /// The events that ever came to it: the writes to what it reads and
    /// the reads of what it writes (`Pipe::writes`, `Pipe::reads`).
    pub fn events(&self) -> u64 {
        let writes = self.rx.as_ref().map_or(0, |p| p.borrow().writes);
        writes + self.tx.as_ref().map_or(0, |p| p.borrow().reads)
    }

    /// Whether a read would find bytes, and a write would go ahead, now;
    /// each side waited on whatever it finds, as an EPOLLET entry that
    /// reported it waits for its next write (or for room). A read's end is
    /// `ended`, poll's hangup, apart.
    pub fn ready(&self) -> (bool, bool) {
        let read = self.rx.as_ref().is_some_and(|p| {
            sched::wait_on(p.borrow().read_side());
            !p.borrow().buf.is_empty()
        });
        (read, self.room().map_or(true, |room| room >= PIPE_BUF)) // EPIPE: a write fails
    }

    /// Whether what this reads has no writer left, or it reads nothing
    /// (shut for reading): its reads come to their end.
    pub fn ended(&self) -> bool {
        self.rx.as_ref().is_none_or(|p| p.borrow().no_writer())
    }
}

/// `PipeEnd::send`'s write into `tx`, which a Unix datagram socket's send
/// makes into the receiver's queue.
pub fn write(tx: &PipeRef, bytes: &[u8], files: Vec<OpenFileRef>, nonblock: bool) -> Result<usize> {
    let mut pipe = tx.borrow_mut();
    let packets = matches!(pipe.shape, Shape::Packets(_));
    // Nothing to write is no event, and no reader is missed: Linux's
    // pipe_write, and a stream socket's send, return 0 before they look
    // (a datagram's empty one goes on, to fail or count as an event).
    if bytes.is_empty() && !packets {
        return Ok(0);
    }
    if pipe.no_reader() {
        return Err(EPIPE); // and SIGPIPE: see signal::sigpipe
    }
    if packets && bytes.len() > CAPACITY {
        return Err(EMSGSIZE);
    }
    let room = CAPACITY.saturating_sub(pipe.buf.len());
    let whole = packets || bytes.len() <= PIPE_BUF;
    if room == 0 || (whole && bytes.len() > room) {
        sched::wait_on(pipe.write_side());
        return Err(would_block(nonblock));
    }
    // A blocking write up to WHOLE_WRITE goes in whole once there is room,
    // past CAPACITY if need be, where Linux's puts what fits and waits for
    // the rest: a syscall here can't wait halfway, and Wine fails on a
    // short write to its server's pipe ("partial write").
    let all_of_it = !nonblock && bytes.len() <= WHOLE_WRITE;
    let n = if all_of_it { bytes.len() } else { bytes.len().min(room) };
    pipe.buf.extend(&bytes[..n]);
    // An empty datagram is dropped: a read finds nothing (Linux delivers it).
    if let Shape::Stream(messages) | Shape::Packets(messages) = &mut pipe.shape
        && n > 0
    {
        messages.push_back(Message { len: n, files, cred: process::ucred() });
    }
    pipe.writes += 1;
    sched::wake(pipe.read_side());
    Ok(n)
}

/// Bytes put in by the kernel, up to `CAPACITY`: a terminal's echo, the
/// rest dropped, as Linux drops echo with no room (a master nobody reads
/// filled the VM's memory once).
pub fn put(pipe: &PipeRef, bytes: &[u8]) {
    let mut p = pipe.borrow_mut();
    let room = CAPACITY.saturating_sub(p.buf.len());
    p.buf.extend(&bytes[..bytes.len().min(room)]);
    p.writes += 1;
    sched::wake(p.read_side());
}
