//! Pseudo-terminals, as little as tmux needs (agent harnesses drive a
//! shell through tmux).
//! Opening /dev/ptmx makes one and gives its master end; opening
//! /dev/pts/N gives its terminal end. A pseudo-terminal is two pipes, what
//! is typed and what is shown, with the line discipline applied as a write
//! goes in: ICRNL, ECHO, ISIG (^C), and ONLCR. Otherwise termios and the
//! window size are only kept for programs to read back. In packet mode
//! (TIOCPKT, VTE's) a master's read starts with a status byte, always
//! TIOCPKT_DATA. A process's controlling terminal is the one it last made
//! so (TIOCSCTTY), inherited and cleared by setsid; /dev/tty opens it (ssh's
//! password prompt under expect). Faked: no canonical mode; no sessions,
//! so TIOCSCTTY is refused to no one; numbers are not reused.

use crate::fs::{self, Body};
use crate::pipe::{Pipe, PipeEnds, PipeRef};
use crate::{OneCpu, Result, uaccess};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::*;
use picobox_image::{DEV_PTMX, DEV_TTY, device};

// ## A pseudo-terminal and its ends

/// The terminals' device numbers, Linux's: 136:N.
const TERMINAL_RDEV: u32 = device(136, 0);

/// Linux's for a new terminal, as programs read it back.
const NEW_TERMIOS: termios = termios {
    c_iflag: ICRNL | IXON,
    c_oflag: OPOST | ONLCR,
    c_cflag: B38400 | CS8 | CREAD | HUPCL,
    c_lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
    c_line: 0,
    c_cc: [3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26, 0, 18, 15, 23, 22, 0, 0, 0],
};

/// The next pseudo-terminal's number.
static NEXT: OneCpu<Cell<u32>> = OneCpu(Cell::new(0));

pub struct Pty {
    n: u32,
    /// /dev/pts/N's inode number, which its terminal end's fstat gives
    /// (ttyname compares them).
    ino: u64,
    termios: termios,
    /// termios2's input and output speeds, which follow its termios
    /// (TCGETS2, glibc's tcgetattr). TCSETS leaves them, where Linux's
    /// sets them from c_cflag's baud bits.
    speeds: [speed_t; 2],
    winsize: winsize,
    /// The foreground group, which ^C interrupts.
    pgrp: Option<u32>,
    /// TIOCPKT's packet mode.
    packet: bool,
    /// What is typed, and what is shown.
    input: PipeRef,
    output: PipeRef,
}

/// An open end of a pseudo-terminal: its pipes' ends, read and polled as a
/// pipe's (the master reads `output` and writes `input`).
pub struct PtyEnd {
    pub pipes: PipeEnds,
    pty: Rc<RefCell<Pty>>,
    /// The device number its fstat gives, as it was opened: /dev/ptmx's
    /// for the master (so it says which end it is), else /dev/pts/N's or
    /// /dev/tty's.
    pub rdev: u32,
}

// ## Opening and closing

/// /dev/ptmx opened: a new pseudo-terminal, /dev/pts/N made for it, and its
/// master end.
pub fn open_master() -> Result<PtyEnd> {
    let n = NEXT.get();
    NEXT.set(n + 1);
    // The node first, for its number (`Pty::ino`); it gets its terminal once
    // that is made.
    let node = at_pts(n, |w| fs::create(&w, S_IFCHR | 0o620, Body::Terminal(Weak::new())))?;
    let pty = Rc::new(RefCell::new(Pty {
        n,
        ino: node.borrow().ino,
        termios: NEW_TERMIOS,
        speeds: [38400; 2], // B38400's
        // 24x80, a console's, which `pbox exec -t`'s terminal keeps.
        winsize: winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 },
        pgrp: None,
        packet: false,
        input: Pipe::new(),
        output: Pipe::new(),
    }));
    node.borrow_mut().body = Body::Terminal(Rc::downgrade(&pty));
    Ok(open(&pty, DEV_PTMX))
}

/// /dev/pts/N opened: its terminal end.
pub fn open_terminal(pty: &Weak<RefCell<Pty>>) -> Result<PtyEnd> {
    let pty = pty.upgrade().ok_or(EIO)?;
    Ok(open(&pty, TERMINAL_RDEV | pty.borrow().n))
}

/// /dev/pts/N's device number; 0 once its terminal is gone (a node a
/// program moved away, so its last end's close didn't remove it).
pub fn rdev(pty: &Weak<RefCell<Pty>>) -> u32 {
    pty.upgrade().map_or(0, |pty| TERMINAL_RDEV | pty.borrow().n)
}

