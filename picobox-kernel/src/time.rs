//! Virtual time: the clocks programs read, and the deadlines of waits,
//! the same every run. (`xorshift` and `GOLDEN` are here, the lowest layer
//! that uses them, for rdtsc's noise.) The scheduler advances time when
//! every thread waits (sched.rs). Two numbers make every clock, both virtual:
//! time since boot (CLOCK_MONOTONIC), and when the guest booted on the wall
//! clock; CLOCK_REALTIME is their sum. Real time comes in only through
//! responses the journal records.

use crate::{OneCpu, Result, Unchecked, uaccess};
use alloc::vec::Vec;
use core::cell::Cell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// xorshift64's next state: cheap, and looks random.
pub fn xorshift(state: &Cell<u64>) -> u64 {
    state.update(|s| s ^ (s << 13));
    state.update(|s| s ^ (s >> 7));
    state.update(|s| s ^ (s << 17));
    state.get()
}

/// 2^64 / φ: a multiply by it spreads nearby numbers over every bit
/// (Fibonacci hashing).
pub const GOLDEN: u64 = 0x9e37_79b9_7f4a_7c15;

// ## Clocks

pub const SEC: u64 = 1_000_000_000;

/// The two numbers every clock is made of, in ns, and rdtsc's noise.
#[repr(C)] // `now` first, because the host's trace reads it (picobox-runtime/src/trace.rs)
struct Clock {
    /// Time since boot. It advances `CHARGE` per syscall and rdtsc, so work
    /// takes time and loops waiting for time to pass still finish, and it
    /// jumps to the end of a sleep or timeout when every thread waits
    /// (sched.rs), so waits take no real time.
    now: Cell<u64> = Cell::new(0),
    /// When the guest booted, since 1970. At first it is the boot block's
    /// (the image's creation); then the host's time in each response that
    /// brings something from outside (a POLL's that found something ready,
    /// a RECV's of stdin or a connection), less the time since boot, moves
    /// it on, never back, so what comes from outside (certificates, signed
    /// package lists) is not from the future. Those responses are journaled,
    /// so runs stay reproducible.
    boot_time: Cell<u64> = Cell::new(0),
    /// The state of rdtsc's noise (for `xorshift`), kept apart from the
    /// random generator's, so that how often a program reads rdtsc doesn't
    /// change what getrandom gives.
    noise: Cell<u64> = Cell::new(GOLDEN),
    /// Each process's alarm, by pid, as setitimer(ITIMER_REAL) or alarm
    /// set it (`set_alarm`), and the earliest of them.
    alarms: Unchecked<Vec<(u32, u64)>> = Unchecked::new(Vec::new()),
    next_alarm: Cell<Option<u64>> = Cell::new(None),
}

static CLOCK: OneCpu<Clock> = OneCpu(Clock { .. });

pub fn clock_gettime(clock: u64, ts: u64) -> Result<u64> {
    let ns = now() + offset(clock as u32)?;
    uaccess::write_struct(ts, &[ns / SEC, ns % SEC]).map(|_| 0)
}

/// No vDSO, so glibc asks the kernel.
pub fn gettimeofday(tv: u64) -> Result<u64> {
    let us = realtime_ns() as u64 / 1000;
    uaccess::write_unless_null(tv, &[us / 1_000_000, us % 1_000_000]).map(|_| 0)
}

/// No vDSO, so glibc's time() asks the kernel too.
pub fn time(t: u64) -> Result<u64> {
    let secs = realtime_ns() as u64 / SEC;
    uaccess::write_unless_null(t, &secs)?;
    Ok(secs)
}

/// Every clock reads to the nanosecond. (asyncio fires every timer due
/// within the resolution, so a wrong resolution fires every timeout at
/// once.)
pub fn clock_getres(clock: u64, res: u64) -> Result<u64> {
    offset(clock as u32)?;
    uaccess::write_unless_null(res, &timespec { tv_sec: 0, tv_nsec: 1 }).map(|_| 0)
}

