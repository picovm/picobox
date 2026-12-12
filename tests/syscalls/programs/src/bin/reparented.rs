//! An init that reaps only on the SIGCHLD it waits for, SIGCHLD blocked
//! and taken by sigtimedwait with no timeout, as dumb-init (a common
//! container entrypoint) does. Its child A lives on while A's child B
//! leaves its own child C a zombie as it ends: C, reparented, ended
//! already, must still tell the init with a SIGCHLD, or the init waits
//! for good. Then A is killed, leaving B a zombie: the init reaps both.
//! The init is pid 1 in the VM; on the host, a subreaper, which Linux
//! tells as it tells pid 1.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

const PR_SET_CHILD_SUBREAPER: u64 = 36;

/// Wait for SIGCHLD, then reap every child that has ended: their wait
/// statuses, sorted (the host's order of children isn't the VM's).
fn reap_on_sigchld(set: &u64) -> ([u32; 2], usize) {
    let got = guest::syscall6(__NR_rt_sigtimedwait, set as *const u64 as u64, 0, 0, 8, 0, 0);
    assert!(got == SIGCHLD as i64);
    let mut statuses = [u32::MAX; 2];
    let mut n = 0;
    loop {
        let mut status = 0u32;
        let pid = syscall4(__NR_wait4, u64::MAX, (&raw mut status) as u64, WNOHANG as u64, 0);
        if pid <= 0 {
            break;
        }
        statuses[n] = status;
        n += 1;
    }
    statuses[..n].sort_unstable();
    (statuses, n)
}

fn main() -> u64 {
    if syscall3(__NR_getpid, 0, 0, 0) != 1 {
        syscall3(__NR_prctl, PR_SET_CHILD_SUBREAPER, 1, 0);
    }
    let set = 1u64 << (SIGCHLD - 1);
    syscall4(__NR_rt_sigprocmask, SIG_BLOCK as u64, (&raw const set) as u64, 0, 8);
    let a = guest::fork();
    if a == 0 {
        if guest::fork() == 0 {
            let c = guest::fork();
            if c == 0 {
                guest::exit(3);
            }
            // C ended, left a zombie (WNOWAIT), as B ends.
            let mut info = [0u8; 128];
            let flags = (WEXITED | WNOWAIT) as u64;
            syscall4(__NR_waitid, P_PID as u64, c as u64, info.as_mut_ptr() as u64, flags);
            guest::exit(0);
        }
        loop {
            syscall3(__NR_pause, 0, 0, 0);
        }
    }
    let (statuses, n) = reap_on_sigchld(&set);
    println!("SIGCHLD for the orphan C: reaped {n}, its exit code {}", statuses[0] >> 8);
    syscall3(__NR_kill, a as u64, SIGKILL as u64, 0);
    let (statuses, n) = reap_on_sigchld(&set);
    println!("SIGCHLD for A, killed: reaped {n}, statuses {statuses:?}");
    0
}
