//! Virtual time: the clocks programs read, and the deadlines of waits,
//! the same every run (randomness is pseudo.rs's, on `xorshift` and
//! `GOLDEN` here: the lowest layer that uses them, for rdtsc's noise). The scheduler advances
//! it when every thread waits (sched.rs). Two numbers make every clock,
//! and both are virtual: time since boot (CLOCK_MONOTONIC), and when the
//! guest booted on the wall clock; CLOCK_REALTIME is their sum. Real time
//! comes in only through responses the journal records.
//!
//! Sections, in order: clocks; timeouts and deadlines.

use crate::{Global, Result, user};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::{CLOCK as CLOCK_AT, KERNEL_VIRT};

/// xorshift64's next state: cheap, and looks random.
pub fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// 2^64 / φ: a multiply by it spreads nearby numbers over every bit
/// (Fibonacci hashing).
pub const GOLDEN: u64 = 0x9e37_79b9_7f4a_7c15;

// ## Clocks

pub const SEC: u64 = 1_000_000_000;

/// Time since boot, in ns, the first of the two numbers every clock is
/// made of: it advances `CHARGE` per syscall and rdtsc, so work takes
/// time and loops waiting for time to pass still finish, and jumps to the
/// end of a sleep or timeout when every thread waits (sched.rs): waits
/// take no real time. Its word is abi's `CLOCK`, which the host
/// reads (a trace's lines, the watchdog: one that hasn't moved is a
/// program running on without a syscall): at a fixed address in the
/// kernel's own mapping, so a charge is one instruction, as a static's.
fn clock() -> &'static mut u64 {
    // SAFETY: RAM, at KERNEL_VIRT as at the direct map, the kernel's
    // alone to write (abi's layout). One CPU: no other reference at once.
    unsafe { &mut *((KERNEL_VIRT + CLOCK_AT) as *mut u64) }
}

/// The other number every clock is made of, in ns, and rdtsc's noise.
struct Clock {
    /// When the guest booted, since 1970: at first the boot block's (the
    /// image's creation), then moved on, never back, by the host's time in
    /// each response that brings something from outside (a POLL's that
    /// found something ready, a RECV's of stdin or a connection; less
    /// time since boot), so that what comes from outside (certificates,
    /// signed package lists) is not from the future. Only those responses
    /// bring real time in, and they are journaled: runs stay reproducible.
    boot_time: u64 = 0,
    /// rdtsc's noise's state (`xorshift`'s), apart from the
    /// random generator's, so that how often a program reads rdtsc doesn't
    /// change what getrandom gives.
    noise: u64 = GOLDEN,
}

static CLOCK: Global<Clock> = Global::new(Clock { .. });

pub fn init_clock(boot_time: u64) {
    CLOCK.get().boot_time = boot_time;
}

pub fn clock_gettime(clock: u64, ts: u64) -> Result<u64> {
    let ns = monotonic() + offset(clock as u32);
    user::write_struct(ts, &[ns / SEC, ns % SEC])?;
    Ok(0)
}

/// No vDSO, so glibc asks the kernel.
pub fn gettimeofday(tv: u64) -> Result<u64> {
    let us = realtime_ns() as u64 / 1000;
    user::write_unless_null(tv, &[us / 1_000_000, us % 1_000_000])?;
    Ok(0)
}

/// No vDSO, so glibc's time() asks the kernel too.
pub fn time(t: u64) -> Result<u64> {
    let secs = realtime_ns() as u64 / SEC;
    user::write_unless_null(t, &secs)?;
    Ok(secs)
}

/// Every clock reads to the nanosecond. (asyncio fires every timer due
/// within the resolution: a wrong one fires every timeout at once.)
pub fn clock_getres(res: u64) -> Result<u64> {
    user::write_unless_null(res, &timespec { tv_sec: 0, tv_nsec: 1 })?;
    Ok(0)
}

/// A response from outside came at `host_ns` (ns since 1970): the boot
/// time moves on so that the wall clock reads it now, if behind.
pub fn catch_up_boot_time(host_ns: u64) {
    let boot_time = &mut CLOCK.get().boot_time;
    *boot_time = (*boot_time).max(host_ns.saturating_sub(monotonic()));
}

/// Time since boot now, without advancing it.
pub fn monotonic() -> u64 {
    *clock()
}

/// Time passes to `when` (a timeout ending while every thread waits).
pub fn jump_to(when: u64) {
    let now = clock();
    *now = (*now).max(when);
}

/// What every syscall and every emulated rdtsc or rdtscp costs in time
/// since boot: a program's work takes some virtual time, counted by its own
/// calls, so it is the same on every replay. Without it, work raced against
/// a timer always won: Firefox's headless screenshot asked the page's size
/// before the parent's size update arrived on a timer tick, and failed (10
/// µs lets it arrive; 1 µs did not). Work between syscalls (pure compute)
/// is still free; a clock of retired branches is the later option
/// for it. At least rdtsc's noise (under 1 µs), so rdtsc still only rises.
pub const CHARGE: u64 = 10_000;

/// A syscall, rdtsc or rdtscp: time since boot advances by `CHARGE`.
pub fn charge() {
    *clock() += CHARGE;
}

/// What rdtsc reads: virtual time plus under 1 µs of seeded noise (so it
/// still only rises). A real TSC's steps vary, and aws-lc's jitter entropy
/// (hf_xet's TLS, with no RDRAND) aborts on a timer whose steps don't.
pub fn tsc() -> u64 {
    charge();
    monotonic() + xorshift(&mut CLOCK.get().noise) % 1000
}

/// The wall clock (CLOCK_REALTIME) now, in ns since 1970 (a file's times).
pub fn realtime_ns() -> i64 {
    (monotonic() + CLOCK.get().boot_time) as i64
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
    let t: timespec = user::read_struct(addr)?;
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
    (addr != 0).then(|| user::read_struct(addr).and_then(ns)).transpose()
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
