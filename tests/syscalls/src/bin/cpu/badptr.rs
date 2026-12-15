//! Bad pointers passed to syscalls: each returns EFAULT, as on Linux, and
//! what the syscall was given (a file being read) is as usable after. A
//! signal whose frame can't go on the stack kills the process, SIGSEGV.

use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6, STACK};

/// An address no mapping covers.
const BAD: u64 = 8;

pub fn run() -> u64 {
    let efault = |ret: i64| ret == -(EFAULT as i64);
    if guest::args().nth(1) == Some(c"in-vm") {
        // A write from a buffer whose second page isn't mapped: EFAULT,
        // nothing written (unlike Linux, which writes what precedes it).
        let rw = (PROT_READ | PROT_WRITE) as u64;
        let anon = (MAP_PRIVATE | MAP_ANONYMOUS) as u64;
        let two = syscall6(__NR_mmap, 0, 8192, rw, anon, u64::MAX, 0) as u64;
        syscall3(__NR_munmap, two + 4096, 4096, 0);
        let out = syscall3(__NR_write, 1, two + 4000, 5000);
        println!("\nstdout from a buffer into a gap: EFAULT {}", efault(out));
        let (r, w) = guest::pipe(0);
        let into = syscall3(__NR_write, w, two + 4000, 5000);
        let mut held = 0u32;
        syscall3(__NR_ioctl, r, guest::ioctl::FIONREAD as u64, &raw mut held as u64);
        println!("a pipe from a buffer into a gap: EFAULT {}, it holds {held}", efault(into));
        // A read half into a gap: EFAULT, the first page as it was (Linux
        // fills it and returns 4096).
        let zero = guest::open(c"/dev/zero", O_RDONLY) as u64;
        unsafe { (two as *mut u8).write(1) };
        let half = syscall3(__NR_read, zero, two, 8192);
        let kept = unsafe { (two as *const u8).read() } == 1;
        println!("a read half into a gap: EFAULT {}, its first page kept {kept}", efault(half));
        // A file: EFAULT, nothing of it written (zeros there once the file
        // grows), whichever page faults (Linux's counts are 96, then 4096).
        unsafe { core::ptr::write_bytes(two as *mut u8, 1, 4096) };
        let file = guest::open(c"/badptr-file", O_RDWR | O_CREAT | O_TRUNC) as u64;
        let none = syscall3(__NR_write, file, two + 4000, 5000);
        syscall3(__NR_ftruncate, file, 4096, 0);
        let mut back = [1u8; 4096];
        syscall6(__NR_pread64, file, back.as_mut_ptr() as u64, 4096, 0, 0, 0);
        let zeros = back.iter().all(|&b| b == 0);
        let one = syscall6(__NR_pwrite64, file, two, 8192, 4096, 0, 0);
        let (none, one) = (efault(none), efault(one));
        println!("a file from a buffer into a gap: EFAULT {none}, zeros {zeros}, then EFAULT {one}");
        // A gap between two mapped pages: each page is probed, not only the
        // ends (Linux's counts are 96, then 96).
        let three = syscall6(__NR_mmap, 0, 3 * 4096, rw, anon, u64::MAX, 0) as u64;
        syscall3(__NR_munmap, three + 4096, 4096, 0);
        unsafe { (three as *mut u8).write(1) };
        let out = syscall3(__NR_write, file, three + 4000, 8192);
        let into = syscall3(__NR_read, zero, three + 4000, 8192);
        let kept = unsafe { (three as *const u8).read() } == 1;
        println!("a buffer around a gap: EFAULT {} {}, kept {kept}", efault(out), efault(into));
        // 256 MiB to stdout from a page before a gap (at 1 << 44, where
        // the length stays in the program's half): the same.
        let fixed = anon | MAP_FIXED as u64;
        let page = syscall6(__NR_mmap, (1 << 44) - 4096, 4096, rw, fixed, u64::MAX, 0) as u64;
        let huge = syscall3(__NR_write, 1, page + 4000, 1 << 28);
        println!("\nstdout of 256 MiB from a buffer into a gap: EFAULT {}", efault(huge));
        return 0;
    }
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
    // A page written, then made PROT_NONE: the kernel's reads of it fault
    // too (EFAULT), and its bytes are kept for when it is readable again.
    let gone =
        syscall6(__NR_mmap, 0, 4096, (PROT_READ | PROT_WRITE) as u64, anon, u64::MAX, 0) as u64;
    unsafe { (gone as *mut [u8; 3]).write(*b"xyz") };
    syscall3(__NR_mprotect, gone, 4096, PROT_NONE as u64);
    let from = syscall3(__NR_write, file, gone, 3);
    let into = syscall6(__NR_pread64, file, gone, 3, 0, 0, 0);
    syscall3(__NR_mprotect, gone, 4096, PROT_READ as u64);
    let kept = unsafe { (gone as *const [u8; 3]).read() } == *b"xyz";
    println!(
        "a PROT_NONE page written before: EFAULT {} {}, kept {kept}",
        efault(from),
        efault(into)
    );
    // Programs that pass bad pointers: OpenBLAS (sched_getaffinity into
    // NULL), Rust's std (statx with a NULL path), Chromium (getrlimit into
    // a read-only page, which keeps its bytes).
    let mask = syscall3(__NR_sched_getaffinity, 0, 128, 0);
    println!("sched_getaffinity into NULL: EFAULT {}", efault(mask));
    let basic = (STATX_BASIC_STATS | STATX_BTIME) as u64;
    println!("statx of a NULL path: EFAULT {}", efault(syscall6(__NR_statx, 0, 0, 0, basic, 0, 0)));
    let rw = (PROT_READ | PROT_WRITE) as u64;
    let page = syscall6(__NR_mmap, 0, 4096, rw, anon, u64::MAX, 0) as u64;
    let old = [0x5a5a_5a5a_5a5a_5a5au64; 2];
    unsafe { (page as *mut [u64; 2]).write(old) };
    syscall3(__NR_mprotect, page, 4096, PROT_READ as u64);
    let limit = syscall3(__NR_getrlimit, RLIMIT_NPROC as u64, page, 0);
    let kept = unsafe { (page as *const [u64; 2]).read() } == old;
    println!("getrlimit into a read-only page: EFAULT {}, its bytes kept {kept}", efault(limit));
    let again = syscall3(__NR_getrlimit, RLIMIT_NPROC as u64, page, 0);
    println!("then again: EFAULT {}", efault(again));
    // No program passes getrusage a bad pointer: this checks its zeros go
    // through the same check (into the read-only page, and NULL).
    let usage = syscall3(__NR_getrusage, RUSAGE_SELF as u64, page, 0);
    let null = syscall3(__NR_getrusage, RUSAGE_SELF as u64, 0, 0);
    println!("getrusage into it and NULL: EFAULT {} {}", efault(usage), efault(null));
    // The same at an address no mapping covers, but not NULL: the kernel's
    // access faults there. A path syscall fails before it acts.
    let mask = syscall3(__NR_sched_getaffinity, 0, 128, BAD);
    println!("sched_getaffinity into a bad pointer: EFAULT {}", efault(mask));
    let rust = syscall6(__NR_statx, 0, BAD, 0, basic, 0, 0);
    println!("statx of a bad path, as Rust's: EFAULT {}", efault(rust));
    let mut statx = [0u8; 256];
    let at_statx = statx.as_mut_ptr() as u64;
    let cwd = AT_FDCWD as u64;
    let statx_bad = syscall6(__NR_statx, cwd, BAD, 0, basic, at_statx, 0);
    let empty = AT_EMPTY_PATH as u64;
    let statx_empty = syscall6(__NR_statx, file, BAD, empty, basic, at_statx, 0);
    let good = c"data/badptr".as_ptr() as u64;
    for (what, ret) in [
        ("statx", statx_bad),
        ("statx with AT_EMPTY_PATH", statx_empty),
        ("open", syscall3(__NR_open, BAD, (O_CREAT | O_RDWR) as u64, 0o644)),
        ("mkdir", syscall3(__NR_mkdir, BAD, 0o755, 0)),
        ("unlink", syscall3(__NR_unlink, BAD, 0, 0)),
        ("rename to it", syscall3(__NR_rename, good, BAD, 0)),
        ("chdir", syscall3(__NR_chdir, BAD, 0, 0)),
        ("readlink", syscall3(__NR_readlink, BAD, at_statx, 256)),
        ("execve", syscall3(__NR_execve, BAD, 0, 0)),
    ] {
        println!("{what} of a bad path: EFAULT {}", efault(ret));
    }
    let size = guest::stat(c"data/badptr", 0).map(|st| st.st_size);
    println!("the file renamed to it: still there {}", size.is_ok());
    // A syscall that reads a bad pointer and would then wait fails, EFAULT,
    // and leaves nothing mapped there: a later read from it faults again.
    let select = syscall6(__NR_select, 1, BAD, 0, 0, 0, 0);
    println!("select of bad fd sets: EFAULT {}", efault(select));
    let futex = guest::futex(BAD as *const u32, FUTEX_WAIT, 0, 0);
    println!("a futex wait at a bad address: EFAULT {}", efault(futex));
    let word = 0u32;
    let wake_op = FUTEX_WAKE_OP as u64;
    let futex = syscall6(__NR_futex, (&raw const word) as u64, wake_op, 1, 1, BAD, 0);
    println!("a futex wake op on a bad address: EFAULT {}", efault(futex));
    println!("poll of bad pollfds: EFAULT {}", efault(syscall3(__NR_poll, BAD, 1, u64::MAX)));
    let after = [BAD, BAD + 64 * 4096].map(|at| efault(syscall3(__NR_access, at, F_OK as u64, 0)));
    println!("then the kernel's reads there: EFAULT {after:?}");
    // Two bad pointers far apart, a page in use between them: it keeps
    // its bytes.
    let live = syscall6(__NR_mmap, 0, 4096, rw, anon, u64::MAX, 0) as u64;
    unsafe { (live as *mut [u64; 2]).write(old) };
    let none_yet = [0u64; 2];
    let top = 0x7fff_ffff_f000; // the last page: above the stack here, past it on Linux
    let far = syscall6(__NR_select, 1, BAD, top, 0, none_yet.as_ptr() as u64, 0);
    let kept = unsafe { (live as *const [u64; 2]).read() } == old;
    println!(
        "select of two bad sets far apart: EFAULT {}, a page between kept {kept}",
        efault(far)
    );
    // A read from an empty pipe waits first, then faults.
    let (r, w) = guest::pipe(0);
    let pid = guest::fork();
    if pid == 0 {
        guest::sleep_ms(10);
        guest::write(w, b"abc");
        guest::exit(0);
    }
    let read = syscall3(__NR_read, r, BAD, 3);
    println!("read into a bad pointer from an empty pipe: EFAULT {}", efault(read));
    guest::wait(pid);
    let from = syscall3(__NR_write, file, BAD, 1);
    println!("then a write from the bad pointer: EFAULT {}", efault(from));
    // A buffer whose second page isn't mapped (a read half into it: in-vm).
    let two = syscall6(__NR_mmap, 0, 8192, rw, anon, u64::MAX, 0) as u64;
    let zero = guest::open(c"/dev/zero", O_RDONLY) as u64;
    syscall3(__NR_munmap, two + 4096, 4096, 0);
    let from = syscall3(__NR_write, file, two + 4096, 1);
    println!("then a write from the gap: EFAULT {}", efault(from));
    // A file shorter than a buffer half into a gap: its bytes fit before it.
    let short = guest::open(c"data/badptr-short", O_RDWR | O_CREAT | O_TRUNC) as u64;
    guest::write(short, b"abc");
    let got = syscall6(__NR_pread64, short, two, 8192, 0, 0, 0);
    let end = syscall6(__NR_pread64, short, two, 8192, 3, 0, 0);
    println!("a short file read into it: {got}, at its end {end}");
    // A pipe read into 1 TiB never touched: only what a read can fill is
    // probed (a probed page is RAM).
    let flags = (MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE) as u64;
    let vast = syscall6(__NR_mmap, 0, 1 << 40, rw, flags, u64::MAX, 0) as u64;
    let (r, w) = guest::pipe(0);
    guest::write(w, b"abc");
    let got = syscall3(__NR_read, r, vast, 1 << 40);
    println!("a pipe read into 1 TiB never touched: {got}");
    // getrandom of 64 GiB into a range no mapping covers (at 1 << 43): it
    // stops at the first page, EFAULT, not after making them all.
    let random = syscall3(__NR_getrandom, 1 << 43, 1 << 36, 0);
    println!("getrandom of 64 GiB into a gap: EFAULT {}", efault(random));
    // A path running into the gap, its NUL missing: not cut short there.
    let name = b"data/badptr";
    let at = two + 4096 - name.len() as u64;
    unsafe { core::ptr::copy_nonoverlapping(name.as_ptr(), at as *mut u8, name.len()) };
    println!("unlink of a path into a gap: EFAULT {}", efault(syscall3(__NR_unlink, at, 0, 0)));
    let size = guest::stat(c"data/badptr", 0).map(|st| st.st_size);
    println!("the file it would name: still there {}", size.is_ok());
    // Its NUL the page's last byte, the next page the gap, and zeros
    // before it in its first word: the whole path.
    let at = two + 4096 - name.len() as u64 - 1;
    unsafe { core::ptr::copy_nonoverlapping(name.as_ptr(), at as *mut u8, name.len()) };
    unsafe { (two as *mut u8).add(4095).write(0) };
    println!("access of a path ending at a gap: {}", syscall3(__NR_access, at, F_OK as u64, 0));
    // utimensat's times 16 bytes below the address space's top: its
    // second timespec's address wraps.
    let path = c"data/badptr".as_ptr() as u64;
    let top = syscall4(__NR_utimensat, AT_FDCWD as u64, path, u64::MAX - 15, 0);
    println!("utimensat of times at 2^64 - 16: EFAULT {}", efault(top));
    // setitimer's itimerval there too: its value's address would wrap to 0.
    let timer = syscall3(__NR_setitimer, ITIMER_REAL as u64, u64::MAX - 15, 0);
    println!("setitimer of an itimerval at 2^64 - 16: EFAULT {}", efault(timer));
    // A new value that can't be read fails before the old one is written.
    syscall3(__NR_alarm, 3, 0, 0);
    let mut old = [7u64; 4];
    let timer = syscall4(__NR_setitimer, ITIMER_REAL as u64, BAD, old.as_mut_ptr() as u64, 0);
    syscall3(__NR_alarm, 0, 0, 0);
    let unwritten = old == [7; 4];
    println!(
        "setitimer of a bad new value: EFAULT {}, the old one unwritten {unwritten}",
        efault(timer)
    );
    // A bad argv for exec, or bad args for clone3: EFAULT before a program
    // runs or a child is made.
    let me = guest::args().next().unwrap().as_ptr() as u64;
    println!("execve of a bad argv: EFAULT {}", efault(syscall3(__NR_execve, me, BAD, 0)));
    let clone3 = syscall3(__NR_clone3, BAD, size_of::<clone_args>() as u64, 0);
    if clone3 == 0 {
        guest::exit(9); // the child of no flags, made anyway
    }
    let child = syscall4(__NR_wait4, u64::MAX, 0, __WALL as u64, 0);
    println!(
        "clone3 of bad args: EFAULT {}, no child {}",
        efault(clone3),
        child == -(ECHILD as i64)
    );
    // A read of /dev/zero, 512 GiB into a gap: EFAULT at its first page.
    let pid = guest::fork();
    if pid == 0 {
        let huge = syscall3(__NR_read, zero, 1 << 44, 1 << 39);
        guest::exit(if efault(huge) { 0 } else { 1 });
    }
    let status = guest::wait(pid);
    println!("a read of 512 GiB into a gap: EFAULT {}", status == 0);
    // A file of 1 TiB, all a hole, read 512 GiB into the gap: EFAULT at
    // its first page.
    let path = c"data/sparse";
    let flags = (O_RDWR | O_CREAT | O_TRUNC) as u64;
    let sparse = syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags, 0o644) as u64;
    syscall3(__NR_ftruncate, sparse, 1 << 40, 0);
    let pid = guest::fork();
    if pid == 0 {
        let huge = syscall3(__NR_read, sparse, 1 << 44, 1 << 39);
        guest::exit(if efault(huge) { 0 } else { 1 });
    }
    let status = guest::wait(pid);
    println!("a read of a 1 TiB hole into a gap: EFAULT {}", status == 0);
    syscall3(__NR_unlink, path.as_ptr() as u64, 0, 0);
    guest::close(sparse);
    // A vfork child's read into a gap in its parent's space: EFAULT, and
    // after it nothing is left mapped there and the pages beside it keep
    // their bytes.
    let size = 12 * 4096;
    let around = syscall6(__NR_mmap, 0, size, (PROT_READ | PROT_WRITE) as u64, anon, u64::MAX, 0);
    let around = around as u64;
    unsafe { core::ptr::write_bytes(around as *mut u8, b'n', size as usize) };
    syscall3(__NR_munmap, around + 4096, 10 * 4096, 0);
    unsafe { (ZERO, GAP) = (zero, around + 4096) };
    let flags = (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64;
    let top = unsafe { (&raw mut STACK).add(1) } as u64;
    unsafe { guest::spawn(flags, top, core::ptr::null_mut(), core::ptr::null_mut(), read_gap) };
    let status = guest::wait(-1);
    let child = status == 0;
    let again = syscall3(__NR_read, zero, around + 4096, 4096);
    let beside = |at: u64| unsafe { (at as *const [u8; 4096]).read() } == [b'n'; 4096];
    let kept = beside(around) && beside(around + 11 * 4096);
    println!("a vfork child's read of 10 pages into a gap: EFAULT {child}");
    println!(
        "then the parent's read there: EFAULT {}, the pages beside kept {kept}",
        efault(again)
    );
    // A copy-on-write page the kernel writes is copied first (its probe's
    // write): the child's read lands in its copy (its page not touched
    // before), the parent's page as it was.
    let word = syscall6(__NR_mmap, 0, 4096, rw, anon, u64::MAX, 0) as u64;
    unsafe { (word as *mut [u8; 3]).write(*b"---") };
    let pid = guest::fork();
    if pid == 0 {
        let n = syscall6(__NR_pread64, file, word, 3, 0, 0, 0);
        let read = unsafe { (word as *const [u8; 3]).read() };
        guest::exit(if n == 3 && &read == b"abc" { 0 } else { 1 });
    }
    let status = guest::wait(pid);
    let parents = unsafe { (word as *const [u8; 3]).read() };
    println!("a read into a copy-on-write page: child {status:#x}, parent's {parents:?}");
    // A new thread's tid at a bad address (CLONE_CHILD_SETTID): not
    // written, the child made all the same.
    let pid = syscall6(__NR_clone, (CLONE_CHILD_SETTID | SIGCHLD) as u64, 0, 0, BAD, 0, 0);
    if pid == 0 {
        guest::exit(5);
    }
    println!("a child's tid set at a bad address: status {:#x}", guest::wait(pid));
    // SIGUSR1's frame below a stack pointer no mapping covers.
    let pid = guest::fork();
    if pid == 0 {
        guest::sigaction(SIGUSR1, ignore as *const () as u64, 0);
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
        guest::sigaction(SIGSEGV, ignore as *const () as u64, 0);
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

/// /dev/zero's fd and the gap for `read_gap`, its child's.
static mut ZERO: u64 = 0;
static mut GAP: u64 = 0;

/// The vfork child's read of 10 pages into the gap, then its exit.
extern "C" fn read_gap() {
    let read = unsafe { syscall3(__NR_read, ZERO, GAP, 10 * 4096) };
    guest::exit(if read == -(EFAULT as i64) { 0 } else { 1 });
}