/// /dev/tty opened: the caller's controlling terminal's terminal end;
/// with none, ENXIO, as Linux's.
pub fn open_tty() -> Result<PtyEnd> {
    let tty = crate::task::process().tty.upgrade().ok_or(ENXIO)?;
    Ok(open(&tty, DEV_TTY))
}

/// An end of `pty`, an anon file of its own, as a pipe's ends are.
fn open(pty: &Rc<RefCell<Pty>>, rdev: u32) -> PtyEnd {
    let p = pty.borrow();
    let (rx, tx) = if rdev == DEV_PTMX { (&p.output, &p.input) } else { (&p.input, &p.output) };
    PtyEnd { pipes: PipeEnds::open(Some(rx), Some(tx)), pty: pty.clone(), rdev }
}

/// Both ends closed: /dev/pts/N goes, if it is still ours (a program may
/// have put a file there, the one open_master's create failed on).
impl Drop for Pty {
    fn drop(&mut self) {
        let ours = |w: fs::WalkEnd| match &w.found {
            Some(node) if node.borrow().ino == self.ino => fs::remove(&w, false),
            _ => Ok(()),
        };
        let _ = at_pts(self.n, ours);
    }
}

fn path(n: u32) -> Vec<u8> {
    format!("/dev/pts/{n}").into_bytes()
}

/// Walk to /dev/pts/N in the tree itself, not from the caller's root,
/// because the last end may close as its process exits, when its root is
/// going. The walk fails if a program removed or replaced /dev/pts.
fn at_pts<T>(n: u32, last: impl FnOnce(fs::WalkEnd) -> Result<T>) -> Result<T> {
    last(fs::walk_from(fs::tree_root(), &path(n))?)
}

// ## Reading and writing

impl PtyEnd {
    /// The master's end: /dev/ptmx's open.
    fn is_master(&self) -> bool {
        self.rdev == DEV_PTMX
    }

    /// Open the terminal's end again, through /proc/self/fd/N, as Linux
    /// opens its /dev/pts/N. For a master, Linux opens /dev/ptmx, a new
    /// terminal, which isn't done here.
    pub fn reopen(&self) -> Result<PtyEnd> {
        if self.is_master() {
            return Err(missing!(ENXIO, "a terminal master's /proc/self/fd reopened"));
        }
        Ok(open(&self.pty, self.rdev))
    }

    /// The number its fstat gives: for the terminal end, /dev/pts/N's
    /// (`Pty::ino`, as ttyname compares them); for the master, that of the
    /// pipe it reads.
    pub fn ino(&self) -> u64 {
        if self.is_master() { self.pipes.pipe().borrow().ino } else { self.pty.borrow().ino }
    }

    /// The terminal's path, /dev/pts/N (readlink of its fd: ttyname).
    pub fn path(&self) -> Option<Vec<u8>> {
        (!self.is_master()).then(|| path(self.pty.borrow().n))
    }

    /// A read, as a pipe's; but once the terminal is closed, the master's
    /// read is EIO, as on Linux (Python's pty and pexpect take it for the
    /// end). In packet mode (TIOCPKT) the master's data comes after a status
    /// byte.
    pub fn read(&self, out: &mut [u8], nonblock: bool) -> Result<usize> {
        let packet = self.is_master() && self.pty.borrow().packet;
        let status = if packet && !out.is_empty() { 1 } else { 0 };
        let data = &mut out[status..];
        let n = self.pipes.recv(data, nonblock, 0, false)?.len as usize;
        if n == 0 && self.is_master() && !data.is_empty() {
            return Err(EIO);
        }
        out[..status].fill(TIOCPKT_DATA as u8);
        Ok(status + n)
    }

