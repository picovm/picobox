//! fork, pipe, wait4 and vfork: copy-on-write memory (a syscall's write
//! too), freed children, a yielding parent, vfork parents going on at
//! every way a child leaves, shared-file futexes, and wait's rusage.

use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};
use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3};

static mut VALUE: u64 = 1;

pub fn run() -> u64 {
    // uv asks for its group by getpgid(0).
    let group = syscall3(__NR_getpgrp, 0, 0, 0);
    println!("getpgid(0) is getpgrp: {}", syscall3(__NR_getpgid, 0, 0, 0) == group);
    let (r, w) = guest::pipe(0);
    // FIONREAD: what a read would get now (the JDK's available() asks).
    const FIONREAD: u32 = 0x541b;
    guest::write(w, b"hello");
    let mut n = 0u32;
    syscall3(__NR_ioctl, r, FIONREAD as u64, &raw mut n as u64);
    let mut buf = [0u8; 5];
    guest::read(r, &mut buf);
    println!("FIONREAD: {n}");
    unsafe { VALUE = 2 };
    syscall3(__NR_umask, 0o022, 0, 0);
    let pid = guest::fork();
    if pid == 0 {
        // After fork, writes are private: the child sees 2 whatever the
        // parent writes, and the parent keeps its own value.
        let seen = unsafe { VALUE };
        unsafe { VALUE = 3 };
        syscall3(__NR_umask, 0o077, 0, 0);
        guest::close(r);
        guest::write(w, b"from the child");
        guest::exit(seen + 5);
    }
    unsafe { VALUE = 5 };
    guest::close(w);
    let mut buf = [0u8; 64];
    let n = guest::read_to_end(r, &mut buf);
    println!("read {:?}", core::str::from_utf8(&buf[..n]).unwrap());
    println!("parent's value: {}", unsafe { VALUE });
    println!("parent's umask kept: {}", syscall3(__NR_umask, 0o022, 0, 0) == 0o022);
    let mut status = 0u32;
    let waited = guest::syscall6(__NR_wait4, u64::MAX, &mut status as *mut u32 as u64, 0, 0, 0, 0);
    println!("waited for the child: {}, status {:#x}", waited == pid, status);
    let again = guest::syscall6(__NR_wait4, u64::MAX, 0, 0, 0, 0, 0);
    println!("no more children: {}", -again == guest::errno::ECHILD as i64);

    // A syscall writing a page the child shares with its parent (read into
    // it) copies it first: the parent's copy keeps its bytes. The page is
    // its own, so nothing else copies it before.
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    static mut SHARED: Page = Page([0; 4096]);
    unsafe { SHARED.0[0] = b'p' };
    let (r, w) = guest::pipe(0);
    guest::write(w, b"c");
    let pid = guest::fork();
    if pid == 0 {
        guest::read(r, unsafe { &mut SHARED.0[..1] });
        guest::exit(0);
    }
    guest::wait(pid);
    println!("the parent's page after the child read into it: {}", unsafe { SHARED.0[0] } as char);
    guest::close(r);
    guest::close(w);

    // A mapping written either side of where one 2 MiB page table's pages
    // end and the next's start: the child has both pages.
    const TABLE: u64 = 2 << 20;
    let (rw, private) = ((PROT_READ | PROT_WRITE) as u64, (MAP_PRIVATE | MAP_ANONYMOUS) as u64);
    let room = guest::syscall6(__NR_mmap, 0, 2 * TABLE, rw, private, u64::MAX, 0) as u64;
    let edge = (room + 4096).next_multiple_of(TABLE) as *mut u8;
    unsafe { edge.sub(4096).write_volatile(1) };
    unsafe { edge.write_volatile(2) };
    let pid = guest::fork();
    if pid == 0 {
        guest::exit(unsafe { edge.sub(4096).read_volatile() * 10 + edge.read_volatile() } as u64);
    }
    println!("the child's pages either side of a page table's end: {}", guest::wait(pid) >> 8);

    let mut reaped = 0;
    for _ in 0..5000 {
        if guest::fork() == 0 {
            guest::exit(0);
        }
        reaped += (guest::syscall6(__NR_wait4, u64::MAX, 0, 0, 0, 0, 0) > 0) as u32;
    }
    println!("reaped {reaped}");

    // CLONE_CHILD_SETTID writes the child's tid into the child's memory
    // only: the parent's copy keeps its value.
    let mut tid = 0u32;
    let flags = (CLONE_CHILD_SETTID | SIGCHLD) as u64;
    let ptr = &raw mut tid as u64;
    let pid = guest::syscall6(__NR_clone, flags, 0, 0, ptr, 0, 0);
    if pid == 0 {
        let me = syscall3(__NR_getpid, 0, 0, 0) as u32;
        guest::exit((unsafe { (&raw const tid).read_volatile() } == me) as u64);
    }
    let status = guest::wait(pid);
    println!("child saw its tid: {}, the parent's copy: {}", status >> 8 == 1, unsafe {
        (&raw const tid).read_volatile()
    });

    // The child sleeps, then writes; the parent only yields until the byte
    // arrives (the loop's bound turns a hang into a wrong answer).
    let (r, w) = guest::pipe(O_NONBLOCK);
    if guest::fork() == 0 {
        guest::sleep_ms(10);
        guest::write(w, b"x");
        guest::exit(0);
    }
    let woke = (0..1_000_000).any(|_| {
        syscall3(__NR_sched_yield, 0, 0, 0);
        guest::read(r, &mut buf) == 1
    });
    println!("a yielding parent let the sleeper wake: {woke}");
    guest::wait(-1);

    // A pipe holds 64 KiB: a writer that runs ahead of its
    // reader waits (or gets EAGAIN), rather than filling memory.
    let (r, w) = guest::pipe(O_NONBLOCK);
    static BIG: [u8; 1 << 20] = [0; 1 << 20];
    let took = guest::write(w, &BIG);
    let more = guest::write(w, b"x");
    println!(
        "a pipe takes {took}, then {}",
        if -more == EAGAIN as i64 { "EAGAIN" } else { "more" }
    );
    guest::close(r);
    guest::close(w);

    // A vfork child ended by a thread other than its first: its parent
    // goes on.
    let flags = (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64;
    let top = unsafe { (&raw mut STACKS[0]).add(1) } as u64;
    unsafe { guest::spawn(flags, top, null_mut(), null_mut(), vfork_child) };
    let status = guest::wait(-1);
    println!("the vfork parent went on: status {:#x}", status);

    // A vfork child whose first thread leaves by exit while another lives
    // on: its parent goes on then, before the process ends (8 if not).
    unsafe { guest::spawn(flags, top, null_mut(), null_mut(), first_leaves) };
    WENT_ON.store(true, Ordering::Relaxed);
    let status = guest::wait(-1);
    println!("the vfork parent went on at its child's first exit: status {status:#x}");
    // A vfork thread (CLONE_VFORK with CLONE_THREAD): the thread that made
    // it goes on at its exit, not before it ran.
    let flags = (guest::THREAD | CLONE_VFORK) as u64;
    unsafe { guest::spawn(flags, top, null_mut(), null_mut(), runs) };
    println!("a vfork thread's maker went on after it ran: {}", RAN.load(Ordering::Relaxed));

    // A futex in a shared file mapping is one futex in both processes
    // (Python's multiprocessing locks are glibc semaphores in /dev/shm).
    let fd = guest::open(c"data/futex", O_RDWR | O_CREAT) as u64;
    syscall3(__NR_ftruncate, fd, 4096, 0);
    let prot = (PROT_READ | PROT_WRITE) as u64;
    let word = guest::syscall6(__NR_mmap, 0, 4096, prot, MAP_SHARED as u64, fd, 0) as *mut u32;
    let pid = guest::fork();
    if pid == 0 {
        while unsafe { word.read_volatile() } == 0 {
            guest::futex(word, FUTEX_WAIT, 0, 0);
        }
        guest::exit(0);
    }
    guest::sleep_ms(10); // the child waits
    unsafe { word.write_volatile(1) };
    guest::futex(word, FUTEX_WAKE, 1, 0);
    let status = guest::wait(pid);
    println!("a shared futex woke the other process: status {status:#x}");
    rusage();
    refused_waitids();
    0
}

/// wait4 and waitid write the whole struct rusage they are given (checked
/// only that each was written).
fn rusage() {
    let mut usage = [0u64; 18]; // struct rusage: 2 timevals, 14 longs
    for call in [__NR_wait4, __NR_waitid] {
        usage.fill(u64::MAX);
        let pid = guest::fork();
        if pid == 0 {
            guest::exit(0);
        }
        let at = usage.as_mut_ptr() as u64;
        let mut info = [0u64; 16]; // siginfo_t
        let (pid, info) = (pid as u64, info.as_mut_ptr() as u64);
        if call == __NR_wait4 {
            guest::syscall4(call, pid, 0, 0, at);
        } else {
            guest::syscall6(call, P_PID as u64, pid, info, WEXITED as u64, at, 0);
        }
        println!("syscall {call}'s rusage written: {}", !usage.contains(&u64::MAX));
    }
}

/// waitid without WEXITED, or for pid 0 or a negative one, is EINVAL and
/// leaves the child's exit to be waited for.
fn refused_waitids() {
    let pid = guest::fork();
    if pid == 0 {
        guest::exit(9);
    }
    let mut info = [0u64; 16]; // siginfo_t
    let info = info.as_mut_ptr() as u64;
    let exited = (WEXITED | WNOHANG) as u64;
    syscall3(__NR_sched_yield, 0, 0, 0);
    let calls = [(pid as u64, WNOHANG as u64), (0, exited), (1 << 31, exited)]
        .map(|(id, options)| guest::syscall6(__NR_waitid, P_PID as u64, id, info, options, 0, 0));
    println!("waitid without WEXITED, of pid 0, of 2^31: {calls:?}");
    println!("the child's exit then: {:#x}", guest::wait(pid));
}

static mut STACKS: [guest::Stack; 2] = [[0; 2048]; 2];

extern "C" fn vfork_child() {
    guest::thread(unsafe { &raw mut STACKS[1] }, ends_its_process);
    loop {
        syscall3(__NR_sched_yield, 0, 0, 0);
    }
}

extern "C" fn ends_its_process() {
    syscall3(__NR_exit_group, 7, 0, 0);
}

static WENT_ON: AtomicBool = AtomicBool::new(false);

/// Leaves by exit (spawn's), the process left to its second thread.
extern "C" fn first_leaves() {
    guest::thread(unsafe { &raw mut STACKS[1] }, outlives_the_first);
}

/// Ends the process, 7 once the vfork parent went on, 8 if it is still
/// waiting after a second.
extern "C" fn outlives_the_first() {
    for _ in 0..1000 {
        if WENT_ON.load(Ordering::Relaxed) {
            break;
        }
        guest::sleep_ms(1);
    }
    let code = if WENT_ON.load(Ordering::Relaxed) { 7 } else { 8 };
    syscall3(__NR_exit_group, code, 0, 0);
}

static RAN: AtomicBool = AtomicBool::new(false);

extern "C" fn runs() {
    RAN.store(true, Ordering::Relaxed);
}
