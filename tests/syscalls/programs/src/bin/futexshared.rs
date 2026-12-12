//! A FUTEX_WAKE on a shared mapping's word wakes a waiter in another
//! process though the waker never touched that page (its fork came before
//! anyone did): Linux finds the page for the key, faulting it in.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{futex, println, syscall6};

guest::entry!(main);

fn main() -> u64 {
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS);
    let page = syscall6(__NR_mmap, 0, 4096, prot as u64, flags as u64, u64::MAX, 0);
    let word = page as *mut u32;
    let child = guest::fork();
    if child == 0 {
        futex(word, FUTEX_WAIT, 0, 0);
        guest::exit(0);
    }
    let tenth = [0u64, 100_000_000];
    syscall6(__NR_nanosleep, tenth.as_ptr() as u64, 0, 0, 0, 0, 0); // it waits
    let woken = futex(word, FUTEX_WAKE, 1, 0);
    println!("woken: {woken}");
    if woken == 0 {
        unsafe { word.write_volatile(1) }; // its page mapped now
        futex(word, FUTEX_WAKE, 1, 0);
    }
    guest::wait(child);
    0
}