/// A response from outside came at `host_ns` (ns since 1970). If the wall
/// clock is behind it, the boot time moves on so the wall clock reads
/// `host_ns` now.
pub fn catch_up_boot_time(host_ns: u64) {
    CLOCK.boot_time.update(|boot_time| boot_time.max(host_ns.saturating_sub(now())));
}

/// Time since boot (CLOCK_MONOTONIC), without advancing it.
pub fn now() -> u64 {
    CLOCK.now.get()
}

/// Time passes to `when` (a timeout ending while every thread waits).
pub fn jump_to(when: u64) {
    CLOCK.now.update(|now| now.max(when));
}

/// What every syscall and every emulated rdtsc or rdtscp costs in time
/// since boot. A program's work takes some virtual time, counted by its
/// own calls, so it is the same on every replay. Without it, work raced
/// against a timer always wins (Firefox's headless screenshot needs a timer
/// tick to come between its calls). Work between syscalls is still free.
/// The charge is at least rdtsc's noise (under 1 µs), so rdtsc still only
/// rises.
pub const CHARGE: u64 = 10_000;

/// A syscall is done (counted once, however many times it was run again
/// while it waited: `sched::after_syscall`), or an rdtsc or rdtscp ran, so
/// time since boot advances by `CHARGE`.
pub fn advance_clock() {
    CLOCK.now.update(|now| now + CHARGE);
}

/// What rdtsc reads: virtual time plus under 1 µs of seeded noise (so it
/// still only rises). A real TSC's steps vary, and aws-lc's jitter entropy
/// (hf_xet's TLS, with no RDRAND) aborts on a timer whose steps don't.
pub fn tsc() -> u64 {
    advance_clock();
    now() + xorshift(&CLOCK.noise) % 1000
}

/// The wall clock (CLOCK_REALTIME) now, in ns since 1970 (a file's times).
pub fn realtime_ns() -> i64 {
    (now() + CLOCK.boot_time.get()) as i64
}

/// What `clock` adds to time since boot: the wall clock's offset (TAI's
/// too), or 0, also for CPU time, which isn't counted; EINVAL for an id
/// Linux lacks.
fn offset(clock: u32) -> Result<u64> {
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE | CLOCK_REALTIME_ALARM | CLOCK_TAI => {
            Ok(CLOCK.boot_time.get())
        }
        CLOCK_MONOTONIC..=CLOCK_BOOTTIME_ALARM => Ok(0),
        // A process's or thread's CPU-time clock (clock_getcpuclockid's).
        _ if (clock as i32) < 0 => Ok(0),
        _ => Err(EINVAL),
    }
}

// ## Timeouts and deadlines

/// A timespec at `addr`, in nanoseconds (`nanos`).
pub fn timespec(addr: u64) -> Result<u64> {
    let t: timespec = uaccess::read_struct(addr)?;
    if t.tv_nsec >= SEC as i64 {
        return Err(EINVAL);
    }
    nanos(t.tv_sec, t.tv_nsec)
}

/// `secs` and `ns` together in nanoseconds, capped at u64's maximum
/// (`sleep infinity` asks for i64::MAX seconds); EINVAL if either is
/// negative, as on Linux.
fn nanos(secs: i64, ns: i64) -> Result<u64> {
    if secs < 0 || ns < 0 {
        return Err(EINVAL);
    }
    Ok((secs as u64).saturating_mul(SEC).saturating_add(ns as u64))
}

/// A timeout given in ms, negative for none (poll's, epoll_wait's),
/// converted to ns.
pub fn timeout_ms(ms: u64) -> Option<u64> {
    let ms = ms as i32;
    (ms >= 0).then(|| ms as u64 * 1_000_000)
}

/// The timeout in the timespec at `addr`, or none (NULL means wait for
/// good).
pub fn timeout(addr: u64) -> Result<Option<u64>> {
    if addr == 0 {
        return Ok(None);
    }
    timespec(addr).map(Some)
}

/// select's timeval (seconds, microseconds) at `addr`, in nanoseconds, or
/// none (NULL means wait for good).
pub fn timeval(addr: u64) -> Result<Option<u64>> {
    if addr == 0 {
        return Ok(None);
    }
    timeval_ns(uaccess::read_struct(addr)?).map(Some)
}

