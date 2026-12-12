//! fork, pipe, and wait4: the child writes to a pipe and exits with a
//! code; the parent reads until EOF (the child's end closes when it exits)
//! and collects the code; a variable both write stays separate, and so
//! does the umask the child sets. Then many
//! short-lived children: their memory must be freed, or the VM runs out.
//! A pipe holds 64 KiB. Then a parent spinning on sched_yield must not keep a sleeping child
//! from waking, and last, a vfork child ended by another of its threads
//! must let its parent go on, and a futex in a shared file mapping wakes a
//! waiter in another process. First, getpgid(0) answers as getpgrp, and FIONREAD on a
//! pipe.

#![no_std]
#![no_main]

use core::ptr::null_mut;
use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

static mut VALUE: u64 = 1;

fn main() -> u64 {
    // uv asks for its group by getpgid(0).
    let group = syscall3(__NR_getpgrp, 0, 0, 0);
    println!("getpgid(0) is getpgrp: {}", syscall3(__NR_getpgid, 0, 0, 0) == group);
    let mut fds = [0u32; 2];
    syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, 0, 0);
    let (r, w) = (fds[0] as u64, fds[1] as u64);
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
    let pid = guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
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
    let mut n = 0;
    loop {
        match guest::read(r, &mut buf[n..]) {
            0 => break,
            got => n += got as usize,
        }
    }
    println!("read {:?}", core::str::from_utf8(&buf[..n]).unwrap());
    println!("parent's value: {}", unsafe { VALUE });
    println!("parent's umask kept: {}", syscall3(__NR_umask, 0o022, 0, 0) == 0o022);
    let mut status = 0u32;
    let waited = guest::syscall6(__NR_wait4, u64::MAX, &mut status as *mut u32 as u64, 0, 0, 0, 0);
    println!("waited for the child: {}, status {:#x}", waited == pid, status);
    let again = guest::syscall6(__NR_wait4, u64::MAX, 0, 0, 0, 0, 0);
    println!("no more children: {}", -again == guest::errno::ECHILD as i64);

    let mut reaped = 0;
    for _ in 0..5000 {
        if guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0) == 0 {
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
    let mut status = 0u32;
    guest::syscall6(__NR_wait4, pid as u64, &raw mut status as u64, 0, 0, 0, 0);
    println!("child saw its tid: {}, the parent's copy: {}", status >> 8 == 1, unsafe {
        (&raw const tid).read_volatile()
    });

    // The child sleeps, then writes; the parent only yields until the byte
    // arrives (the loop's bound turns a hang into a wrong answer).
    syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, O_NONBLOCK as u64, 0);
    let (r, w) = (fds[0] as u64, fds[1] as u64);
    if guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0) == 0 {
        let ten_ms = [0u64, 10_000_000];
        syscall3(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0);
        guest::write(w, b"x");
        guest::exit(0);
    }
    let woke = (0..1_000_000).any(|_| {
        syscall3(__NR_sched_yield, 0, 0, 0);
        guest::read(r, &mut buf) == 1
    });
    println!("a yielding parent let the sleeper wake: {woke}");
    guest::syscall6(__NR_wait4, u64::MAX, 0, 0, 0, 0, 0);

    // A pipe holds 64 KiB, as Linux's: a writer that runs ahead of its
    // reader waits (or gets EAGAIN), rather than filling memory.
    syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, O_NONBLOCK as u64, 0);
    static BIG: [u8; 1 << 20] = [0; 1 << 20];
    let took = guest::write(fds[1] as u64, &BIG);
    let more = guest::write(fds[1] as u64, b"x");
    println!(
        "a pipe takes {took}, then {}",
        if -more == EAGAIN as i64 { "EAGAIN" } else { "more" }
    );
    guest::close(fds[0] as u64);
    guest::close(fds[1] as u64);

    // A vfork child ended by a thread other than its first: its parent
    // goes on (it waited forever).
    let flags = (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64;
    let top = unsafe { (&raw mut STACKS[0]).add(1) } as u64;
    unsafe { guest::spawn(flags, top, null_mut(), null_mut(), vfork_child) };
    let mut status = 0u32;
    guest::syscall6(__NR_wait4, u64::MAX, &raw mut status as u64, 0, 0, 0, 0);
    println!("the vfork parent went on: status {:#x}", status);

    // A futex in a shared file mapping is one futex in both processes: the
    // child waits on it and the parent wakes it (Python's multiprocessing
    // locks are glibc semaphores in /dev/shm so).
    let fd = guest::open(c"data/futex", O_RDWR | O_CREAT) as u64;
    syscall3(__NR_ftruncate, fd, 4096, 0);
    let prot = (PROT_READ | PROT_WRITE) as u64;
    let word = guest::syscall6(__NR_mmap, 0, 4096, prot, MAP_SHARED as u64, fd, 0) as *mut u32;
    let pid = guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        while unsafe { word.read_volatile() } == 0 {
            guest::syscall6(__NR_futex, word as u64, FUTEX_WAIT as u64, 0, 0, 0, 0);
        }
        guest::exit(0);
    }
    let ten_ms = [0u64, 10_000_000];
    syscall3(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0); // the child waits
    unsafe { word.write_volatile(1) };
    guest::syscall6(__NR_futex, word as u64, FUTEX_WAKE as u64, 1, 0, 0, 0);
    guest::syscall6(__NR_wait4, pid as u64, &raw mut status as u64, 0, 0, 0, 0);
    println!("a shared futex woke the other process: status {status:#x}");
    0
}

static mut STACKS: [[u64; 2048]; 2] = [[0; 2048]; 2];

extern "C" fn vfork_child() {
    let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
    let top = unsafe { (&raw mut STACKS[1]).add(1) } as u64;
    unsafe { guest::spawn(flags as u64, top, null_mut(), null_mut(), ends_its_process) };
    loop {
        syscall3(__NR_sched_yield, 0, 0, 0);
    }
}

extern "C" fn ends_its_process() {
    syscall3(__NR_exit_group, 7, 0, 0);
}
