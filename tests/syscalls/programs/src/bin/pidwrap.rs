//! Thread ids stay below Linux's ceiling on pid_max, 4,194,304: past it
//! they wrap to a number not in use (Trinity checks its children's pids
//! against it, and stopped as "shm corruption" when one was 4,194,307).
//! More threads than that, each joined before the next, so the ids wrap at
//! least once; none is past the ceiling, and none is the tid of a thread
//! that lives throughout, made after 400 others so that its number is
//! past where the ids wrap to. /proc/sys/kernel/pid_max says a ceiling no
//! higher (Trinity reads it).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{futex, println};

guest::entry!(main);

/// Linux's PID_MAX_LIMIT on x86-64, pid_max's largest.
const PID_MAX: i64 = 4_194_304;

static mut TID: u32 = 0;
static mut STACK: [u64; 2048] = [0; 2048];
static mut HOLDER_TID: u32 = 0;
static mut HOLDER_STACK: [u64; 2048] = [0; 2048];
/// Set when the holder may exit.
static mut DONE: u32 = 0;

extern "C" fn child() {
    guest::syscall3(__NR_exit, 0, 0, 0);
}

/// Lives until DONE is set.
extern "C" fn holder() {
    while unsafe { (&raw const DONE).read_volatile() } == 0 {
        futex(&raw const DONE, FUTEX_WAIT, 0, 0);
    }
    guest::syscall3(__NR_exit, 0, 0, 0);
}

/// A thread running `f` on `stack`, its tid in `tid` until it exits.
fn spawn(stack: *mut [u64; 2048], tid: *mut u32, f: extern "C" fn()) -> i64 {
    let flags = guest::THREAD | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
    let top = unsafe { stack.cast::<u64>().add(2048) } as u64;
    let made = unsafe { guest::spawn(flags as u64, top, tid, tid, f) };
    assert!(made > 0, "clone: {made}");
    made
}

/// pthread_join's wait: until the kernel zeroes `tid` at the thread's exit.
fn join(tid: *const u32) {
    loop {
        let t = unsafe { tid.read_volatile() };
        if t == 0 {
            return;
        }
        futex(tid, FUTEX_WAIT, t, 0);
    }
}

fn main() -> u64 {
    let fd = guest::open(c"/proc/sys/kernel/pid_max", O_RDONLY);
    let mut buf = [0u8; 16];
    let n = guest::read(fd as u64, &mut buf);
    let text = core::str::from_utf8(&buf[..n.max(0) as usize]).unwrap();
    let pid_max = text.trim_end().parse::<i64>();
    println!("pid_max at most the ceiling: {}", pid_max.is_ok_and(|max| max <= PID_MAX));
    for _ in 0..400 {
        spawn(&raw mut STACK, &raw mut TID, child);
        join(&raw const TID);
    }
    let held = spawn(&raw mut HOLDER_STACK, &raw mut HOLDER_TID, holder);
    let (mut past, mut reused, mut wrapped, mut last) = (0, 0, false, 0);
    for _ in 0..PID_MAX + 1000 {
        let tid = spawn(&raw mut STACK, &raw mut TID, child);
        join(&raw const TID);
        past += (tid >= PID_MAX) as u32;
        reused += (tid == held) as u32;
        wrapped |= tid < last;
        last = tid;
    }
    unsafe { (&raw mut DONE).write_volatile(1) };
    futex(&raw const DONE, FUTEX_WAKE, 1, 0);
    join(&raw const HOLDER_TID);
    println!("past the ceiling: {past}; the live thread's tid: {reused}; wrapped: {wrapped}");
    0
}
