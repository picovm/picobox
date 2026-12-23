//! A process-shared futex survives both an untouched page in the waker
//! and a write that copies an image page into RAM after the wait.

use guest::linux::*;
use guest::{futex, println, syscall6};

pub fn run() -> u64 {
    let prot = (PROT_READ | PROT_WRITE) as u64;
    let anon = (MAP_SHARED | MAP_ANONYMOUS) as u64;
    let page = syscall6(__NR_mmap, 0, 4096, prot, anon, u64::MAX, 0);
    wake(page as *mut u32, 0);

    let fd = guest::open(c"data/big", O_RDWR) as u64;
    let file = syscall6(__NR_mmap, 0, 8192, prot, MAP_SHARED as u64, fd, 0);
    wake((file + 4100) as *mut u32, u32::from_ne_bytes(*b"xxxx"));
    0
}

fn wake(word: *mut u32, expected: u32) {
    let child = guest::fork();
    if child == 0 {
        let timeout = [1u64, 0];
        futex(word, FUTEX_WAIT, expected, timeout.as_ptr() as u64);
        guest::exit(0);
    }
    guest::sleep_ms(100); // it waits
    if expected != 0 {
        unsafe { word.write_volatile(1) };
    }
    let woken = futex(word, FUTEX_WAKE, 1, 0);
    println!("woken: {woken}");
    guest::wait(child);
}
