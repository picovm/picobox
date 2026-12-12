//! A pipe's end closed by a process that lives on wakes a wait on the
//! other end: a write end waited on for nothing but an error (asyncio's
//! subprocess stdin, watched for EPOLLIN beside its self-pipe, to learn
//! the child closed it) sees POLLERR, in epoll_wait and in poll; a read
//! end sees the end, POLLHUP alone (subprocess and asyncio read their
//! children's output to it). A Unix stream whose peer shut its writing
//! polls POLLIN|POLLRDHUP, and once the peer closed POLLHUP too.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::net::{AF_UNIX, SHUT_WR, SOCK_STREAM};
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

/// The waits' timeout: the close must wake them well before it, within
/// `IN_TIME_NS`.
const TIMEOUT_MS: u64 = 5000;
const IN_TIME_NS: u64 = 1_000_000_000;

/// A child closes a pipe's read end (`child_closes_read`) or write end
/// 10 ms in, once the parent waits, and sleeps on; the parent waits on
/// the other end with `wait`: its result, and whether it ended in time.
fn closed_by_child<T>(child_closes_read: bool, wait: impl FnOnce(u64) -> T) -> (T, bool) {
    let (r, w) = guest::pipe(0);
    let (theirs, ours) = if child_closes_read { (r, w) } else { (w, r) };
    let child = guest::fork();
    if child == 0 {
        guest::close(ours);
        sleep_ms(10);
        guest::close(theirs);
        sleep_ms(60_000);
        guest::exit(0);
    }
    guest::close(theirs);
    let start = guest::monotonic();
    let got = wait(ours);
    let in_time = guest::monotonic() - start < IN_TIME_NS;
    syscall3(__NR_kill, child as u64, SIGKILL as u64, 0);
    guest::wait(child);
    guest::close(ours);
    (got, in_time)
}

fn sleep_ms(ms: u64) {
    let ts = [ms / 1000, ms % 1000 * 1_000_000];
    syscall3(__NR_nanosleep, ts.as_ptr() as u64, 0, 0);
}

/// epoll_wait on `fd` (EPOLLIN) beside a pipe that stays empty, as
/// asyncio's beside its self-pipe: how many events, and the first one's.
fn epoll(fd: u64) -> (i64, u32) {
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let (quiet, quiet_w) = guest::pipe(0);
    let mut event = [0u8; 12]; // a packed struct epoll_event
    event[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    for f in [quiet, fd] {
        syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, f, event.as_ptr() as u64);
    }
    let n = syscall6(__NR_epoll_pwait, ep, event.as_mut_ptr() as u64, 1, TIMEOUT_MS, 0, 8);
    for f in [ep, quiet, quiet_w] {
        guest::close(f);
    }
    (n, u32::from_le_bytes(event[..4].try_into().unwrap()))
}

/// poll on `fd` alone (POLLIN): its result and revents.
fn poll(fd: u64) -> (i64, i16) {
    let mut pfd = pollfd { fd: fd as i32, events: POLLIN as i16, revents: 0 };
    let n = syscall3(__NR_poll, &raw mut pfd as u64, 1, TIMEOUT_MS);
    (n, pfd.revents)
}

fn main() -> u64 {
    let ((n, events), in_time) = closed_by_child(true, epoll);
    println!("write end, epoll: {n} {}, in time {in_time}", events == EPOLLERR);
    let ((n, revents), in_time) = closed_by_child(true, poll);
    println!("write end, poll: {n} {}, in time {in_time}", revents == POLLERR as i16);
    let ((n, events), in_time) = closed_by_child(false, epoll);
    println!("read end, epoll: {n} {events:#x}, in time {in_time}");
    let ((n, revents), in_time) = closed_by_child(false, poll);
    println!("read end, poll: {n} {revents:#x}, in time {in_time}");
    let mut fds = [0u32; 2];
    syscall4(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, fds.as_mut_ptr() as u64);
    let [ours, peer] = fds.map(u64::from);
    let asked = |fd| {
        let mut pfd = pollfd { fd: fd as i32, events: (POLLIN | POLLRDHUP) as i16, revents: 0 };
        syscall3(__NR_poll, &raw mut pfd as u64, 1, 0);
        pfd.revents
    };
    syscall3(__NR_shutdown, peer, SHUT_WR as u64, 0);
    let half = asked(ours);
    guest::close(peer);
    println!("a Unix stream's peer shut, then closed: {half:#x}, then {:#x}", asked(ours));
    0
}
