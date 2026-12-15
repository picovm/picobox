//! A splice from a pipe into a terminal that takes only part of what it
//! is given (its room nearly full) moves only what the terminal took: the
//! rest stays in the pipe, as Linux's splice leaves it, none lost.

use guest::ioctl::FIONREAD;
use guest::linux::*;
use guest::{println, syscall3, syscall6};

const SENT: i64 = 8192;

pub fn run() -> u64 {
    let (master, pts) = guest::open_pty();
    let terminal = guest::open(pts.cstr(), O_RDWR | O_NOCTTY | O_NONBLOCK) as u64;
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
