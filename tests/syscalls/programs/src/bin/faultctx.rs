//! A SIGSEGV's sigcontext says what faulted, as Wine, JVMs and Go read
//! it: the trap number (14, a page fault; 13, a general protection
//! fault), the page fault's error code (its write bit, and whether the
//! page was there), and cr2, the address. Wine reads a page fault with
//! none of them as an illegal instruction, not an access violation.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

const PAGE: u64 = 4096;
/// mcontext's err, trapno, and cr2, in the ucontext's words.
const ERR: usize = 5 + 19;
const TRAPNO: usize = 5 + 20;
const CR2: usize = 5 + 22;

/// What the handler saw: err, trapno, cr2, si_addr.
static mut SEEN: [u64; 4] = [0; 4];

// A load and a store of 3 bytes each (48 8b 07, 48 89 07), at rdi.
core::arch::global_asm!(
    ".global load",
    "load:",
    "mov rax, qword ptr [rdi]",
    "ret",
    ".global store",
    "store:",
    "mov qword ptr [rdi], rax",
    "ret",
);
unsafe extern "C" {
    fn load(addr: u64) -> u64;
    fn store(addr: u64);
}

extern "C" fn segv(_: i32, info: *const u64, uc: *mut u64) {
    unsafe {
        SEEN = [*uc.add(ERR), *uc.add(TRAPNO), *uc.add(CR2), *info.add(2)];
        *uc.add(5 + 16) += 3; // past the load or store
    }
}

/// What a fault at `addr` (a store if `write`) showed its handler.
fn fault(addr: u64, write: bool) -> [u64; 4] {
    unsafe {
        if write {
            store(addr);
        } else {
            load(addr);
        }
        SEEN
    }
}

fn map(prot: u32) -> u64 {
    let flags = (MAP_PRIVATE | MAP_ANONYMOUS) as u64;
    syscall6(__NR_mmap, 0, PAGE, prot as u64, flags, u64::MAX, 0) as u64
}

fn main() -> u64 {
    guest::sigaction(SIGSEGV, segv as *const () as u64, SA_SIGINFO);
    let read_only = map(PROT_READ);
    let gone = map(PROT_READ | PROT_WRITE);
    syscall6(__NR_munmap, gone, PAGE, 0, 0, 0, 0);
    unsafe { load(read_only) }; // there, then written
    let cases = [
        ("read, unmapped", gone + 8, false),
        ("write, unmapped", gone + 16, true),
        ("write, read-only", read_only + 24, true),
    ];
    for (what, addr, write) in cases {
        let [err, trapno, cr2, si_addr] = fault(addr, write);
        println!(
            "{what}: trapno {trapno}, err {err}, cr2 {}, si_addr {}",
            cr2 == addr,
            si_addr == addr
        );
    }
    // Not canonical: a general protection fault, with no address.
    let [err, trapno, _, si_addr] = fault(1 << 63, false);
    println!("not canonical: trapno {trapno}, err {err}, si_addr {si_addr}");
    0
}
