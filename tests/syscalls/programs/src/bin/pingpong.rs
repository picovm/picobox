//! Two threads ping-pong over two pipes, each blocking on its read until
//! the other writes, so the kernel switches between them every round: the
//! main thread writes 3 bytes and reads 5, the other reads 3 and writes 5
//! (syscalls.rs's `a_trace_follows_thread_switches` reads the trace).

#![no_std]
#![no_main]

use guest::{pipe, read, thread, write};

guest::entry!(main);

const ROUNDS: usize = 20;
static mut STACK: [u64; 2048] = [0; 2048];
/// The pipes' ends: main to the other thread, and back.
static mut PING: (u64, u64) = (0, 0);
static mut PONG: (u64, u64) = (0, 0);

extern "C" fn other() {
    let (ping, pong) = unsafe { (PING.0, PONG.1) };
    for _ in 0..ROUNDS {
        read(ping, &mut [0; 3]);
        write(pong, &[0; 5]);
    }
}

fn main() -> u64 {
    unsafe {
        PING = pipe(0);
        PONG = pipe(0);
    }
    let (ping, pong) = unsafe { (PING.1, PONG.0) };
    thread(&raw mut STACK, other);
    for _ in 0..ROUNDS {
        write(ping, &[0; 3]);
        read(pong, &mut [0; 5]);
    }
    0
}
