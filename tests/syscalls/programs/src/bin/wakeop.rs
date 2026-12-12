//! FUTEX_WAKE_OP (VLC's GUI): each op on a word nobody waits on, with its
//! new value (an argument shifted to a bit, a negative one); then with a
//! thread waiting on each of two words, a wake whose test fails wakes the
//! first's waiter only, and one whose test holds wakes the second's; then
//! its errors: the second word misaligned, an op or a test unknown
//! (unmapped: badptr's).

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use guest::linux::*;
use guest::{println, syscall3, syscall6};

guest::entry!(main);

static mut STACKS: [[u64; 2048]; 2] = [[0; 2048]; 2];
static WORDS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
static WOKEN: AtomicU32 = AtomicU32::new(0);

/// Linux's encoding of the op (FUTEX_OP in linux/futex.h).
fn encode(op: u32, arg: i32, cmp: u32, cmparg: i32) -> u32 {
    op << 28 | cmp << 24 | (arg as u32 & 0xfff) << 12 | cmparg as u32 & 0xfff
}

fn wake_op(addr: u64, val: u64, val2: u64, addr2: u64, op: u32) -> i64 {
    let futex_op = (FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG) as u64;
    syscall6(__NR_futex, addr, futex_op, val, val2, addr2, op as u64)
}

fn waiter(i: usize) {
    guest::futex(WORDS[i].as_ptr(), FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, 0);
    WOKEN.fetch_or(1 << i, SeqCst);
}

extern "C" fn first() {
    waiter(0);
}

extern "C" fn second() {
    waiter(1);
}

/// Long enough, natively, for the waiters to be waiting.
fn settle() {
    let wait = [0u64, 100_000_000];
    syscall3(__NR_nanosleep, wait.as_ptr() as u64, 0, 0);
}

fn main() -> u64 {
    let word = 0b1100u32;
    let addr = (&raw const word) as u64;
    let ops = [
        ("set 5", encode(FUTEX_OP_SET, 5, FUTEX_OP_CMP_EQ, 0)),
        ("add -1", encode(FUTEX_OP_ADD, -1, FUTEX_OP_CMP_EQ, 0)),
        ("or 1<<4", encode(FUTEX_OP_OR | FUTEX_OP_OPARG_SHIFT, 4, FUTEX_OP_CMP_EQ, 0)),
        ("andn 1", encode(FUTEX_OP_ANDN, 1, FUTEX_OP_CMP_EQ, 0)),
        ("xor 0xff", encode(FUTEX_OP_XOR, 0xff, FUTEX_OP_CMP_EQ, 0)),
    ];
    for (name, op) in ops {
        let got = wake_op(addr, 1, 1, addr, op);
        println!("{name}: {got}, word {:#x}", unsafe { (&raw const word).read_volatile() });
    }

    guest::thread(unsafe { &raw mut STACKS[0] }, first);
    guest::thread(unsafe { &raw mut STACKS[1] }, second);
    settle();
    let (one, two) = (WORDS[0].as_ptr() as u64, WORDS[1].as_ptr() as u64);
    // The old value 0 is not below -1 (the test's argument is signed):
    // only the first word's waiter.
    let got = wake_op(one, 1, 1, two, encode(FUTEX_OP_SET, 7, FUTEX_OP_CMP_LT, -1));
    settle();
    println!("test fails: {got}, woken {:#b}, word {}", WOKEN.load(SeqCst), WORDS[1].load(SeqCst));
    // The old value 7 is below 8.
    let got = wake_op(one, 1, 1, two, encode(FUTEX_OP_ADD, 1, FUTEX_OP_CMP_LT, 8));
    settle();
    println!("test holds: {got}, woken {:#b}, word {}", WOKEN.load(SeqCst), WORDS[1].load(SeqCst));

    let set = encode(FUTEX_OP_SET, 0, FUTEX_OP_CMP_EQ, 0);
    println!("misaligned: {}", wake_op(addr, 1, 1, addr + 1, set));
    println!("op 7: {}", wake_op(addr, 1, 1, addr, encode(7, 0, FUTEX_OP_CMP_EQ, 0)));
    println!("test 9: {}", wake_op(addr, 1, 1, addr, encode(FUTEX_OP_SET, 3, 9, 0)));
    println!("after test 9, word {}", unsafe { (&raw const word).read_volatile() });
    0
}
