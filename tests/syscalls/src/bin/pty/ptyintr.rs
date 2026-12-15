//! A ^C typed at a terminal's master interrupts its foreground group, its
//! controlling process's here: in the VM that is the program, pid 1, in group 1,
//! whose ^C was kill(-1), every process (missing), so no one had it.

use core::sync::atomic::{AtomicU32, Ordering};
use guest::ioctl::TIOCSCTTY;
use guest::linux::*;
use guest::{println, sigaction, syscall3};

static CAUGHT: AtomicU32 = AtomicU32::new(0);

extern "C" fn caught(_sig: i32) {
    CAUGHT.fetch_add(1, Ordering::Relaxed);
}

pub fn run() -> u64 {
    syscall3(__NR_setsid, 0, 0, 0); // natively; pid 1 leads its own already
    let (master, pts) = guest::open_pty();
    let terminal = guest::open(pts.cstr(), O_RDWR) as u64;
    syscall3(__NR_ioctl, terminal, TIOCSCTTY as u64, 0);
    sigaction(SIGINT, caught as *const () as u64, 0);
    guest::write(master, b"\x03");
    // Linux's comes as its line discipline runs, maybe after the write:
    // a millisecond at a time, a second at most.
    for _ in 0..1000 {
        if CAUGHT.load(Ordering::Relaxed) > 0 {
            break;
        }
        guest::sleep_ms(1);
    }
    println!("interrupted: {}", CAUGHT.load(Ordering::Relaxed));
    0
}
