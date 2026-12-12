//! Virtual time: the clocks programs read, and the deadlines of waits.

use crate::{Global, Result, user_bytes, write_u64s};
use linux_raw_sys::general::*;

/// Virtual time starts at 2026-01-01T00:00:00Z and advances 1 µs per read,
/// so loops waiting for time to pass still finish, and jumps to the end of
/// a sleep or timeout when every thread waits (proc.rs): waits take no real
/// time.
const EPOCH_NS: u64 = 1_767_225_600_000_000_000;
static NOW_NS: Global<u64> = Global::new(EPOCH_NS);

/// The virtual time now, without advancing it.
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

pub fn now_secs() -> i64 {
    (now_ns() / 1_000_000_000) as i64
}

pub fn uptime_ns() -> u64 {
    now_ns() - EPOCH_NS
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

/// When a wait for `ns` ends: `ns` from now, or with `absolute` the time
/// `ns` on `clock` (the wall clock, or else time since boot).
pub fn deadline(ns: u64, absolute: bool, clock: u32) -> u64 {
    match absolute {
        true => base(clock) + ns,
        false => now() + ns,
    }
}

/// Where `clock` counts from: every clock but the wall clock from boot.
fn base(clock: u32) -> u64 {
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => 0,
        _ => EPOCH_NS,
    }
}

pub fn clock_gettime(clock: u64, ts: u64) -> Result<u64> {
    let ns = now_ns() - base(clock as u32);
    write_u64s(ts, &[ns / 1_000_000_000, ns % 1_000_000_000]);
    Ok(0)
}

/// No vDSO, so glibc asks the kernel.
pub fn gettimeofday(tv: u64) -> Result<u64> {
    let us = now_ns() / 1000;
    write_u64s(tv, &[us / 1_000_000, us % 1_000_000]);
    Ok(0)
}

/// No vDSO, so glibc's time() asks the kernel too.
pub fn time(t: u64) -> Result<u64> {
    let secs = now_ns() / 1_000_000_000;
    write_u64s(t, &[secs]);
    Ok(secs)
}
