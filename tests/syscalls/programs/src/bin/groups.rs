//! A wait for a process group reaps only a child in it: of two children
//! ended, waitpid(-g) reaps the one in group g, and waitpid(0) the one in
//! the caller's own group, though the other ended first. setsid by a
//! group's leader is EPERM; by a process that leads none, its pid.

#![no_std]
#![no_main]

use guest::errno::EPERM;
use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

/// A child that ends with `code`, in a group of its own if `own_group`
/// (set by both, as a shell does, so neither waits on the other).
fn child(code: u64, own_group: bool) -> i64 {
    let pid = guest::fork();
    if pid == 0 {
        if own_group {
            syscall3(__NR_setpgid, 0, 0, 0);
        }
        guest::exit(code);
    }
    if own_group {
        syscall3(__NR_setpgid, pid as u64, pid as u64, 0);
    }
    pid
}

/// Until `pid` has ended, left unreaped.
fn ended(pid: i64) {
    let mut info = [0u8; 128];
    let flags = (WEXITED | WNOWAIT) as u64;
    syscall6(__NR_waitid, P_PID as u64, pid as u64, info.as_mut_ptr() as u64, flags, 0, 0);
}

/// waitpid(`pid`): the pid reaped and its exit code.
fn waitpid(pid: i64) -> (i64, u32) {
    let mut status = 0u32;
    let reaped = syscall4(__NR_wait4, pid as u64, &raw mut status as u64, 0, 0);
    (reaped, status >> 8)
}

fn main() -> u64 {
    let (mine, other) = (child(1, false), child(2, true));
    ended(mine);
    let (reaped, code) = waitpid(-other);
    println!("waitpid(-g) reaped the child in g: {}, its code {code}", reaped == other);
    let (reaped, code) = waitpid(-1);
    println!("then the other: {}, its code {code}", reaped == mine);
    let (other, mine) = (child(3, true), child(4, false));
    ended(other);
    let (reaped, code) = waitpid(0);
    println!("waitpid(0) reaped the child in my group: {}, its code {code}", reaped == mine);
    let (reaped, code) = waitpid(-1);
    println!("then the other: {}, its code {code}", reaped == other);
    let leader = guest::fork();
    if leader == 0 {
        syscall3(__NR_setpgid, 0, 0, 0);
        let eperm = -syscall3(__NR_setsid, 0, 0, 0) == EPERM as i64;
        println!("setsid by a group's leader: EPERM {eperm}");
        guest::exit(0);
    }
    guest::wait(leader);
    let member = guest::fork();
    if member == 0 {
        let pid = syscall3(__NR_getpid, 0, 0, 0);
        let own = syscall3(__NR_setsid, 0, 0, 0) == pid;
        println!("setsid by a group's member: its pid {own}");
        guest::exit(0);
    }
    guest::wait(member);
    0
}
