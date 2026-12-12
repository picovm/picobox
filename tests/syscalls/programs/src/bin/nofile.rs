//! RLIMIT_NOFILE's soft limit holds: lowered to 64, the 65th fd is
//! EMFILE (dup2 to it EBADF), in a forked child too; with one fd
//! free, pipe2 is EMFILE and the fd stays free; a soft limit past the
//! hard is EINVAL, a hard one raised past it EPERM. A process may open
//! past 1,024 fds once it raises its soft limit, as wineserver does (it
//! holds one for every file its clients have open, 1,592 for Firefox
//! under Wine 11): fds past 1,024 from dup2 and F_DUPFD, written
//! through, and polled. With an argument,
//! a select whose sets reach past FD_SETSIZE while such an fd is open:
//! EINVAL here (Linux reads the bigger sets), so against fixed text.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall6};

guest::entry!(main);

fn main() -> u64 {
    let mut limit = [0u64; 2];
    syscall6(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, 0, limit.as_mut_ptr() as u64, 0, 0);
    println!("hard limit past 4096: {}", limit[1] >= 4096);
    let set = |cur: u64, max: u64| {
        let new = [cur, max];
        syscall6(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, new.as_ptr() as u64, 0, 0, 0)
    };
    println!("soft past hard: {}, hard raised: {}", set(8, 4), set(limit[1] + 1, limit[1] + 1));
    set(64, limit[1]);
    // The lowest free fd up from 0, until there is none under 64.
    let fill = || {
        let mut last = 0;
        loop {
            match syscall3(__NR_dup, 0, 0, 0) {
                fd if fd >= 0 => last = fd,
                err => return (last, err),
            }
        }
    };
    let child = guest::fork();
    if child == 0 {
        println!("a child's fds up to: {:?}", fill());
        guest::exit(0);
    }
    guest::wait(child);
    println!("fds up to: {:?}, dup2 to 64: {}", fill(), syscall3(__NR_dup2, 0, 64, 0));
    // One fd free: a pipe is EMFILE, and leaves the free one free.
    guest::close(63);
    let mut fds = [0u32; 2];
    let pipe = syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, 0, 0);
    println!("a pipe at one fd free: {pipe}, then a dup: {}", syscall3(__NR_dup, 0, 0, 0));
    for fd in 3..64 {
        guest::close(fd);
    }
    let raised = [4096, limit[1]];
    syscall6(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, raised.as_ptr() as u64, 0, 0, 0);
    let (r, w) = guest::pipe(0);
    let high = syscall3(__NR_dup2, w, 3000, 0);
    let next = syscall3(__NR_fcntl, w, F_DUPFD as u64, 2000);
    println!("dup2 to 3000: {high}, F_DUPFD from 2000: {next}");
    guest::write(high as u64, b"through 3000");
    let mut buf = [0u8; 12];
    guest::read(r, &mut buf);
    println!("read {:?}", core::str::from_utf8(&buf).unwrap());
    let mut pollfd = [high as u32 as u64 | (POLLOUT as u64) << 32];
    let ready = syscall3(__NR_poll, pollfd.as_mut_ptr() as u64, 1, 0);
    println!("poll of fd 3000: {ready}, revents {:#x}", pollfd[0] >> 48);
    if guest::args().nth(1).is_some() {
        let mut sets = [0u64; 3001 / 64 + 1];
        sets[3000 / 64] = 1 << (3000 % 64);
        let ret = guest::syscall6(__NR_select, 3001, 0, sets.as_ptr() as u64, 0, 0, 0);
        println!("select past FD_SETSIZE: {ret}");
    }
    0
}
