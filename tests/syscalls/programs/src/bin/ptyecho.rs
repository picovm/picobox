//! A pseudo-terminal's echo is bounded: a MiB typed with ECHO on and the
//! master never reading leaves about a pipe's worth of echo, as Linux
//! drops echo that has no room.

#![no_std]
#![no_main]

use guest::ioctl::{TCGETS, TCSETS, TIOCGPTN, TIOCSPTLCK};
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

const TYPED: usize = 1 << 20;

fn ioctl(fd: u64, req: u32, arg: u64) -> i64 {
    syscall3(__NR_ioctl, fd, req as u64, arg)
}

fn main() -> u64 {
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let (mut n, unlock) = (0u32, 0u32);
    ioctl(master, TIOCGPTN, &raw mut n as u64);
    ioctl(master, TIOCSPTLCK, &raw const unlock as u64);
    let pts = guest::path!("/dev/pts/{n}");
    let terminal = guest::open(pts.cstr(), O_RDWR | O_NOCTTY) as u64;
    let mut t =
        termios { c_iflag: 0, c_oflag: 0, c_cflag: 0, c_lflag: 0, c_line: 0, c_cc: [0; 19] };
    ioctl(terminal, TCGETS, &raw mut t as u64);
    t.c_lflag &= !ICANON;
    t.c_lflag |= ECHO;
    ioctl(terminal, TCSETS, &raw const t as u64);
    let reader = guest::fork();
    if reader == 0 {
        guest::close(master);
        let (mut buf, mut got) = ([0u8; 4096], 0);
        while got < TYPED {
            got += guest::read(terminal, &mut buf) as usize;
        }
        guest::exit(0);
    }
    guest::close(terminal);
    let typed = [b'a'; 4096];
    let mut sent = 0;
    while sent < TYPED {
        sent += guest::write(master, &typed[..(TYPED - sent).min(typed.len())]) as usize;
    }
    guest::wait(reader);
    // What echo is left, read without waiting (EAGAIN, or EIO once the
    // terminal is closed and it is all read).
    syscall3(__NR_fcntl, master, F_SETFL as u64, O_NONBLOCK as u64);
    let (mut buf, mut echoed) = ([0u8; 4096], 0);
    loop {
        let n = guest::read(master, &mut buf);
        if n <= 0 {
            break;
        }
        echoed += n as usize;
    }
    println!(
        "typed {TYPED}, terminal read it all, echo left at most 128 KiB: {}",
        echoed <= 128 << 10
    );
    0
}
