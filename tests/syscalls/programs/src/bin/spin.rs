//! A spinner beside a sleeper, tox's shape: the parent loops on a
//! zero-timeout select of a pipe, which returns at once, until a child
//! that sleeps 1 ms first writes to it. The sleeper must get its turn:
//! the spinning makes time pass, and the spinner lets it run.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

fn main() -> u64 {
    let (r, w) = guest::pipe(0);
    if guest::fork() == 0 {
        let one_ms = [0u64, 1_000_000];
        syscall6(__NR_nanosleep, one_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
        guest::write(w, b"x");
        guest::exit(0);
    }
    let zero = [0u64; 2];
    // Natively, about a thousand tries in 1 ms; in the VM as many as the
    // sleeper's turn takes. A run that never gives it one stops here.
    let mut woke = false;
    for _ in 0..1_000_000 {
        let mut read = [0u64; 16];
        read[0] = 1 << r;
        let n =
            syscall6(__NR_select, r + 1, read.as_mut_ptr() as u64, 0, 0, zero.as_ptr() as u64, 0);
        if n == 1 {
            woke = true;
            break;
        }
    }
    println!("the sleeper wrote: {woke}");
    guest::wait(-1);
    0
}
