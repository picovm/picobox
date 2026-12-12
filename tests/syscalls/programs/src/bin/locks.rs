//! fcntl's record locks between processes, as wineserver uses them: a
//! server holds a write lock on its lock file; `wineserver -k` asks
//! F_GETLK who holds it and signals that pid, and a second server's
//! F_SETLK fails, so it doesn't start beside the first. A lock is the
//! holder's until it unlocks, closes the file, or exits; F_SETLKW waits
//! for that.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

/// struct flock: l_type and l_whence (i16), l_start and l_len (i64), l_pid
/// (i32), padded to 32 bytes.
fn flock(l_type: u32, start: i64, len: i64) -> [u8; 32] {
    let mut lock = [0u8; 32];
    lock[..2].copy_from_slice(&(l_type as i16).to_le_bytes());
    lock[2..4].copy_from_slice(&(SEEK_SET as i16).to_le_bytes());
    lock[8..16].copy_from_slice(&start.to_le_bytes());
    lock[16..24].copy_from_slice(&len.to_le_bytes());
    lock
}

fn lock(fd: u64, cmd: u32, l_type: u32, start: i64, len: i64) -> i64 {
    let mut lock = flock(l_type, start, len);
    syscall3(__NR_fcntl, fd, cmd as u64, lock.as_mut_ptr() as u64)
}

/// F_GETLK of [start, start + len) for a write lock: the type in the way
/// and its holder's pid.
fn holder(fd: u64, start: i64, len: i64) -> (u32, i32) {
    let mut lock = flock(F_WRLCK, start, len);
    syscall3(__NR_fcntl, fd, F_GETLK as u64, lock.as_mut_ptr() as u64);
    let l_type = i16::from_le_bytes([lock[0], lock[1]]) as u32;
    (l_type, i32::from_le_bytes(lock[24..28].try_into().unwrap()))
}

fn open() -> u64 {
    guest::open(c"data/hello.txt", O_RDWR) as u64
}

fn main() -> u64 {
    let me = syscall3(__NR_getpid, 0, 0, 0) as i32;
    let fd = open();
    // The server's lock, and its own F_GETLK finds nothing in its way.
    println!("server's lock: {}", lock(fd, F_SETLK, F_WRLCK, 0, 1));
    println!("its own lock in its way: {}", holder(fd, 0, 1).0 != F_UNLCK);
    if guest::fork() == 0 {
        let fd = open();
        let (l_type, pid) = holder(fd, 0, 1);
        println!("-k: write lock {}, by the server {}", l_type == F_WRLCK, pid == me);
        let second = lock(fd, F_SETLK, F_WRLCK, 0, 1);
        println!("a second server's lock: EAGAIN {}", -second == EAGAIN as i64);
        guest::exit(0);
    }
    guest::wait(-1);
    // Closed, the server's locks are gone: another process takes one, and
    // the server's F_SETLKW waits until it lets go.
    guest::close(fd);
    for release in ["unlock", "close", "exit"] {
        waits_for(release);
    }
    0
}

/// Another process takes the lock and lets it go by `release`: unlocking
/// or closing its file (and then living on until told), or exiting with
/// it open. The server's F_SETLKW returns only then.
fn waits_for(release: &str) {
    let (taken, taken_w) = guest::pipe(0);
    let (done, done_w) = guest::pipe(0);
    let child = guest::fork();
    if child == 0 {
        let fd = open();
        lock(fd, F_SETLK, F_WRLCK, 0, 1);
        guest::write(taken_w, b"x");
        let ten_ms = [0u64, 10_000_000];
        syscall3(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0);
        match release {
            "unlock" => drop(lock(fd, F_SETLK, F_UNLCK, 0, 1)),
            "close" => drop(guest::close(fd)),
            _ => guest::exit(0),
        }
        guest::read(done, &mut [0u8; 1]);
        guest::exit(0);
    }
    guest::read(taken, &mut [0u8; 1]);
    let fd = open();
    let (_, pid) = holder(fd, 0, 1);
    println!("{release}: held by the child {}", pid as i64 == child);
    println!("{release}: F_SETLKW once it lets go: {}", lock(fd, F_SETLKW, F_WRLCK, 0, 1));
    guest::close(fd);
    guest::write(done_w, b"x");
    guest::wait(child);
    for end in [taken, taken_w, done, done_w] {
        guest::close(end);
    }
}
