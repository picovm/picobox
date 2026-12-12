//! An inotify fd, as Gradle's file watching uses it: inotify_init1 with
//! IN_NONBLOCK and IN_CLOEXEC, a watch asked for, nothing to read (not
//! ready to poll or epoll), a watch's removal asked, then closed; and
//! inotify_init's, which blocks. Natively the watch is taken; in the VM
//! it is refused as if out of watches, so callers fall back to polling.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

fn main() -> u64 {
    let fd = syscall3(__NR_inotify_init1, (IN_NONBLOCK | IN_CLOEXEC) as u64, 0, 0) as u64;
    let fl = syscall3(__NR_fcntl, fd, F_GETFL as u64, 0) as u32;
    let fdfl = syscall3(__NR_fcntl, fd, F_GETFD as u64, 0);
    println!("init1: nonblock {}, cloexec {}", fl & O_NONBLOCK != 0, fdfl == FD_CLOEXEC as i64);
    let mask = (IN_CREATE | IN_DELETE) as u64;
    println!("watch: {}", syscall3(__NR_inotify_add_watch, fd, c"data".as_ptr() as u64, mask));
    let mut buf = [0u8; 4096];
    println!("read: {}", guest::read(fd, &mut buf));
    let mut pfd = pollfd { fd: fd as i32, events: POLLIN as i16, revents: 0 };
    let n = syscall3(__NR_poll, &raw mut pfd as u64, 1, 0);
    println!("poll: {n} {:#x}", pfd.revents);
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let mut event = [0u8; 12]; // a packed struct epoll_event
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    let added = syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, fd, event.as_ptr() as u64);
    let n = syscall6(__NR_epoll_pwait, ep, event.as_mut_ptr() as u64, 1, 0, 0, 8);
    println!("epoll: added {added}, ready {n}");
    println!("rm_watch: {}", syscall3(__NR_inotify_rm_watch, fd, 1, 0));
    println!("close: {}", guest::close(fd));
    let fd = syscall3(__NR_inotify_init, 0, 0, 0) as u64;
    let fl = syscall3(__NR_fcntl, fd, F_GETFL as u64, 0) as u32;
    println!("init: nonblock {}", fl & O_NONBLOCK != 0);
    0
}
