//! A ^C typed at a terminal's master interrupts its foreground group, its
//! controlling process's here: in the VM that is the program, pid 1, in group 1,
//! whose ^C was kill(-1), every process (missing), so no one had it.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering};
use guest::ioctl::{TIOCGPTN, TIOCSCTTY, TIOCSPTLCK};
use guest::linux::*;
use guest::{println, sigaction, syscall3};

guest::entry!(main);

static CAUGHT: AtomicU32 = AtomicU32::new(0);

extern "C" fn caught(_sig: i32) {
    CAUGHT.fetch_add(1, Ordering::Relaxed);
}

fn main() -> u64 {
    syscall3(__NR_setsid, 0, 0, 0); // natively; pid 1 leads its own already
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let (mut n, unlock) = (0u32, 0u32);
    syscall3(__NR_ioctl, master, TIOCGPTN as u64, &raw mut n as u64);
    syscall3(__NR_ioctl, master, TIOCSPTLCK as u64, &raw const unlock as u64);
    let terminal = guest::open(guest::path!("/dev/pts/{n}").cstr(), O_RDWR) as u64;
    syscall3(__NR_ioctl, terminal, TIOCSCTTY as u64, 0);
    sigaction(SIGINT, caught as *const () as u64, 0);
    guest::write(master, b"\x03");
    // Linux's comes as its line discipline runs, maybe after the write:
    // a millisecond at a time, a second at most.
    let ms = [0u64, 1_000_000];
    for _ in 0..1000 {
        if CAUGHT.load(Ordering::Relaxed) > 0 {
            break;
        }
        syscall3(__NR_nanosleep, ms.as_ptr() as u64, 0, 0);
    }
    println!("interrupted: {}", CAUGHT.load(Ordering::Relaxed));
    0
}
