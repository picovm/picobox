//! Pseudo-terminals, as tmux uses them: echo and newline translation, a
//! controlling terminal and /dev/tty, window size, hangups, packet mode,
//! and polling. Only what ours and Linux's do alike (ours have no
//! canonical mode).

#![no_std]
#![no_main]

use guest::errno::{EIO, ENOTTY, ENXIO};
use guest::ioctl::{
    TCGETS, TCGETS2, TCSETS, TCSETS2, TIOCGPTN, TIOCGWINSZ, TIOCPKT, TIOCSCTTY, TIOCSPTLCK,
    TIOCSWINSZ,
};
use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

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
    termios2s(term, &tio);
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
    // The master's own write, without echo, gives it nothing to read, so
    // no edge (EPOLLET); the terminal's write, left unread, does.
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let mut event = [0u8; 12];
    event[..4].copy_from_slice(&(EPOLLIN | EPOLLET).to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, master, event.as_ptr() as u64);
    let mut edges = |ms| syscall4(__NR_epoll_pwait, ep, event.as_mut_ptr() as u64, 1, ms);
    guest::write(term, b"t");
    let theirs = edges(1000);
    guest::write(master, b"m");
    let ours = edges(100);
    println!("edges: the terminal's write {theirs}, the master's own {ours}");
    read_n(master, &mut buf, 1);
    read_n(term, &mut buf, 1);
    // VINTR 0 is disabled: a NUL typed is a NUL read, not ^C (tmux sets
    // c_cc entries so).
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

/// termios2's calls (glibc's tcgetattr and tcsetattr, so isatty): its
/// termios is TCGETS's, and what TCSETS2 sets TCGETS reads.
fn termios2s(term: u64, tio: &termios) {
    let mut tio2: termios2 = unsafe { core::mem::zeroed() };
    println!("TCGETS2: {}", ioctl(term, TCGETS2, &raw mut tio2 as u64));
    let same = (tio2.c_iflag, tio2.c_oflag, tio2.c_cflag, tio2.c_lflag, tio2.c_cc)
        == (tio.c_iflag, tio.c_oflag, tio.c_cflag, tio.c_lflag, tio.c_cc);
    println!("its termios TCGETS's: {same}, speeds {} {}", tio2.c_ispeed, tio2.c_ospeed);
    let mut raw = tio2;
    raw.c_lflag &= !ECHO;
    println!("TCSETS2: {}", ioctl(term, TCSETS2, &raw const raw as u64));
    let mut now: termios = unsafe { core::mem::zeroed() };
    ioctl(term, TCGETS, &raw mut now as u64);
    println!("echo off as TCGETS reads: {}", now.c_lflag & ECHO == 0);
    ioctl(term, TCSETS2, &raw const tio2 as u64);
}
