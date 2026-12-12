//! A signal sent to the process while every thread blocks it waits for
//! whichever thread lets it in first, as Linux's shared queue does: the
//! dedicated-signal-thread pattern, where all threads block and one takes
//! the signals, the others exiting or exec'ing. Ours is pending on the
//! first thread (`Thread::shared`), so it must move: past a thread's exit
//! to one that doesn't block it, and through an exec to the thread that
//! goes on. (One that unblocks it by rt_sigprocmask doesn't take it yet:
//! a known gap.)

#![no_std]
#![no_main]

use core::ptr::null;
use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut STACK2: [u64; 2048] = [0; 2048];
static mut GOT: u32 = 0;
static NEVER: u32 = 0;

const USR1: u64 = 1 << (SIGUSR1 - 1);

extern "C" fn on_usr1(_: i32) {
    unsafe { GOT = 1 };
}

fn mask(how: u32, set: u64) {
    syscall4(__NR_rt_sigprocmask, how as u64, &raw const set as u64, 0, 8);
}

fn got() -> u32 {
    unsafe { (&raw const GOT).read_volatile() }
}

/// SIGUSR1 sent to this process, which blocks it everywhere, so it waits
/// on its first thread.
fn send_blocked() {
    guest::sigaction(SIGUSR1, on_usr1 as *const () as u64, 0);
    mask(SIG_BLOCK, USR1);
    let pid = syscall3(__NR_getpid, 0, 0, 0) as u64;
    syscall3(__NR_kill, pid, SIGUSR1 as u64, 0);
}

fn wait_forever() {
    loop {
        guest::futex(&raw const NEVER, FUTEX_WAIT, 0, 0);
    }
}

extern "C" fn suspends() {
    let none = 0u64;
    syscall3(__NR_rt_sigsuspend, &raw const none as u64, 8, 0);
    println!("the first thread exits, another waits for it: handled {}", got());
    syscall3(__NR_exit_group, 0, 0, 0);
}

extern "C" fn waits() {
    wait_forever();
}

extern "C" fn execs() {
    let argv = [c"/proc/self/exe".as_ptr(), c"after".as_ptr(), null()];
    let envp = [null::<u8>()];
    let exe = argv[0] as u64;
    syscall3(__NR_execve, exe, argv.as_ptr() as u64, envp.as_ptr() as u64);
}

fn main() -> u64 {
    if guest::args().nth(1).is_some() {
        let ts = [0u64; 2];
        let set = USR1;
        let r = syscall4(__NR_rt_sigtimedwait, &raw const set as u64, 0, ts.as_ptr() as u64, 8);
        println!("another thread execs: still pending, {r}");
        return 0;
    }
    if guest::fork() == 0 {
        send_blocked();
        guest::thread(&raw mut STACK, waits);
        guest::thread(&raw mut STACK2, suspends);
        // Long enough for the second to wait in rt_sigsuspend (on one
        // vCPU both run to their waits as this one sleeps); a miss hangs.
        let ts = [0u64, 10_000_000];
        syscall3(__NR_nanosleep, ts.as_ptr() as u64, 0, 0);
        syscall3(__NR_exit, 0, 0, 0);
    }
    guest::wait(-1);
    if guest::fork() == 0 {
        send_blocked();
        guest::thread(&raw mut STACK, execs);
        wait_forever();
    }
    guest::wait(-1);
    0
}
