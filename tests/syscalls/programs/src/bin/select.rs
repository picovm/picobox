//! select and pselect6 on a pipe: what is ready; nothing ready, at once
//! and after a timeout (the sets come back empty); waiting until a child
//! writes; and a closed fd.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

/// An fd_set holding `fd`.
fn set(fd: u64) -> [u64; 16] {
    let mut s = [0; 16];
    s[fd as usize / 64] |= 1 << (fd % 64);
    s
}

fn pselect6(n: u64, read: &mut [u64; 16], timeout: Option<[u64; 2]>) -> i64 {
    let ts = timeout.as_ref().map_or(0, |t| t.as_ptr() as u64);
    syscall6(__NR_pselect6, n, read.as_mut_ptr() as u64, 0, 0, ts, 0)
}

fn main() -> u64 {
    let (r, w) = guest::pipe(0);

    // x86-64's select, with a timeval: only the write end is ready.
    let (mut read, mut write) = (set(r), set(w));
    let tv = [0u64; 2];
    let (rp, wp) = (read.as_mut_ptr() as u64, write.as_mut_ptr() as u64);
    let n = syscall6(__NR_select, w + 1, rp, wp, 0, tv.as_ptr() as u64, 0);
    println!("select: {n}, read {:#x}, write {:#x}", read[0], write[0]);
    // An exceptional condition never comes: that set comes back empty.
    let (mut write, mut except) = (set(w), set(w));
    let (wp, ep) = (write.as_mut_ptr() as u64, except.as_mut_ptr() as u64);
    let n = syscall6(__NR_select, w + 1, 0, wp, ep, tv.as_ptr() as u64, 0);
    println!("except: {n}, write {:#x}, except {:#x}", write[0], except[0]);

    let mut read = set(r);
    let n = pselect6(r + 1, &mut read, Some([0, 10_000_000]));
    println!("10 ms, nothing to read: {n}, read {:#x}", read[0]);

    guest::write(w, b"x");
    let mut read = set(r);
    let n = pselect6(r + 1, &mut read, None);
    println!("after a write: {n}, read {:#x}", read[0]);
    let mut buf = [0u8; 1];
    guest::read(r, &mut buf);

    // No timeout: wait until a child writes.
    if guest::fork() == 0 {
        guest::write(w, b"y");
        guest::exit(0);
    }
    let mut read = set(r);
    let n = pselect6(r + 1, &mut read, None);
    println!("the child wrote: {n}, read {:#x}", read[0]);
    guest::wait(-1);

    guest::close(w);
    let mut write = set(w);
    let n = syscall6(__NR_pselect6, w + 1, 0, write.as_mut_ptr() as u64, 0, 0, 0);
    println!("a closed fd: {n}");
    0
}