/// `t` in nanoseconds; microseconds past a second are seconds, as on Linux.
fn timeval_ns(t: timeval) -> Result<u64> {
    nanos(t.tv_sec, t.tv_usec.saturating_mul(1000))
}

/// A deadline from here on never comes (292 years of virtual time), so a
/// wait for it has no deadline, and time never jumps there.
const NEVER: u64 = u64::MAX / 2;

/// When a wait for `ns` ends, in time since boot: `ns` from now, or, with
/// `absolute`, the time `ns` on `clock`. None if there is no `ns` or the
/// end is at or past `NEVER`. EINVAL for a clock Linux lacks.
pub fn deadline(ns: Option<u64>, absolute: bool, clock: u32) -> Result<Option<u64>> {
    let offset = offset(clock)?;
    let Some(ns) = ns else { return Ok(None) };
    let when = if absolute { ns.saturating_sub(offset) } else { now().saturating_add(ns) };
    Ok((when < NEVER).then_some(when))
}

// ## Interval timers: a process's alarm, by pid

/// setitimer(ITIMER_REAL): SIGALRM in virtual time, once (a repeating timer
/// is logged as missing). The CPU-time timers are EINVAL, because CPU time
/// isn't counted.
pub fn setitimer(pid: u32, which: u64, new: u64, old: u64) -> Result<u64> {
    if which != ITIMER_REAL as u64 {
        return Err(EINVAL);
    }
    // struct itimerval: the interval, then the value, as timevals. As on
    // Linux, the new one is read and checked first and the old written
    // last: they may be one buffer, or either unusable.
    let new = if new == 0 {
        None
    } else {
        let t: itimerval = uaccess::read_struct(new)?;
        Some((timeval_ns(t.it_interval)?, timeval_ns(t.it_value)?))
    };
    let left = alarm_left(pid);
    if let Some((interval, value)) = new {
        if interval != 0 {
            missing!("setitimer's interval (fires once)");
        }
        set_alarm(pid, value);
    }
    uaccess::write_unless_null(old, &[0, 0, left / SEC, left % SEC / 1000]).map(|_| 0)
}

/// alarm: returns the seconds left on the previous timer, rounded up.
pub fn alarm(pid: u32, secs: u64) -> u64 {
    let left = alarm_left(pid);
    set_alarm(pid, secs as u32 as u64 * SEC);
    left.div_ceil(SEC)
}

/// Set process `pid`'s alarm to `value` from now (0 means none), and find
/// the earliest alarm again. A fork's child has none, exec keeps it, and an
/// exit clears it.
pub fn set_alarm(pid: u32, value: u64) {
    // An alarm past `deadline`'s NEVER is none, because a wait that jumped
    // the clock to it would run time off its end.
    let when = deadline((value != 0).then_some(value), false, CLOCK_MONOTONIC).unwrap();
    let alarms = CLOCK.alarms.get();
    alarms.retain(|&(of, _)| of != pid);
    alarms.extend(when.map(|when| (pid, when)));
    CLOCK.next_alarm.set(alarms.iter().map(|&(_, when)| when).min());
}

/// Take the alarm of a process whose alarm is due and return its pid, in
/// the order the alarms were set; none once no alarm is due.
pub fn take_due() -> Option<u32> {
    if next_alarm()? > now() {
        return None;
    }
    let &(pid, _) = CLOCK.alarms.get().iter().find(|&&(_, when)| when <= now())?;
    set_alarm(pid, 0); // clears the one alarm `pid` has
    Some(pid)
}

/// The earliest alarm of any process, which is the exit path's one load.
#[inline(always)]
pub fn next_alarm() -> Option<u64> {
    CLOCK.next_alarm.get()
}

/// What is left of process `pid`'s alarm.
fn alarm_left(pid: u32) -> u64 {
    let alarm = CLOCK.alarms.get().iter().find(|&&(of, _)| of == pid);
    alarm.map_or(0, |&(_, when)| when.saturating_sub(now()))
}
