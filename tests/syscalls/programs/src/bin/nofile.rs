//! A process may open past 1,024 fds once it raises its soft
//! RLIMIT_NOFILE, as wineserver does (it holds one for every file its
//! clients have open, 1,592 for Firefox under Wine 11): fds past 1,024
//! from dup2 and F_DUPFD, written through, and polled. With an argument,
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
    let pollfd = [high as u32 as u64 | (POLLOUT as u64) << 32];
    let ready = syscall3(__NR_poll, pollfd.as_ptr() as u64, 1, 0);
    println!("poll of fd 3000: {ready}, revents {:#x}", pollfd[0] >> 48);
    if guest::args().nth(1).is_some() {
        let mut sets = [0u64; 3001 / 64 + 1];
        sets[3000 / 64] = 1 << (3000 % 64);
        let ret = guest::syscall6(__NR_select, 3001, 0, sets.as_ptr() as u64, 0, 0, 0);
        println!("select past FD_SETSIZE: {ret}");
    }
    0
}
