//! A splice whose write can't go ahead consumes nothing of its input, as
//! Linux's: into a pipe with no reader, or a Unix stream shut for writing
//! or whose peer closed, EPIPE and SIGPIPE, the source pipe still holding
//! its bytes (and a file's offset where it was); into a full non-blocking
//! pipe, EAGAIN.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering};
use guest::linux::*;
use guest::net::{AF_UNIX, SHUT_WR, SOCK_STREAM};
use guest::{println, syscall4, syscall6};

guest::entry!(main);

static SIGPIPES: AtomicU32 = AtomicU32::new(0);

extern "C" fn counted(_sig: i32) {
    SIGPIPES.fetch_add(1, Ordering::Relaxed);
}

/// Splices up to 64 bytes from `input` to `out`, then prints its result,
/// the SIGPIPEs it raised, and what a read of `input` still gives.
fn splice(what: &str, input: u64, out: u64) {
    let before = SIGPIPES.load(Ordering::Relaxed);
    let n = syscall6(__NR_splice, input, 0, out, 0, 64, 0);
    let sigpipes = SIGPIPES.load(Ordering::Relaxed) - before;
    let mut buf = [0u8; 64];
    let read = guest::read(input, &mut buf).max(0) as usize;
    let rest = core::str::from_utf8(&buf[..read]).unwrap_or("?");
    println!("{what}: {n} {sigpipes}, then {rest:?}");
}

/// A non-blocking pipe's read end, the pipe holding "kept".
fn holding() -> u64 {
    let (r, w) = guest::pipe(O_NONBLOCK);
    guest::write(w, b"kept");
    r
}

/// A connected Unix stream socket of a pair.
fn socket() -> (u64, u64) {
    let mut fds = [0u32; 2];
    syscall4(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, fds.as_mut_ptr() as u64);
    (fds[0] as u64, fds[1] as u64)
}

fn main() -> u64 {
    guest::sigaction(SIGPIPE, counted as *const () as u64, 0);
    let (reader, broken) = guest::pipe(0);
    guest::close(reader);
    let file = guest::open(c"data/hello.txt", O_RDONLY) as u64;
    splice("a file into a pipe with no reader", file, broken);
    splice("a pipe into a pipe with no reader", holding(), broken);
    let (shut, _) = socket();
    guest::syscall3(__NR_shutdown, shut, SHUT_WR as u64, 0);
    splice("a pipe into a socket shut for writing", holding(), shut);
    let (orphan, peer) = socket();
    guest::close(peer);
    splice("a pipe into a socket whose peer closed", holding(), orphan);
    let (_, full) = guest::pipe(O_NONBLOCK);
    while guest::write(full, &[0u8; 4096]) > 0 {}
    splice("a pipe into a full pipe", holding(), full);
    0
}
