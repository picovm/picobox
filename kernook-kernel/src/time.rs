//! Virtual time (the clocks programs read, and the deadlines of waits),
//! and randomness: both the same every run. Two numbers make every clock,
//! and both are virtual: time since boot (CLOCK_MONOTONIC), and when the
//! guest booted on the wall clock; CLOCK_REALTIME is their sum. Real time
//! comes in only through responses the journal records.

use crate::{Global, Result, mm};
use linux_raw_sys::errno::EINVAL;
use linux_raw_sys::general::*;

pub const SEC: u64 = 1_000_000_000;

// ## Clocks

/// The two numbers every clock is made of, in ns.
#[repr(C)] // `monotonic` first: the host's trace reads it (kernook-cli/src/profile.rs)
struct Clock {
    /// Time since boot: it advances 1 µs per read, so loops waiting for
    /// time to pass still finish, and jumps to the end of a sleep or
    /// timeout when every thread waits (sched.rs): waits take no real time.
    monotonic: u64,
    /// When the guest booted, since 1970: at first the boot block's (the
    /// image's creation), then moved on, never back, by the host's time in
    /// each response that brings something from outside (a WAIT's, a
    /// RECV's of stdin or a connection; less time since boot), so that
    /// what comes from outside (certificates, signed package lists) is not
    /// from the future. Only those responses bring real time in, and they
    /// are journaled: runs stay reproducible.
    boot_time: u64,
}

static CLOCK: Global<Clock> = Global::new(Clock { monotonic: 0, boot_time: 0 });

pub fn init(boot_time: u64, seed: u32) {
    CLOCK.get().boot_time = boot_time;
    // A multiply by the golden ratio spreads nearby seeds over every bit;
    // no u32 makes the state 0, where xorshift would stay.
    RANDOM.get().state ^= (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
}

pub fn clock_gettime(clock: u64, ts: u64) -> Result<u64> {
    let ns = read_clock() + offset(clock as u32);
    mm::write_struct(ts, &[ns / SEC, ns % SEC])?;
    Ok(0)
}

/// No vDSO, so glibc asks the kernel.
pub fn gettimeofday(tv: u64) -> Result<u64> {
    let us = realtime_ns() as u64 / 1000;
    mm::write_unless_null(tv, &[us / 1_000_000, us % 1_000_000])?;
    Ok(0)
}

/// No vDSO, so glibc's time() asks the kernel too.
pub fn time(t: u64) -> Result<u64> {
    let secs = realtime_ns() as u64 / SEC;
    mm::write_unless_null(t, &secs)?;
    Ok(secs)
}

/// Every clock reads to the nanosecond. (asyncio fires every timer due
/// within the resolution: a wrong one fires every timeout at once.)
pub fn clock_getres(res: u64) -> Result<u64> {
    mm::write_unless_null(res, &timespec { tv_sec: 0, tv_nsec: 1 })?;
    Ok(0)
}

/// A response from outside came at `host_ns` (ns since 1970): the boot
/// time moves on so that the wall clock reads it now, if behind.
pub fn catch_up_boot_time(host_ns: u64) {
    let Clock { monotonic, boot_time } = CLOCK.get();
    *boot_time = (*boot_time).max(host_ns.saturating_sub(*monotonic));
}

/// Time since boot now, without advancing it.
pub fn monotonic() -> u64 {
    CLOCK.get().monotonic
}

/// Time passes to `when` (a timeout ending while every thread waits).
pub fn jump_to(when: u64) {
    let now = &mut CLOCK.get().monotonic;
    *now = (*now).max(when);
}

/// A clock read: time since boot, advanced by the read's 1 µs first.
pub fn read_clock() -> u64 {
    CLOCK.get().monotonic += 1000;
    CLOCK.get().monotonic
}

/// What rdtsc reads: virtual time plus under 1 µs of seeded noise (so it
/// still only rises). A real TSC's steps vary, and aws-lc's jitter entropy
/// (hf_xet's TLS, with no RDRAND) aborts on a timer whose steps don't.
pub fn tsc() -> u64 {
    read_clock() + xorshift(&mut RANDOM.get().noise) % 1000
}

/// The wall clock (CLOCK_REALTIME) now, in ns since 1970 (a file's times).
pub fn realtime_ns() -> i64 {
    (read_clock() + CLOCK.get().boot_time) as i64
}

/// What `clock` adds to time since boot: the wall clock's offset, or 0.
fn offset(clock: u32) -> u64 {
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => CLOCK.get().boot_time,
        _ => 0,
    }
}

