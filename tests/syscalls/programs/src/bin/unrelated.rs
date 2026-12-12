//! Each wait woken by its own event, and no other: between two markers
//! (getppid), while one thread waits in epoll_wait on a Unix listener and
//! another in accept on a second one, this thread forks children that
//! exit and waits for each, starts a thread that exits, signals a child
//! paused for it, and only then connects to each listener. The test checks,
//! in the trace, that neither waiter ran in between: no exit, thread exit,
//! or signal of another process woke them.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use guest::linux::*;
use guest::net::{AF_UNIX, SOCK_STREAM};
use guest::{println, syscall3, syscall4};

guest::entry!(main);

static mut STACKS: [[u64; 2048]; 3] = [[0; 2048]; 3];
static mut LISTENERS: [u64; 2] = [0; 2];
static mut RESULTS: [i64; 2] = [0; 2];
static DONE: AtomicU32 = AtomicU32::new(0);

/// A Unix socket's address at `path`, and its length.
fn address(path: &[u8]) -> ([u8; 110], u64) {
    let mut name = [0u8; 110];
    name[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    name[2..2 + path.len()].copy_from_slice(path);
    (name, 2 + path.len() as u64 + 1)
}

fn unix() -> u64 {
    syscall4(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0, 0) as u64
}

extern "C" fn poller() {
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let event = [EPOLLIN as u64, 0];
    let listener = unsafe { LISTENERS[0] };
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, listener, event.as_ptr() as u64);
    let mut got = [0u8; 12];
    done(0, syscall4(__NR_epoll_pwait, ep, got.as_mut_ptr() as u64, 1, u64::MAX));
}

extern "C" fn acceptor() {
    let conn = syscall4(__NR_accept4, unsafe { LISTENERS[1] }, 0, 0, 0);
    done(1, (conn > 0) as i64);
}

extern "C" fn exits() {
    syscall3(__NR_exit, 0, 0, 0);
}

/// The wait's result kept; then wait for good.
fn done(i: usize, result: i64) {
    unsafe { (&raw mut RESULTS[i]).write_volatile(result) };
    DONE.fetch_add(1, SeqCst);
    let never = 0u32;
    guest::futex(&never, FUTEX_WAIT, 0, 0);
}

fn main() -> u64 {
    let paths: [&[u8]; 2] = [b"data/polled", b"data/accepted"];
    let names = paths.map(address);
    for (i, (name, len)) in names.iter().enumerate() {
        syscall3(__NR_unlink, name[2..].as_ptr() as u64, 0, 0);
        let listener = unix();
        syscall3(__NR_bind, listener, name.as_ptr() as u64, *len);
        syscall3(__NR_listen, listener, 8, 0);
        unsafe { LISTENERS[i] = listener };
    }
    guest::thread(unsafe { &raw mut STACKS[0] }, poller);
    guest::thread(unsafe { &raw mut STACKS[1] }, acceptor);
    syscall3(__NR_sched_yield, 0, 0, 0); // both wait
    syscall3(__NR_getppid, 0, 0, 0);
    let mut statuses = 0;
    for code in 1..=5 {
        let child = guest::fork();
        if child == 0 {
            guest::exit(code);
        }
        statuses += guest::wait(child) >> 8;
    }
    guest::thread(unsafe { &raw mut STACKS[2] }, exits);
    syscall3(__NR_sched_yield, 0, 0, 0); // it exits
    let paused = guest::fork();
    if paused == 0 {
        syscall3(__NR_pause, 0, 0, 0);
        guest::exit(0);
    }
    syscall3(__NR_sched_yield, 0, 0, 0); // it pauses
    syscall3(__NR_kill, paused as u64, SIGTERM as u64, 0);
    let killed = guest::wait(paused) & 0x7f;
    for (name, len) in &names {
        syscall3(__NR_connect, unix(), name.as_ptr() as u64, *len);
    }
    // A cap, so a waiter never woken fails the test and doesn't hang it.
    let cap = guest::monotonic() + 1_000_000_000;
    while DONE.load(SeqCst) < 2 && guest::monotonic() < cap {
        core::hint::spin_loop();
    }
    syscall3(__NR_getppid, 0, 0, 0);
    let [polled, accepted] = unsafe { (&raw const RESULTS).read_volatile() };
    println!("exit codes {statuses}, killed by {killed}, polled {polled}, accepted {accepted}");
    syscall3(__NR_exit_group, 0, 0, 0);
    0
}
