//! Virtual time: the clocks programs read, and the deadlines of waits.

use crate::{Global, Result, user_bytes, write_u64s};
use linux_raw_sys::general::*;

/// Virtual time since boot: it advances 1 µs per read, so loops waiting
/// for time to pass still finish, and jumps to the end of a sleep or
/// timeout when every thread waits (proc.rs): waits take no real time.
static NOW_NS: Global<u64> = Global::new(0);
/// The wall clock less time since boot: at first the boot block's time
/// (the image's creation), then moved on, never back, by the host's time
/// in each network answer, so that what comes from outside (certificates,
/// signed package lists) is not from the future. Only the network brings
/// real time in, and its answers are journaled: runs stay reproducible.
static WALL_NS: Global<u64> = Global::new(0);

pub fn init(wall: u64) {
    *WALL_NS.get() = wall;
}

/// A network answer came at `host` (ns since 1970).
pub fn sync(host: u64) {
    let wall = WALL_NS.get();
    *wall = (*wall).max(host.saturating_sub(now()));
}

/// Virtual time since boot now, without advancing it.
pub fn now() -> u64 {
    *NOW_NS.get()
}

/// Time passes to `when` (a timeout ending while every thread waits).
pub fn jump_to(when: u64) {
    let now = NOW_NS.get();
    *now = (*now).max(when);
}

fn now_ns() -> u64 {
    *NOW_NS.get() += 1000;
    *NOW_NS.get()
}

/// The wall clock now, in ns since 1970 (a file's times).
pub fn wall_ns() -> i64 {
    (now_ns() + *WALL_NS.get()) as i64
}

pub fn uptime_ns() -> u64 {
    now_ns()
}

/// A timespec at `addr`, in nanoseconds.
pub fn timespec(addr: u64) -> u64 {
    let [secs, ns] = pair(addr);
    secs * 1_000_000_000 + ns
}

/// A timeval (seconds, microseconds) at `addr`, in nanoseconds.
pub fn timeval(addr: u64) -> u64 {
    let [secs, us] = pair(addr);
    secs * 1_000_000_000 + us * 1000
}

fn pair(addr: u64) -> [u64; 2] {
    let t = user_bytes(addr, 16);
    [&t[..8], &t[8..]].map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

/// When a wait for `ns` ends, in time since boot: `ns` from now, or with
/// `absolute` the time `ns` on `clock` (the wall clock, or else time since
/// boot).
pub fn deadline(ns: u64, absolute: bool, clock: u32) -> u64 {
    match absolute {
        true => ns.saturating_sub(offset(clock)),
        false => now() + ns,
    }
}

/// What `clock` adds to time since boot: the wall clock's offset, or 0.
fn offset(clock: u32) -> u64 {
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => *WALL_NS.get(),
        _ => 0,
    }
}

pub fn clock_gettime(clock: u64, ts: u64) -> Result<u64> {
    let ns = now_ns() + offset(clock as u32);
    write_u64s(ts, &[ns / 1_000_000_000, ns % 1_000_000_000]);
    Ok(0)
}

/// No vDSO, so glibc asks the kernel.
pub fn gettimeofday(tv: u64) -> Result<u64> {
    let us = (now_ns() + *WALL_NS.get()) / 1000;
    write_u64s(tv, &[us / 1_000_000, us % 1_000_000]);
    Ok(0)
}

/// No vDSO, so glibc's time() asks the kernel too.
pub fn time(t: u64) -> Result<u64> {
    let secs = (now_ns() + *WALL_NS.get()) / 1_000_000_000;
    write_u64s(t, &[secs]);
    Ok(secs)
}
