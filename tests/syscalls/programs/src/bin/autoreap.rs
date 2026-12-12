//! A parent ignoring SIGCHLD has its children reaped as they end, as
//! forking daemons rely on. Stop signals are ignored in the VM (logged).

#![no_std]
#![no_main]

use guest::errno::ECHILD;
use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

fn main() -> u64 {
    let child = guest::fork();
    if child == 0 {
        loop {
            syscall3(__NR_pause, 0, 0, 0);
        }
    }
    for sig in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU, SIGKILL] {
        syscall3(__NR_kill, child as u64, sig as u64, 0);
    }
    println!("killed by signal {}", guest::wait(child) & 0x7f);
    let ignoring = [(SIG_IGN, 0, "SIG_IGN"), (SIG_DFL, SA_NOCLDWAIT, "SA_NOCLDWAIT")];
    for (handler, flags, name) in ignoring {
        guest::sigaction(SIGCHLD, handler, flags);
        for _ in 0..3 {
            if guest::fork() == 0 {
                guest::exit(0);
            }
        }
        let waited = syscall4(__NR_wait4, u64::MAX, 0, 0, 0);
        println!("{name}: wait4 gives ECHILD: {}", -waited == ECHILD as i64);
    }
    0
}
