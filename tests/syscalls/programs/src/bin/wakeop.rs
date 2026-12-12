//! FUTEX_WAKE_OP (VLC's GUI): each op on a word nobody waits on, with its
//! new value (an argument shifted to a bit, a negative one); then with a
//! thread waiting on each of two words, a wake whose test fails wakes the
//! first's waiter only, and one whose test holds wakes the second's; a
//! private wake in a shared mapping wakes a private waiter there; then
//! its errors: the second word misaligned, an op or a test unknown
//! (unmapped: badptr's).

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering::SeqCst};
use guest::linux::*;
use guest::{println, syscall3, syscall6};

guest::entry!(main);

static mut STACKS: [[u64; 2048]; 4] = [[0; 2048]; 4];
static WORDS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
static WOKEN: AtomicU32 = AtomicU32::new(0);
/// The word each waiter waits on.
static AT: [AtomicPtr<u32>; 4] = [const { AtomicPtr::new(core::ptr::null_mut()) }; 4];

/// Linux's encoding of the op (FUTEX_OP in linux/futex.h).
fn encode(op: u32, arg: i32, cmp: u32, cmparg: i32) -> u32 {
    op << 28 | cmp << 24 | (arg as u32 & 0xfff) << 12 | cmparg as u32 & 0xfff
}

fn wake_op(addr: u64, val: u64, val2: u64, addr2: u64, op: u32) -> i64 {
    let futex_op = (FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG) as u64;
    syscall6(__NR_futex, addr, futex_op, val, val2, addr2, op as u64)
}

fn waiter(i: usize) {
    guest::futex(AT[i].load(SeqCst), FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, 0);
    WOKEN.fetch_or(1 << i, SeqCst);
}

extern "C" fn first() {
    waiter(0);
}

extern "C" fn second() {
    waiter(1);
}

extern "C" fn third() {
    waiter(2);
}

extern "C" fn fourth() {
    waiter(3);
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

    AT[0].store(WORDS[0].as_ptr(), SeqCst);
    AT[1].store(WORDS[1].as_ptr(), SeqCst);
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

    // The private flag holds for both words: in a shared mapping, a
    // private waiter on each is woken by a private wake.
    let prot = (PROT_READ | PROT_WRITE) as u64;
    let flags = (MAP_SHARED | MAP_ANONYMOUS) as u64;
    let shared = syscall6(__NR_mmap, 0, 4096, prot, flags, u64::MAX, 0) as *mut u32;
    let shared2 = shared.wrapping_add(1);
    AT[2].store(shared, SeqCst);
    AT[3].store(shared2, SeqCst);
    guest::thread(unsafe { &raw mut STACKS[2] }, third);
    guest::thread(unsafe { &raw mut STACKS[3] }, fourth);
    settle();
    let (one, two) = (shared as u64, shared2 as u64);
    let got = wake_op(one, 1, 1, two, encode(FUTEX_OP_SET, 0, FUTEX_OP_CMP_EQ, 0));
    settle();
    println!("shared mapping: {got}, woken {:#b}", WOKEN.load(SeqCst));
    // Those not woken let go (not printed, so a miss above shows once).
    guest::futex(shared, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0);
    guest::futex(shared2, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0);
    settle();

    let set = encode(FUTEX_OP_SET, 0, FUTEX_OP_CMP_EQ, 0);
    println!("misaligned: {}", wake_op(addr, 1, 1, addr + 1, set));
    println!("op 7: {}", wake_op(addr, 1, 1, addr, encode(7, 0, FUTEX_OP_CMP_EQ, 0)));
    println!("test 9: {}", wake_op(addr, 1, 1, addr, encode(FUTEX_OP_SET, 3, 9, 0)));
    println!("after test 9, word {}", unsafe { (&raw const word).read_volatile() });
    0
}
