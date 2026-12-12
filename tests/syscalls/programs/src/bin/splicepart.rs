//! A splice from a pipe into a terminal that takes only part of what it
//! is given (its room nearly full) moves only what the terminal took: the
//! rest stays in the pipe, as Linux's splice leaves it, none lost.

#![no_std]
#![no_main]

use guest::ioctl::{FIONREAD, TIOCGPTN, TIOCSPTLCK};
use guest::linux::*;
use guest::{println, syscall3, syscall6};

guest::entry!(main);

const SENT: i64 = 8192;

fn main() -> u64 {
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let (mut n, unlock) = (0u32, 0u32);
    syscall3(__NR_ioctl, master, TIOCGPTN as u64, &raw mut n as u64);
    syscall3(__NR_ioctl, master, TIOCSPTLCK as u64, &raw const unlock as u64);
    let flags = O_RDWR | O_NOCTTY | O_NONBLOCK;
    let terminal = guest::open(guest::path!("/dev/pts/{n}").cstr(), flags) as u64;
    // Shown till full, then a little read: room for a little more.
    while guest::write(terminal, &[b'x'; 1024]) > 0 {}
    guest::read(master, &mut [0u8; 100]);
    let (input, w) = guest::pipe(0);
    guest::write(w, &[b'y'; SENT as usize]);
    let moved = syscall6(__NR_splice, input, 0, terminal, 0, SENT as u64, 0).max(0);
    let mut left = 0i32;
    syscall3(__NR_ioctl, input, FIONREAD as u64, &raw mut left as u64);
    println!("moved and left: {}", if moved + left as i64 == SENT { "all" } else { "short" });
    0
}
