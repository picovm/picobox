//! Threads: one shares the memory and writes to it, then exits; the main
//! thread waits for it the way pthread_join does (a futex on the tid that
//! CLONE_CHILD_CLEARTID zeroes at exit). A futex wait nobody ends times out.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::println;

guest::entry!(main);

static mut SHARED: u64 = 0;
static mut TID: u32 = 0;
static mut STACK: [u64; 2048] = [0; 2048];

extern "C" fn child() {
    unsafe { SHARED = 42 };
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    r#"
    // spawn(flags, stack, ptid, ctid, f): clone a thread that runs f() on
    // stack, then exits. Returns the thread's tid.
    .global spawn
spawn:
    mov     [rsi - 8], r8
    sub     rsi, 16
    mov     r10, rcx
    xor     r8, r8
    mov     eax, 56             // clone
    syscall
    test    rax, rax
    jnz     1f
    call    [rsp + 8]
    xor     edi, edi
    mov     eax, 60             // exit: this thread only
    syscall
1:
    ret
"#
);

unsafe extern "C" {
    fn spawn(flags: u64, stack: u64, ptid: *mut u32, ctid: *mut u32, f: extern "C" fn()) -> i64;
}

fn futex(addr: *const u32, op: u32, val: u32, timeout: u64) -> i64 {
    unsafe {
        guest::syscall6(
            __NR_futex,
            addr as u64,
            op as u64,
            val as u64,
            timeout,
            0,
            0,
        )
    }
}

fn main() -> u64 {
    let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM;
    let flags = flags | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
    let top = unsafe { (&raw mut STACK).cast::<u64>().add(2048) } as u64;
    let tid = unsafe { spawn(flags as u64, top, &raw mut TID, &raw mut TID, child) };
    println!("spawned: {}", tid > 0);
    // pthread_join: wait until the kernel zeroes TID at the thread's exit.
    loop {
        let t = unsafe { (&raw const TID).read_volatile() };
        if t == 0 {
            break;
        }
        futex(&raw const TID, FUTEX_WAIT, t, 0);
    }
    println!("joined, shared = {}", unsafe { SHARED });

    let word = 0u32;
    let one_second = [1u64, 0];
    let ret = futex(&word, FUTEX_WAIT, 0, one_second.as_ptr() as u64);
    println!("timed out: {}", -ret == ETIMEDOUT as i64);
    0
}
