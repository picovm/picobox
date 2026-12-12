//! Bad pointers passed to syscalls: each returns EFAULT, as on Linux, and
//! what the syscall was given (a file being read) is as usable after. A
//! signal whose frame can't go on the stack kills the process, SIGSEGV.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3, syscall6};

guest::entry!(main);

/// An address no mapping covers.
const BAD: u64 = 8;

fn main() -> u64 {
    let efault = |ret: i64| ret == -(EFAULT as i64);
    let clock = syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, BAD, 0);
    println!("clock_gettime into a bad pointer: EFAULT {}", efault(clock));
    let clock = syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, 0, 0);
    println!("clock_gettime into NULL: EFAULT {}", efault(clock));
    let uname = syscall3(__NR_uname, BAD, 0, 0);
    println!("uname into a bad pointer: EFAULT {}", efault(uname));
    let (r, w) = guest::pipe(0);
    guest::write(w, b"abc");
    println!("read into a bad pointer: EFAULT {}", efault(syscall3(__NR_read, r, BAD, 3)));
    // exit's clear of the tid at a bad address: EFAULT here, then the exit
    // again (as glibc's _exit loops), which ends the thread.
    let pid = guest::fork();
    if pid == 0 {
        syscall3(__NR_set_tid_address, BAD, 0, 0);
        loop {
            syscall3(__NR_exit, 3, 0, 0);
        }
    }
    println!("exit with a bad clear_tid: status {:#x}", guest::wait(pid));
    let path = syscall3(__NR_access, 0, F_OK as u64, 0);
    println!("access to a NULL path: EFAULT {}", efault(path));
    let file = guest::open(c"data/badptr", O_RDWR | O_CREAT | O_TRUNC) as u64;
    guest::write(file, b"abc");
    let pread = syscall6(__NR_pread64, file, BAD, 3, 0, 0, 0);
    println!("pread of a file into a bad pointer: EFAULT {}", efault(pread));
    let mut buf = [0u8; 3];
    let again = syscall6(__NR_pread64, file, buf.as_mut_ptr() as u64, 3, 0, 0, 0);
    let size = guest::stat(c"data/badptr", 0).map(|st| st.st_size);
    println!("then: pread {again} {:?}, size {size:?}", core::str::from_utf8(&buf));
    // The kernel's half, a range past the end of memory, an address that
    // isn't canonical, and a page mapped PROT_NONE: EFAULT, nothing touched.
    let anon = (MAP_PRIVATE | MAP_ANONYMOUS) as u64;
    let none = syscall6(__NR_mmap, 0, 4096, PROT_NONE as u64, anon, u64::MAX, 0);
    for (what, at) in [
        ("the kernel's half", 0xffff_8000_0000_0000),
        ("the last byte", u64::MAX),
        ("a non-canonical address", 0x4141_4141_4141_4141),
        ("a PROT_NONE page", none as u64),
    ] {
        let into = syscall6(__NR_pread64, file, at, 3, 0, 0, 0);
        let from = syscall3(__NR_write, file, at, 3);
        println!("pread into and write from {what}: EFAULT {} {}", efault(into), efault(from));
    }
    // SIGUSR1's frame below a stack pointer no mapping covers.
    let pid = guest::fork();
    if pid == 0 {
        let act = [ignore as *const () as u64, SA_RESTORER as u64, restorer as *const () as u64, 0];
        syscall6(__NR_rt_sigaction, SIGUSR1 as u64, act.as_ptr() as u64, 0, 8, 0, 0);
        let me = syscall3(__NR_getpid, 0, 0, 0);
        unsafe {
            core::arch::asm!(
                "mov rsp, {stack}",
                "syscall",
                "ud2", // the signal lost: SIGILL
                stack = in(reg) BAD_STACK,
                in("rax") __NR_kill,
                in("rdi") me,
                in("rsi") SIGUSR1,
                options(noreturn),
            )
        }
    }
    println!("a handler with a bad stack: killed by {}", guest::wait(pid) & 0x7f);
    // A stack overflow with a SIGSEGV handler but no alternate stack: its
    // frame has nowhere to go either.
    let pid = guest::fork();
    if pid == 0 {
        let act = [ignore as *const () as u64, SA_RESTORER as u64, restorer as *const () as u64, 0];
        syscall6(__NR_rt_sigaction, SIGSEGV as u64, act.as_ptr() as u64, 0, 8, 0, 0);
        let stack = BAD_STACK;
        unsafe {
            core::arch::asm!("mov rsp, {}", "push rax", "ud2", in(reg) stack, options(noreturn))
        }
    }
    println!("a SIGSEGV handler, its stack overflowed: killed by {}", guest::wait(pid) & 0x7f);
    // rt_sigreturn with no signal frame where the stack points.
    let pid = guest::fork();
    if pid == 0 {
        let stack = BAD_STACK;
        unsafe {
            core::arch::asm!(
                "mov rsp, {}",
                "syscall",
                "ud2",
                in(reg) stack,
                in("rax") __NR_rt_sigreturn,
                options(noreturn),
            )
        }
    }
    println!("rt_sigreturn from a bad stack: killed by {}", guest::wait(pid) & 0x7f);
    0
}

/// A stack pointer no mapping is near: 1 MiB, below where Linux and the
/// kernel here put programs.
const BAD_STACK: u64 = 1 << 20;

extern "C" fn ignore(_sig: i32) {}

core::arch::global_asm!(".global restorer", "restorer:", "mov eax, 15", "syscall");
unsafe extern "C" {
    fn restorer();
}
