//! A SIGCHLD taken by sigtimedwait carries the child's end, as a
//! handler's siginfo does: si_code CLD_EXITED, the child's pid, and its
//! exit code as si_status.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall4};

guest::entry!(main);

/// siginfo's si_code, si_pid and si_status, in its 32-bit words.
const SI_CODE: usize = 2;
const SI_PID: usize = 4;
const SI_STATUS: usize = 6;

fn main() -> u64 {
    let set = 1u64 << (SIGCHLD - 1);
    syscall4(__NR_rt_sigprocmask, SIG_BLOCK as u64, (&raw const set) as u64, 0, 8);
    let child = guest::fork();
    if child == 0 {
        guest::exit(3);
    }
    let mut info = [0i32; 32];
    let set_ptr = (&raw const set) as u64;
    let got = syscall4(__NR_rt_sigtimedwait, set_ptr, info.as_mut_ptr() as u64, 0, 8);
    let (code, pid, status) = (info[SI_CODE], info[SI_PID], info[SI_STATUS]);
    let exited = code == CLD_EXITED as i32;
    let its_pid = pid as i64 == child;
    println!(
        "sigtimedwait: {got}, CLD_EXITED {exited}, the child's pid {its_pid}, si_status {status}"
    );
    guest::wait(child);
    0
}
