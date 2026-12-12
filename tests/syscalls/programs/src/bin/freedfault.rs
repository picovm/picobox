//! A child touches pages and frees one, then writes from where they
//! were, its fault absorbed (with "fault"), or else from a buffer of its
//! own, and exits: the frames left held once it has are the same either
//! way (`the_scratch_page_holds_no_programs_page`).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{syscall3, syscall6};

guest::entry!(main);

const LEN: u64 = 8 << 20;

fn main() -> u64 {
    let fault = guest::args().nth(1) == Some(c"fault");
    let pid = guest::fork();
    if pid != 0 {
        guest::wait(pid);
        return 0;
    }
    let rw = (PROT_READ | PROT_WRITE) as u64;
    let anon = (MAP_PRIVATE | MAP_ANONYMOUS) as u64;
    let pages = syscall6(__NR_mmap, 0, LEN, rw, anon, u64::MAX, 0) as u64;
    for page in (pages..pages + LEN).step_by(4096) {
        unsafe { (page as *mut u8).write_volatile(1) };
    }
    // The middle page alone: its frame, the next one taken, is one whose
    // 2 MiB page the child's other frames fill.
    let middle = pages + LEN / 2;
    syscall3(__NR_munmap, middle, 4096, 0);
    let own = *b"x";
    let from = if fault { middle } else { own.as_ptr() as u64 };
    syscall3(__NR_write, 1, from, 1);
    0
}
