//! A sent signal's siginfo: kill's si_code SI_USER (its sender not named
//! here: a known difference from Linux), tgkill's and tkill's SI_TKILL with the sender's pid
//! and uid (glibc's SIGCANCEL handler acts only on SI_TKILL from its own
//! pid: its pthread_cancel). Each is sent here, to this process or
//! thread, and a handler with SA_SIGINFO keeps what its siginfo says; a
//! signal sent by sigtimedwait's taker reads the same.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicI32, AtomicU32, Ordering::SeqCst};
use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

static CODE: AtomicI32 = AtomicI32::new(1);
static PID: AtomicU32 = AtomicU32::new(0);
static UID: AtomicU32 = AtomicU32::new(0);

/// siginfo's si_code, then si_pid and si_uid, in its 32-bit words.
const SI_CODE: usize = 2;
const SI_PID: usize = 4;
const SI_UID: usize = 5;

extern "C" fn keep(_: i32, info: *const i32, _: *const u64) {
    unsafe {
        CODE.store(*info.add(SI_CODE), SeqCst);
        PID.store(*info.add(SI_PID) as u32, SeqCst);
        UID.store(*info.add(SI_UID) as u32, SeqCst);
    }
}

fn show(name: &str, pid: u32, uid: u32) {
    let (code, from, by) = (CODE.load(SeqCst), PID.load(SeqCst), UID.load(SeqCst));
    println!("{name}: si_code {code}, its pid {}, its uid {}", from == pid, by == uid);
}

fn main() -> u64 {
    let pid = syscall3(__NR_getpid, 0, 0, 0) as u32;
    let tid = syscall3(__NR_gettid, 0, 0, 0) as u64;
    let uid = syscall3(__NR_getuid, 0, 0, 0) as u32;
    guest::sigaction(SIGUSR1, keep as *const () as u64, SA_SIGINFO);
    syscall3(__NR_kill, pid as u64, SIGUSR1 as u64, 0);
    println!("kill: si_code {}", CODE.load(SeqCst));
    syscall3(__NR_tgkill, pid as u64, tid, SIGUSR1 as u64);
    show("tgkill", pid, uid);
    syscall3(__NR_tkill, tid, SIGUSR1 as u64, 0);
    show("tkill", pid, uid);

    // Blocked, then taken by sigtimedwait.
    let set = 1u64 << (SIGUSR1 - 1);
    syscall4(__NR_rt_sigprocmask, SIG_BLOCK as u64, (&raw const set) as u64, 0, 8);
    syscall3(__NR_tgkill, pid as u64, tid, SIGUSR1 as u64);
    let mut info = [0i32; 32];
    syscall4(__NR_rt_sigtimedwait, (&raw const set) as u64, info.as_mut_ptr() as u64, 0, 8);
    let (code, from, by) = (info[SI_CODE], info[SI_PID] as u32, info[SI_UID] as u32);
    println!("sigtimedwait: si_code {code}, its pid {}, its uid {}", from == pid, by == uid);
    0
}
