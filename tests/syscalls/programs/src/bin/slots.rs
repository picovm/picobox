//! A thread's slot (`Tasks.threads`) is a new thread's only once nothing
//! refers to it. A thread ended while parked on a futex, by its process's
//! exit_group or by SIGKILL, leaves the futex's waiters: a new thread in
//! its slot that waits there later wakes after one that waited before it.
//! A thread ended while in the run queue (by an exec) keeps its slot until
//! the scheduler passes it over: two new threads that yield to each other
//! take turns. Checked in the VM only, where the order is the run's.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{futex, println, syscall3};

guest::entry!(main);

const ROUNDS: usize = 2;
static mut STACKS: [[u64; 2048]; 4 * ROUNDS + 2] = [[0; 2048]; 4 * ROUNDS + 2];
/// The shared futex word (a MAP_SHARED page, so its key is the page's).
static mut WORD: *const u32 = core::ptr::null();
static mut EARLY_WOKE: u32 = 0;
static mut LATE_WOKE: u32 = 0;
/// The turns the two yielders took, as letters.
static mut TURNS: [u8; 4] = [0; 4];
static mut TURN: usize = 0;
static mut DONE: u32 = 0;

fn stack(i: usize) -> *mut [u64; 2048] {
    unsafe { (&raw mut STACKS).cast::<[u64; 2048]>().add(i) }
}

fn sleep_ms(ms: u64) {
    let ts = [ms / 1000, ms % 1000 * 1_000_000];
    syscall3(__NR_nanosleep, ts.as_ptr() as u64, 0, 0);
}

fn word() -> *const u32 {
    unsafe { WORD }
}

extern "C" fn waiter() {
    futex(word(), FUTEX_WAIT, 0, 0);
}

/// Holds a slot through a round, then ends.
extern "C" fn filler() {
    sleep_ms(30);
}

extern "C" fn early() {
    futex(word(), FUTEX_WAIT, 0, 0);
    unsafe { (&raw mut EARLY_WOKE).write_volatile(1) };
}

extern "C" fn late() {
    sleep_ms(1);
    futex(word(), FUTEX_WAIT, 0, 0);
    unsafe { (&raw mut LATE_WOKE).write_volatile(1) };
}

fn yielder(letter: u8) {
    for _ in 0..2 {
        unsafe {
            TURNS[TURN] = letter;
            TURN += 1;
        }
        syscall3(__NR_sched_yield, 0, 0, 0);
    }
    unsafe { (&raw mut DONE).write_volatile((&raw const DONE).read_volatile() + 1) };
}

extern "C" fn first() {
    yielder(b'a');
}

extern "C" fn second() {
    yielder(b'b');
}

/// A child whose second thread waits on the word is ended (by its
/// exit_group, or SIGKILL); then a filler takes the child's first slot,
/// `late` the waiter's, and `early` waits first: one wake must be early's.
fn round(r: usize, kill: bool) {
    let child = guest::fork();
    if child == 0 {
        guest::thread(stack(4 * r), waiter);
        sleep_ms(10); // it waits
        if kill {
            sleep_ms(1_000_000);
        }
        syscall3(__NR_exit_group, 0, 0, 0);
    }
    if kill {
        sleep_ms(20);
        syscall3(__NR_kill, child as u64, SIGKILL as u64, 0);
    }
    guest::wait(child);
    unsafe {
        (&raw mut EARLY_WOKE).write_volatile(0);
        (&raw mut LATE_WOKE).write_volatile(0);
    }
    guest::thread(stack(4 * r + 1), filler);
    guest::thread(stack(4 * r + 2), late);
    guest::thread(stack(4 * r + 3), early);
    sleep_ms(10);
    let woken = futex(word(), FUTEX_WAKE, 1, 0);
    sleep_ms(10);
    let after_one = unsafe { ((&raw const EARLY_WOKE).read_volatile(), LATE_WOKE) };
    futex(word(), FUTEX_WAKE, 1, 0);
    sleep_ms(10);
    let how = if kill { "SIGKILL" } else { "exit_group" };
    println!("a waiter ended by {how}: woke {woken}, (early, late) {after_one:?}");
}

fn main() -> u64 {
    if guest::args().count() > 1 {
        // A thread queued before the exec ended; its slot isn't taken
        // until the queue passes it.
        guest::thread(stack(4 * ROUNDS), first);
        guest::thread(stack(4 * ROUNDS + 1), second);
        while unsafe { (&raw const DONE).read_volatile() } < 2 {
            syscall3(__NR_sched_yield, 0, 0, 0);
        }
        let turns = unsafe { TURNS };
        println!("after a queued thread's exec: turns {:?}", core::str::from_utf8(&turns));
        return 0;
    }
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS);
    let page = guest::syscall6(__NR_mmap, 0, 4096, prot as u64, flags as u64, u64::MAX, 0);
    unsafe { WORD = page as *const u32 };
    round(0, false);
    round(1, true);
    sleep_ms(50); // the fillers end, so the next thread's slot is the first
    // A thread made and not yet run is in the run queue when exec ends it.
    guest::thread(stack(0), filler);
    let me = c"/proc/self/exe";
    let argv = [me.as_ptr(), me.as_ptr(), core::ptr::null()];
    let envp = [core::ptr::null::<u8>()];
    syscall3(__NR_execve, me.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
    1
}
