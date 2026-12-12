//! select and pselect6 on a pipe: ready, not ready, timeouts, a wait for
//! a child, n far past the fd table, and fds past the sets' first word.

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

    // In a child, whose fd table is only as large as its open fds need:
    // natively, an inherited table past 1024 fds would make Linux read
    // past the set (EFAULT).
    guest::syscall3(__NR_close_range, w + 1, !0, 0);
    if guest::fork() == 0 {
        past_the_table(w);
        guest::exit(0);
    }
    guest::wait(-1);

    // Sets past their first word, with gaps: the read end's dup at 70, the
    // write end's at 130; fd n's own bit, a closed fd's, isn't looked at.
    guest::write(w, b"z");
    let (far_read, far_write, at_n) = (70, 130, 132);
    guest::syscall3(__NR_dup2, r, far_read, 0);
    guest::syscall3(__NR_dup2, w, far_write, 0);
    let (mut read, mut write) = (set(far_read), set(far_write));
    write[at_n as usize / 64] |= 1 << (at_n % 64);
    let (rp, wp) = (read.as_mut_ptr() as u64, write.as_mut_ptr() as u64);
    let n = syscall6(__NR_select, at_n, rp, wp, 0, tv.as_ptr() as u64, 0);
    println!("several words: {n}, read {:#x}, write {:#x}", read[1], write[2]);
    guest::read(r, &mut buf);

    guest::close(w);
    let mut write = set(w);
    let n = syscall6(__NR_pselect6, w + 1, 0, write.as_mut_ptr() as u64, 0, 0, 0);
    println!("a closed fd: {n}");
    0
}

/// n far past the table: the bytes past its bits, unmapped, aren't read.
fn past_the_table(w: u64) {
    let (prot, flags) = ((PROT_READ | PROT_WRITE) as u64, (MAP_PRIVATE | MAP_ANONYMOUS) as u64);
    let at = syscall6(__NR_mmap, 0, 2 * 4096, prot, flags, !0, 0) as u64;
    syscall6(__NR_munmap, at + 4096, 4096, 0, 0, 0, 0);
    let end = (at + 4096 - 128) as *mut [u64; 16];
    unsafe { end.write(set(w)) };
    let tv = [0u64; 2];
    let n = syscall6(__NR_select, 1 << 20, 0, end as u64, 0, tv.as_ptr() as u64, 0);
    println!("n past the table: {n}");
}
