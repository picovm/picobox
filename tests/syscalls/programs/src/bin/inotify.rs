//! An inotify fd, as Gradle's file watching uses it: inotify_init1 with
//! IN_NONBLOCK and IN_CLOEXEC, watches on two directories (descriptors
//! from 1), nothing to read while nothing changes (EAGAIN; not ready
//! to poll or epoll), a watch on another fd refused, a watch
//! removed and one never given refused, then closed; and
//! inotify_init's, which blocks. No file changes, so no event comes.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

fn add_watch(fd: u64, path: &core::ffi::CStr) -> i64 {
    syscall3(__NR_inotify_add_watch, fd, path.as_ptr() as u64, (IN_CREATE | IN_DELETE) as u64)
}

fn main() -> u64 {
    let fd = syscall3(__NR_inotify_init1, (IN_NONBLOCK | IN_CLOEXEC) as u64, 0, 0) as u64;
    let fl = syscall3(__NR_fcntl, fd, F_GETFL as u64, 0) as u32;
    let fdfl = syscall3(__NR_fcntl, fd, F_GETFD as u64, 0);
    println!("init1: nonblock {}, cloexec {}", fl & O_NONBLOCK != 0, fdfl == FD_CLOEXEC as i64);
    println!("watches: {} {}", add_watch(fd, c"data"), add_watch(fd, c"data/sub"));
    let mut buf = [0u8; 4096];
    println!("read: {}", -guest::read(fd, &mut buf) == EAGAIN as i64);
    let mut pfd = pollfd { fd: fd as i32, events: POLLIN as i16, revents: 0 };
    let n = syscall3(__NR_poll, &raw mut pfd as u64, 1, 0);
    println!("poll: {n} {:#x}", pfd.revents);
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let mut event = [0u8; 12]; // a packed struct epoll_event
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    let added = syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, fd, event.as_ptr() as u64);
    let n = syscall6(__NR_epoll_pwait, ep, event.as_mut_ptr() as u64, 1, 0, 0, 8);
    println!("epoll: added {added}, ready {n}");
    println!("a watch on stdout: {}", -add_watch(1, c"data") == EINVAL as i64);
    let removed = syscall3(__NR_inotify_rm_watch, fd, 1, 0);
    let never = syscall3(__NR_inotify_rm_watch, fd, 99, 0);
    println!("rm_watch: {removed}, never given: {}", -never == EINVAL as i64);
    println!("close: {}", guest::close(fd));
    let fd = syscall3(__NR_inotify_init, 0, 0, 0) as u64;
    let fl = syscall3(__NR_fcntl, fd, F_GETFL as u64, 0) as u32;
    println!("init: nonblock {}, watch {}", fl & O_NONBLOCK != 0, add_watch(fd, c"data"));
    0
}
