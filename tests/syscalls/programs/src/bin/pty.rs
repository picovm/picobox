//! Pseudo-terminals, as tmux uses them: /dev/ptmx gives a master,
//! /dev/pts/N its terminal, a pts device. What is typed at the master
//! reaches the terminal, `\r` read as `\n` and echoed back as `\r\n`; the
//! terminal's `\n` comes out as `\r\n`; without ECHO nothing is echoed. A
//! child that starts a session with the terminal as its controlling one
//! (TIOCSCTTY) is killed by ^C, and its child writes to it through
//! /dev/tty (a 5:0 device; ENXIO before TIOCSCTTY and after the child's
//! own setsid); a resize at the master signals its group SIGWINCH; the
//! window size set on one end reads back on the other; readlink of the
//! terminal's fd is its path (ttyname); with
//! the terminal closed the master reads EIO, and with the master closed
//! the terminal reads end-of-file and writes EIO; what isn't a terminal is
//! ENOTTY; in packet mode (TIOCPKT) a master's read starts with a status
//! byte. A master polls readable once there is something to read, and
//! reads what the terminal wrote before it closed, then EIO. (Only what ours and Linux's do alike: ours have no canonical
//! mode, a known difference from Linux.)

#![no_std]
#![no_main]

use guest::errno::{EIO, ENOTTY, ENXIO};
use guest::ioctl::{
    TCGETS, TCSETS, TIOCGPTN, TIOCGWINSZ, TIOCPKT, TIOCSCTTY, TIOCSPTLCK, TIOCSWINSZ,
};
use guest::linux::*;
use guest::{println, syscall3, syscall6};

guest::entry!(main);

fn ioctl(fd: u64, req: u32, arg: u64) -> i64 {
    syscall3(__NR_ioctl, fd, req as u64, arg)
}

/// `n` bytes from `fd`, however many reads they take (Linux's echo can
/// come in pieces).
fn read_n(fd: u64, buf: &mut [u8], n: usize) -> &str {
    let mut got = 0;
    while got < n {
        got += guest::read(fd, &mut buf[got..n]) as usize;
    }
    core::str::from_utf8(&buf[..n]).unwrap()
}

/// Whether `fd` has something to read within `ms` (pexpect and tmux poll a
/// master).
fn poll_in(fd: u64, ms: u64) -> bool {
    let mut pfd = pollfd { fd: fd as i32, events: POLLIN as i16, revents: 0 };
    syscall3(__NR_poll, &raw mut pfd as u64, 1, ms) == 1
}

/// A new pseudo-terminal's master, and its terminal's path.
fn open_pty() -> (u64, guest::Path) {
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let (mut n, unlock) = (0u32, 0u32);
    ioctl(master, TIOCGPTN, &raw mut n as u64);
    ioctl(master, TIOCSPTLCK, &raw const unlock as u64);
    (master, guest::path!("/dev/pts/{n}"))
}

