//! A signal sent to the process is pending on it, not on a thread, as
//! Linux's shared queue: any thread that doesn't block it may take it.
//! One sent while every thread blocks it goes to a thread that unblocks
//! it later; and one a thread was woken for but blocks again (its ppoll
//! found the pipe ready first, and its own mask came back) goes to
//! another thread that doesn't block it, ending that one's sleep. One
//! sent while a thread that doesn't block it runs (an alarm while it
//! spins on sched_yield) goes to that one, leaving another's wait be.

#![no_std]
#![no_main]

use guest::errno::EINTR;
use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut STACK2: [u64; 2048] = [0; 2048];
static NEVER: u32 = 0;
/// The tid of the thread the handler ran on.
static mut HANDLED_ON: i64 = 0;
/// What the ppoll of the second case returned, once it has.
static mut POLLED: u32 = 0;
static mut PIPE: (u64, u64) = (0, 0);
/// The third case's: set once the alarm's handler ran (the sleeper's
/// wait ends then), the sleeper's wait's result, and that it has one.
static mut WOKE: u32 = 0;
static mut SLEPT: i64 = 0;
static mut DONE: u32 = 0;

const USR1: u64 = 1 << (SIGUSR1 - 1);

extern "C" fn on_usr1(_: i32) {
    unsafe { HANDLED_ON = gettid() };
}

fn gettid() -> i64 {
    syscall3(__NR_gettid, 0, 0, 0)
}

fn mask(how: u32, set: u64) {
    syscall4(__NR_rt_sigprocmask, how as u64, &raw const set as u64, 0, 8);
}

fn kill_self() {
    let pid = syscall3(__NR_getpid, 0, 0, 0) as u64;
    syscall3(__NR_kill, pid, SIGUSR1 as u64, 0);
}

fn handled_on() -> i64 {
    unsafe { (&raw const HANDLED_ON).read_volatile() }
}

fn polled() -> u32 {
    unsafe { (&raw const POLLED).read_volatile() }
}

fn sleep_ms(ms: u64) -> i64 {
    let ts = [ms / 1000, ms % 1000 * 1_000_000];
    syscall3(__NR_nanosleep, ts.as_ptr() as u64, 0, 0)
}

fn wait_forever() -> ! {
    loop {
        guest::futex(&raw const NEVER, FUTEX_WAIT, 0, 0);
    }
}

extern "C" fn unblocks() {
    mask(SIG_UNBLOCK, USR1);
    println!("a thread that unblocks it takes it: {}", handled_on() == gettid());
    syscall3(__NR_exit_group, 0, 0, 0);
}

extern "C" fn sleeps() {
    // Whether the signal cuts this sleep short depends on when the sleep
    // began, so only who took it is printed: a handler runs at the next
    // return from a syscall, before the print below.
    sleep_ms(1000);
    while polled() == 0 {
        guest::futex(&raw const POLLED, FUTEX_WAIT, 0, 0);
    }
    let on_me = handled_on() == gettid();
    println!("ppoll found the pipe ({}); another thread took it: {on_me}", polled());
    syscall3(__NR_exit_group, 0, 0, 0);
}

/// The third case's sleeper: a wait, SIGALRM not blocked, that only the
/// spinner ends, once its handler ran (WOKE: a 10 s bound), so on Linux too
/// this thread reaches no return to the program while the alarm is
/// pending; then its result and DONE.
extern "C" fn sleeps_through() {
    let ten_s = [10u64, 0];
    let r = guest::futex(&raw const WOKE, FUTEX_WAIT, 0, ten_s.as_ptr() as u64);
    unsafe { (&raw mut SLEPT).write_volatile(r) };
    unsafe { (&raw mut DONE).write_volatile(1) };
    guest::futex(&raw const DONE, FUTEX_WAKE, 1, 0);
    wait_forever();
}

fn done() -> u32 {
    unsafe { (&raw const DONE).read_volatile() }
}

/// Once the first thread waits in ppoll: the pipe written, then, once
/// ppoll has returned and its thread blocks the signal again, the signal
/// sent, so only the sleeper can take it (under load a signal sent before
/// that went to the ppoll's thread on Linux).
extern "C" fn sends() {
    sleep_ms(10);
    guest::write(unsafe { PIPE.1 }, b"x");
    while polled() == 0 {
        guest::futex(&raw const POLLED, FUTEX_WAIT, 0, 0);
    }
    kill_self();
    wait_forever();
}

/// A bound: a wait that hangs ends the process (SIGALRM's default)
/// rather than the test. Not inherited by fork, so each child sets its
/// own; the third case's timer replaces it.
fn bound() {
    syscall3(__NR_alarm, 10, 0, 0);
}

fn main() -> u64 {
    bound();
    guest::sigaction(SIGUSR1, on_usr1 as *const () as u64, 0);
    if guest::fork() == 0 {
        bound();
        mask(SIG_BLOCK, USR1);
        kill_self();
        guest::thread(&raw mut STACK, unblocks);
        wait_forever();
    }
    guest::wait(-1);
    if guest::fork() == 0 {
        bound();
        unsafe { PIPE = guest::pipe(0) };
        guest::thread(&raw mut STACK, sleeps);
        mask(SIG_BLOCK, USR1);
        guest::thread(&raw mut STACK2, sends);
        let pollfd = [unsafe { PIPE.0 } | (POLLIN as u64) << 32];
        let open = 0u64;
        let r = syscall6(__NR_ppoll, pollfd.as_ptr() as u64, 1, 0, &raw const open as u64, 8, 0);
        unsafe { (&raw mut POLLED).write_volatile(r as u32) };
        guest::futex(&raw const POLLED, FUTEX_WAKE, 2, 0);
        wait_forever();
    }
    guest::wait(-1);
    if guest::fork() == 0 {
        guest::sigaction(SIGALRM, on_usr1 as *const () as u64, 0);
        guest::thread(&raw mut STACK, sleeps_through);
        let in_10ms = [0u64, 0, 0, 10_000];
        syscall6(__NR_setitimer, ITIMER_REAL as u64, in_10ms.as_ptr() as u64, 0, 0, 0, 0);
        while handled_on() == 0 {
            syscall3(__NR_sched_yield, 0, 0, 0);
        }
        let took = handled_on() == gettid();
        unsafe { (&raw mut WOKE).write_volatile(1) };
        guest::futex(&raw const WOKE, FUTEX_WAKE, 1, 0);
        while done() == 0 {
            guest::futex(&raw const DONE, FUTEX_WAIT, 0, 0);
        }
        let slept = unsafe { (&raw const SLEPT).read_volatile() };
        // Woken (0), or not yet waiting (EAGAIN): either way not cut short.
        let cut_short = slept == -(EINTR as i64);
        println!(
            "an alarm while this thread runs: it takes it: {took}, another's wait cut short: {cut_short}"
        );
        syscall3(__NR_exit_group, 0, 0, 0);
    }
    guest::wait(-1);
    0
}
