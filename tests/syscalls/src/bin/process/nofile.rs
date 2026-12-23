//! RLIMIT_NOFILE's soft limit holds (EMFILE past it, EPERM past the hard),
//! and once raised, fds past 1,024 work, as wineserver needs. With an
//! argument, a select past FD_SETSIZE with such an fd open: EINVAL here.

use guest::linux::*;
use guest::net::{AF_UNIX, SOCK_STREAM};
use guest::{println, syscall3, syscall6};

pub fn run() -> u64 {
    let mut limit = [0u64; 2];
    syscall6(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, 0, limit.as_mut_ptr() as u64, 0, 0);
    println!("hard limit past 4096: {}", limit[1] >= 4096);
    let set = |cur: u64, max: u64| {
        let new = [cur, max];
        syscall6(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, new.as_ptr() as u64, 0, 0, 0)
    };
    println!("both raised past the hard: {}", set(limit[1] + 1, limit[1] + 1));
    set(64, limit[1]);
    let file = guest::open(c"data/nofile", O_WRONLY | O_CREAT | O_TRUNC) as u64;
    guest::write(file, b"hello");
    guest::close(file);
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
    // With exactly two slots left, a bad output address must leave both free.
    guest::close(62);
    guest::close(63);
    let pipe = syscall3(__NR_pipe2, 0, 0, 0);
    let pair = guest::syscall4(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, 0);
    println!("bad outputs: {pipe}, {pair}, next fd: {}", syscall3(__NR_dup, 0, 0, 0));
    // One fd free: a pipe is EMFILE, and leaves the free one free.
    let mut fds = [0u32; 2];
    let pipe = syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, 0, 0);
    println!("a pipe at one fd free: {pipe}, then a dup: {}", syscall3(__NR_dup, 0, 0, 0));
    // None free: an open changes nothing, as it has no fd.
    let flags = O_WRONLY | O_CREAT | O_TRUNC;
    let truncate = guest::open(c"data/nofile", flags);
    let create = guest::open(c"data/nofile-new", flags);
    println!("an open to truncate: {truncate}, to create: {create}");
    let size = guest::stat(c"data/nofile", 0).map(|st| st.st_size);
    let new = guest::stat(c"data/nofile-new", 0).err();
    println!("the file after: {size:?}, the new name: {new:?}");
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