fn main() -> u64 {
    let (master, pts) = open_pty();
    let path = pts.cstr();
    let term = guest::open(path, O_RDWR | O_NOCTTY) as u64;
    let mut tio =
        termios { c_iflag: 0, c_oflag: 0, c_cflag: 0, c_lflag: 0, c_line: 0, c_cc: [0; 19] };
    println!("a terminal: {}", ioctl(term, TCGETS, &raw mut tio as u64) == 0);
    let st = guest::stat(path, 0).unwrap();
    println!("a pts device: {}", st.st_rdev >> 8 == 136);
    let mut link = [0u8; 32];
    let fd_path = guest::path!("/proc/self/fd/{term}");
    let n = syscall3(__NR_readlink, fd_path.cstr().as_ptr() as u64, link.as_mut_ptr() as u64, 32);
    println!("its fd's link is its path: {}", &link[..n as usize] == path.to_bytes());
    // glibc's ttyname compares the fd's inode and device with the path's.
    let mut fst: stat = unsafe { core::mem::zeroed() };
    syscall3(__NR_fstat, term, &raw mut fst as u64, 0);
    println!("its fd is that file: {}", (fst.st_ino, fst.st_rdev) == (st.st_ino, st.st_rdev));
    // The master is /dev/ptmx's device; the terminal's /proc/self/fd/N
    // opens a terminal again.
    syscall3(__NR_fstat, master, &raw mut fst as u64, 0);
    let again = guest::open(fd_path.cstr(), O_RDWR | O_NOCTTY);
    let tty = ioctl(again.max(0) as u64, TCGETS, &raw mut tio as u64) == 0;
    println!(
        "the master /dev/ptmx's: {}; its fd opened again a terminal {tty}",
        fst.st_rdev == 5 << 8 | 2
    );
    guest::close(again.max(0) as u64);

    let mut buf = [0u8; 64];
    println!("nothing to read yet: {}", poll_in(master, 0));
    guest::write(master, b"hi\r");
    println!("typed: {:?}", read_n(term, &mut buf, 3));
    println!("echoed: {:?}", read_n(master, &mut buf, 4));
    guest::write(term, b"a\n");
    println!("then readable: {}", poll_in(master, 1000));
    println!("written: {:?}", read_n(master, &mut buf, 3));

    tio.c_lflag &= !(ICANON | ECHO);
    ioctl(term, TCSETS, &raw const tio as u64);
    guest::write(master, b"ab");
    println!("without echo: {:?}", read_n(term, &mut buf, 2));
    // VINTR 0 is disabled: a NUL typed is a NUL read, not ^C (tmux, which
    // Terminus 2 drives, sets c_cc entries so).
    tio.c_cc[VINTR as usize] = 0;
    ioctl(term, TCSETS, &raw const tio as u64);
    guest::write(master, b"\0");
    println!("a NUL, VINTR off: readable {}", poll_in(term, 1000));
    println!("read: {:?}", read_n(term, &mut buf, 1));
    tio.c_cc[VINTR as usize] = 3;
    ioctl(term, TCSETS, &raw const tio as u64);

    if guest::fork() == 0 {
        // A shell's background job (test.sh's) inherits SIGINT ignored.
        guest::sigaction(SIGINT, 0, 0); // SIG_DFL
        syscall3(__NR_setsid, 0, 0, 0);
        let before = guest::open(c"/dev/tty", O_RDWR);
        ioctl(term, TIOCSCTTY, 0);
        // ssh's password prompt: a child of the session opens /dev/tty.
        if guest::fork() == 0 {
            let tty = guest::open(c"/dev/tty", O_RDWR);
            let mut st: stat = unsafe { core::mem::zeroed() };
            syscall3(__NR_fstat, tty as u64, &raw mut st as u64, 0);
            syscall3(__NR_setsid, 0, 0, 0);
            let after = guest::open(c"/dev/tty", O_RDWR);
            let enxio = |r: i64| -r == ENXIO as i64;
            let ok = enxio(before) && enxio(after) && st.st_rdev == 5 << 8;
            // Through the terminal itself if /dev/tty didn't open, so a
            // failure reads as one, not as a hang.
            let fd = if tty < 0 { term } else { tty as u64 };
            guest::write(fd, if ok { b"r" } else { b"x" });
            guest::exit(0);
        }
        guest::wait(-1);
        let none = 0u64;
        loop {
            syscall6(__NR_rt_sigsuspend, &raw const none as u64, 8, 0, 0, 0, 0);
        }
    }
    println!("the child's: {:?}", read_n(master, &mut buf, 1));
    guest::write(master, b"\x03");
    let status = guest::wait(-1);
    println!("^C kills it: {}", status & 0x7f == SIGINT);
    // A resize at the master (tmux's of a pane) signals the foreground
    // group SIGWINCH, so the program there redraws.
    if guest::fork() == 0 {
        let winch = 1u64 << (SIGWINCH - 1);
        syscall6(__NR_rt_sigprocmask, SIG_BLOCK as u64, &raw const winch as u64, 0, 8, 0, 0);
        syscall3(__NR_setsid, 0, 0, 0);
        ioctl(term, TIOCSCTTY, 0);
        guest::write(term, b"k");
        let two_seconds = [2u64, 0];
        let (set, timeout) = (&raw const winch as u64, two_seconds.as_ptr() as u64);
        let got = syscall6(__NR_rt_sigtimedwait, set, 0, timeout, 8, 0, 0);
        guest::write(term, if got == SIGWINCH as i64 { b"w" } else { b"x" });
        guest::exit(0);
    }
    read_n(master, &mut buf, 1);
    let resized = winsize { ws_row: 40, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 };
    ioctl(master, TIOCSWINSZ, &raw const resized as u64);
    println!("a resize signals SIGWINCH (w): {:?}", read_n(master, &mut buf, 1));
    guest::wait(-1);
    let size = winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    let mut got = winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    ioctl(term, TIOCSWINSZ, &raw const size as u64);
    ioctl(master, TIOCGWINSZ, &raw mut got as u64);
    println!("window size: {} rows, {} columns", got.ws_row, got.ws_col);
    guest::write(term, b"bye\n");
    guest::close(term);
    println!("terminal closed: what it wrote first {:?}", read_n(master, &mut buf, 5));
    println!("then master reads EIO {}", -guest::read(master, &mut buf) == EIO as i64);

    let (master, path) = open_pty();
    let term = guest::open(path.cstr(), O_RDWR | O_NOCTTY) as u64;
    guest::close(master);
    let eof = guest::read(term, &mut buf);
    let eio = -guest::write(term, b"x") == EIO as i64;
    println!("master closed: terminal reads {eof}, writes EIO {eio}");

    // VTE's (xfce4-terminal's) packet mode: a master's read starts with
    // a status byte, 0 for data.
    let (master, path) = open_pty();
    let term = guest::open(path.cstr(), O_RDWR | O_NOCTTY) as u64;
    let on = 1i32;
    ioctl(master, TIOCPKT, &raw const on as u64);
    guest::write(term, b"p");
    let n = guest::read(master, &mut buf) as usize;
    println!("packet mode: {:?}", &buf[..n]);

    let null = guest::open(c"/dev/null", O_RDWR) as u64;
    println!(
        "/dev/null a terminal: ENOTTY {}",
        -ioctl(null, TCGETS, &raw mut tio as u64) == ENOTTY as i64
    );
    0
}