    /// Write `bytes` through the line discipline: typed at the master, or
    /// shown by the terminal. It waits as a pipe's write does; with the
    /// other end closed, it is EIO (as on Linux, not EPIPE).
    pub fn write(&self, bytes: &[u8], nonblock: bool) -> Result<usize> {
        let eio = |e| if e == EPIPE { EIO } else { e };
        // With no room, it waits as a pipe's write does; with no reader, the
        // send fails with EPIPE, which is given as EIO.
        let room = match self.pipes.room() {
            Ok(0) | Err(_) => return self.pipes.send(bytes, Vec::new(), nonblock).map_err(eio),
            Ok(room) => room,
        };
        // A byte goes in as at most two (ONLCR's), so what is taken fits
        // whole (or, where two bytes meet a room of one, it waits as a pipe's
        // would).
        let fits = (room / 2).max(1);
        let take = bytes.len().min(fits);
        let bytes = &bytes[..take];
        let p = self.pty.borrow();
        let t = &p.termios;
        let (mut sent, mut echo, mut interrupt) = (Vec::new(), Vec::new(), false);
        // VINTR 0 is none (Linux's _POSIX_VDISABLE): a NUL is typed as itself.
        let vintr = t.c_cc[VINTR as usize];
        for &b in bytes {
            if !self.is_master() {
                p.put_output(&mut sent, b);
            } else if t.c_lflag & ISIG != 0 && vintr != 0 && b == vintr {
                interrupt = true;
            } else {
                let b = if b == b'\r' && t.c_iflag & ICRNL != 0 { b'\n' } else { b };
                if t.c_lflag & ECHO != 0 {
                    p.put_output(&mut echo, b);
                }
                sent.push(b);
            }
        }
        // Echo with no room is dropped, as Linux drops it, so a master nobody
        // reads can't fill memory. No echo, as with ECHO off, is no write, so
        // the master gets no edge from its own typing.
        let _ = crate::pipe::write(&p.output, &echo, Vec::new(), true);
        self.pipes.send(&sent, Vec::new(), nonblock).map_err(eio)?;
        // A ^C typed interrupts the foreground group, if one is set.
        if interrupt && let Some(pgrp) = p.pgrp {
            let _ = crate::signal::kill_group(pgrp, SIGINT as u64);
        }
        Ok(bytes.len())
    }
}

impl Pty {
    /// Put `b` in `out` as shown: `\n` as `\r\n` with ONLCR.
    fn put_output(&self, out: &mut Vec<u8>, b: u8) {
        if b == b'\n' && self.termios.c_oflag & (OPOST | ONLCR) == OPOST | ONLCR {
            out.push(b'\r');
        }
        out.push(b);
    }
}

// ## The terminal ioctls

/// Where termios2's speeds follow its termios.
const SPEEDS_AT: u64 = core::mem::offset_of!(termios2, c_ispeed) as u64;

/// The terminal ioctls, on either end (fd::ioctl has the others); others
/// are logged and ENOTTY.
pub fn ioctl(end: &PtyEnd, req: u32, arg: u64) -> Result<u64> {
    let mut p = end.pty.borrow_mut();
    match req {
        TCGETS => uaccess::write_struct(arg, &p.termios)?,
        TCSETS | TCSETSW | TCSETSF => p.termios = uaccess::read_struct(arg)?,
        TCGETS2 => {
            uaccess::write_struct(arg, &p.termios)?;
            uaccess::write_struct(arg + SPEEDS_AT, &p.speeds)?;
        }
        TCSETS2 | TCSETSW2 | TCSETSF2 => {
            p.termios = uaccess::read_struct(arg)?;
            p.speeds = uaccess::read_struct(arg + SPEEDS_AT)?;
        }
        TIOCGWINSZ => uaccess::write_struct(arg, &p.winsize)?,
        // No SIGWINCH: no workload resizes a terminal once it runs.
        TIOCSWINSZ => p.winsize = uaccess::read_struct(arg)?,
        TIOCGPTN if end.is_master() => uaccess::write_struct(arg, &p.n)?,
        TIOCSPTLCK if end.is_master() => {} // never locked
        // VTE's (xfce4-terminal's) master reads with a status byte.
        TIOCPKT if end.is_master() => p.packet = uaccess::read_struct::<i32>(arg)? != 0,
        // Make it the caller's controlling terminal, with the caller's group
        // as the foreground one; otherwise bash runs without job control and
        // ^C reaches no one.
        TIOCSCTTY => {
            crate::task::process().tty = Rc::downgrade(&end.pty);
            p.pgrp = Some(crate::task::getpgid(0)? as u32);
        }
        // None set: not its controlling terminal, as Linux says (bash then
        // runs without job control rather than waiting to be foreground);
        // not logged, as nothing is missing.
        TIOCGPGRP => uaccess::write_struct(arg, &p.pgrp.ok_or(ENOTTY)?)?,
        // A negative group is EINVAL, as on Linux; 0 sets no group.
        TIOCSPGRP => {
            let group: i32 = uaccess::read_struct(arg)?;
            p.pgrp = Some(u32::try_from(group).map_err(|_| EINVAL)?).filter(|&g| g != 0);
        }
        _ => return Err(missing!(ENOTTY, "terminal ioctl {req:#x}")),
    }
    Ok(0)
}