// ## Timeouts and deadlines

/// A timespec at `addr`, in nanoseconds (`nanos`).
pub fn timespec(addr: u64) -> Result<u64> {
    let t: timespec = mm::read_struct(addr)?;
    if t.tv_nsec >= SEC as i64 {
        return Err(EINVAL);
    }
    nanos(t.tv_sec, t.tv_nsec)
}

/// `secs` and `ns` in nanoseconds, at most u64's (`sleep infinity` asks
/// for i64::MAX seconds); EINVAL if either is negative, as on Linux.
fn nanos(secs: i64, ns: i64) -> Result<u64> {
    if secs < 0 || ns < 0 {
        return Err(EINVAL);
    }
    Ok((secs as u64).saturating_mul(SEC).saturating_add(ns as u64))
}

/// A timeout in ms, negative for none (poll's, epoll_wait's), in ns.
pub fn timeout_ms(ms: u64) -> Option<u64> {
    let ms = ms as i32;
    (ms >= 0).then(|| ms as u64 * 1_000_000)
}

/// A timeout's timespec at `addr`, or none (NULL: wait for good).
pub fn timeout(addr: u64) -> Result<Option<u64>> {
    (addr != 0).then(|| timespec(addr)).transpose()
}

/// select's timeval (seconds, microseconds) at `addr`, in nanoseconds, or
/// none (NULL: wait for good).
pub fn timeval(addr: u64) -> Result<Option<u64>> {
    // Microseconds past a second are seconds, as on Linux.
    let ns = |t: timeval| nanos(t.tv_sec, t.tv_usec.saturating_mul(1000));
    (addr != 0).then(|| mm::read_struct(addr).and_then(ns)).transpose()
}

/// A deadline from here on never comes (292 years of virtual time): a
/// wait for it has none, so time never jumps there.
const NEVER: u64 = u64::MAX / 2;

/// When a wait for `ns` ends, in time since boot: `ns` from now, or with
/// `absolute` the time `ns` on `clock` (the wall clock, or else time since
/// boot); none if there is no `ns` (no limit) or it is `NEVER`.
pub fn deadline(ns: Option<u64>, absolute: bool, clock: u32) -> Option<u64> {
    let when =
        if absolute { ns?.saturating_sub(offset(clock)) } else { monotonic().saturating_add(ns?) };
    (when < NEVER).then_some(when)
}

// ## Randomness

/// The two generators' states (xorshift's).
struct Random {
    /// rdtsc's noise's own, so that how often a program reads rdtsc
    /// doesn't change what getrandom gives.
    noise: u64,
    /// `random`'s.
    state: u64,
}

static RANDOM: Global<Random> =
    Global::new(Random { noise: 0x9e37_79b9_7f4a_7c15, state: 0x2545_f491_4f6c_dd1d });

pub fn getrandom(buf: u64, len: u64, flags: u64) -> Result<u64> {
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) as u64 != 0 {
        return Err(EINVAL);
    }
    random(mm::bytes_mut(buf, len as usize)?);
    Ok(len)
}

/// The same bytes every run of one seed (`init`), for getrandom,
/// /dev/urandom, and AT_RANDOM. A page at a time: a program's buffer that
/// runs into a gap stops there, its fault absorbed, not after a length the
/// program may make huge.
pub fn random(out: &mut [u8]) {
    for page in out.chunks_mut(crate::frame::PAGE as usize).take_while(|_| !mm::absorbed()) {
        for b in page {
            *b = xorshift(&mut RANDOM.get().state) as u8;
        }
    }
}

/// xorshift64's next state: cheap, and looks random.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}
