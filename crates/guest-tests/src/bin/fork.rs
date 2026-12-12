//! fork, pipe, and wait4: the child writes to a pipe and exits with a
//! code; the parent reads until EOF (the child's end closes when it exits)
//! and collects the code. Then many short-lived children: their memory
//! must be freed, or the VM runs out. Then many short-lived children: their memory
//! must be freed, or the VM runs out.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

fn main() -> u64 {
    let mut fds = [0u32; 2];
    syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, 0, 0);
    let (r, w) = (fds[0] as u64, fds[1] as u64);
    let pid = unsafe { guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0) };
    if pid == 0 {
        guest::close(r);
        guest::write(w, b"from the child");
        guest::exit(7);
    }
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
    let mut status = 0u32;
    let waited = unsafe {
        guest::syscall6(
            __NR_wait4,
            u64::MAX,
            &mut status as *mut u32 as u64,
            0,
            0,
            0,
            0,
        )
    };
    println!(
        "waited for the child: {}, status {:#x}",
        waited == pid,
        status
    );
    let again = unsafe { guest::syscall6(__NR_wait4, u64::MAX, 0, 0, 0, 0, 0) };
    println!(
        "no more children: {}",
        -again == guest::errno::ECHILD as i64
    );

    let mut reaped = 0;
    for _ in 0..5000 {
        if unsafe { guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0) } == 0 {
            guest::exit(0);
        }
        reaped += (unsafe { guest::syscall6(__NR_wait4, u64::MAX, 0, 0, 0, 0, 0) } > 0) as u32;
    }
    println!("reaped {reaped}");
    0
}
