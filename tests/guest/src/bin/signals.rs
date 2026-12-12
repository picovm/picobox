//! Signals: a SIGCHLD handler runs when a child exits, with the signal and
//! the child's pid and status in its siginfo; rt_sigsuspend waits for it,
//! and after the handler the program's mask is back. Asked for, the
//! handler runs on the alternate signal stack (Go's do). Last, a handler
//! writing to a pipe (tokio's self-pipe) runs though its thread waits in a
//! futex, and one runs as its thread wakes from a futex wait. A read of
//! address 0 is a SIGSEGV whose handler can skip it (the JVM's null
//! checks), all registers kept, and a signal after it has its own
//! si_code. kill: a child's handler runs, or by
//! default it ends, killed.

#![no_std]
#![no_main]

use guest::errno::{EAGAIN, EINTR, EINVAL, EPIPE, ESRCH};
use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

static mut GOT: [i64; 4] = [0; 4];
static mut CODE: i32 = 0;
static mut ALT: [u8; 16384] = [0; 16384];

extern "C" fn handler(sig: i32, info: *const i32, _uc: *const u8) {
    let here = &raw const sig as usize;
    let alt = &raw const ALT as usize;
    let on_alt = (alt..alt + 16384).contains(&here) as i64;
    // siginfo: si_signo at 0, si_code at 8, si_pid at 16, si_status at 24.
    unsafe { GOT = [sig as i64, *info.add(4) as i64, *info.add(6) as i64, on_alt] };
    unsafe { CODE = *info.add(2) };
}

static mut PIPE: [u32; 2] = [0; 2];

static mut DONE: u32 = 0;
static mut STACK: [u64; 2048] = [0; 2048];
static mut WOKEN: u32 = 0;
static mut CAUGHT: u32 = 0;
static mut TID: u32 = 0;
static mut STACK2: [u64; 2048] = [0; 2048];

extern "C" fn count(_: i32) {
    unsafe { CAUGHT += 1 };
}

// Wakes the main thread from its futex wait, and makes a SIGCHLD for it
// before it runs again.
extern "C" fn waker() {
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        guest::exit(0);
    }
    unsafe { (&raw mut WOKEN).write_volatile(1) };
    syscall6(__NR_futex, &raw const WOKEN as u64, FUTEX_WAKE as u64, 1, 0, 0, 0);
    syscall6(__NR_wait4, pid as u64, 0, 0, 0, 0, 0);
}

extern "C" fn wake(_: i32) {
    guest::write(unsafe { PIPE[1] } as u64, b"x");
}

extern "C" fn reader() {
    let mut buf = [0u8; 8];
    let n = guest::read(unsafe { PIPE[0] } as u64, &mut buf);
    unsafe { (&raw mut DONE).write_volatile(n as u32) };
    syscall6(__NR_futex, &raw const DONE as u64, FUTEX_WAKE as u64, 1, 0, 0, 0);
}

static mut FAULT: [u64; 2] = [0; 2];

// Reads address 0 with rcx and r11 set (sysret would lose them); the
// handler skips the 8-byte load and sets rax.
core::arch::global_asm!(
    ".global probe",
    "probe:",
    "mov rcx, 0x1234",
    "mov r11, 0x5678",
    "mov rax, qword ptr [0]",
    "add rax, rcx",
    "add rax, r11",
    "ret"
);
unsafe extern "C" {
    fn probe() -> u64;
}

extern "C" fn segv(_: i32, info: *const u64, uc: *mut u64) {
    // siginfo: si_code at 8, si_addr at 16; mcontext's rax and rip.
    unsafe {
        FAULT = [*info.add(1) & 0xffff_ffff, *info.add(2)];
        *uc.add(5 + 13) = 42;
        *uc.add(5 + 16) += 8;
    }
}

/// A signal's si_code, for one sent after a fault.
extern "C" fn code_of(_: i32, info: *const u64, _uc: *mut u64) {
    unsafe { FAULT[0] = *info.add(1) & 0xffff_ffff };
}

extern "C" fn usr1(_: i32) {
    guest::exit(5);
}

// A thread that sleeps, then ends its process: it must be killed first.
extern "C" fn sleeper() {
    let ten = [10u64, 0];
    syscall6(__NR_nanosleep, ten.as_ptr() as u64, 0, 0, 0, 0, 0);
    syscall6(__NR_exit_group, 9, 0, 0, 0, 0, 0);
}

// Where the handler returns: rt_sigreturn.
core::arch::global_asm!(".global restorer", "restorer:", "mov eax, 15", "syscall");
unsafe extern "C" {
    fn restorer();
}

fn mask(how: u32, set: u64) -> u64 {
    let mut old = 0u64;
    let set_ptr = if how == u32::MAX { 0 } else { &raw const set as u64 };
    let how = if how == u32::MAX { SIG_BLOCK } else { how };
    syscall6(__NR_rt_sigprocmask, how as u64, set_ptr, &raw mut old as u64, 8, 0, 0);
    old
}

fn main() -> u64 {
    let (handler, restorer) = (handler as *const () as u64, restorer as *const () as u64);
    let act = [handler, (SA_SIGINFO | SA_ONSTACK | SA_RESTORER) as u64, restorer, 0];
    let stack = [&raw const ALT as u64, 0, 16384]; // stack_t: sp, flags, size
    syscall6(__NR_sigaltstack, stack.as_ptr() as u64, 0, 0, 0, 0, 0);
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    // Blocked until we wait for it, so it can't come too early.
    let chld = 1u64 << (SIGCHLD - 1);
    mask(SIG_BLOCK, chld);
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        guest::exit(7);
    }
    let none = 0u64;
    let r = syscall6(__NR_rt_sigsuspend, &raw const none as u64, 8, 0, 0, 0, 0);
    println!("sigsuspend: {}", -r == EINTR as i64);
    let [sig, from, status, on_alt] = unsafe { GOT };
    println!("handler: signal {sig}, from the child: {}, status {status}", from == pid);
    println!("mask back: {}", mask(u32::MAX, 0) == chld);
    println!("on the alternate stack: {}", on_alt == 1);

    // Another thread waits on the pipe while this one waits in a futex
    // (tokio's runtime): SIGCHLD comes here, and its handler must run.
    syscall6(__NR_pipe2, &raw mut PIPE as u64, 0, 0, 0, 0, 0);
    let act = [wake as *const () as u64, SA_RESTORER as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    mask(SIG_UNBLOCK, chld);
    let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
    let top = unsafe { (&raw mut STACK).cast::<u64>().add(2048) } as u64;
    let (null, f) = (core::ptr::null_mut(), reader as extern "C" fn());
    unsafe { guest::spawn(flags as u64, top, null, null, f) };
    if syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0) == 0 {
        guest::exit(0);
    }
    while unsafe { (&raw const DONE).read_volatile() } == 0 {
        syscall6(__NR_futex, &raw const DONE as u64, FUTEX_WAIT as u64, 0, 0, 0, 0);
    }
    println!("the other thread read: {}", unsafe { DONE });

    // Woken from a futex wait with a signal waiting: the handler's first
    // syscall, rt_sigreturn here (Go's handlers), is its own.
    let act = [count as *const () as u64, SA_RESTORER as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    let top = unsafe { (&raw mut STACK2).cast::<u64>().add(2048) } as u64;
    let flags = flags | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
    unsafe { guest::spawn(flags as u64, top, &raw mut TID, &raw mut TID, waker) };
    while unsafe { (&raw const WOKEN).read_volatile() } == 0 {
        syscall6(__NR_futex, &raw const WOKEN as u64, FUTEX_WAIT as u64, 0, 0, 0, 0);
    }
    loop {
        let t = unsafe { (&raw const TID).read_volatile() };
        if t == 0 {
            break;
        }
        syscall6(__NR_futex, &raw const TID as u64, FUTEX_WAIT as u64, t as u64, 0, 0, 0);
    }
    println!("handler ran, after the wake: {}", unsafe { CAUGHT });

    let act = [segv as *const () as u64, (SA_SIGINFO | SA_RESTORER) as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGSEGV as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    // While a SIGCHLD waits, blocked: it keeps its own siginfo.
    let act = [handler, (SA_SIGINFO | SA_RESTORER) as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    mask(SIG_BLOCK, chld);
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        guest::exit(3);
    }
    syscall6(__NR_wait4, pid as u64, 0, 0, 0, 0, 0);
    let got = unsafe { probe() };
    let [code, addr] = unsafe { FAULT };
    println!("SIGSEGV: code {code}, address {addr}, then {}", got == 42 + 0x1234 + 0x5678);
    mask(SIG_UNBLOCK, chld);
    let [sig, from, status, _] = unsafe { GOT };
    println!("then SIGCHLD: signal {sig}, from the child: {}, status {status}", from == pid);
    // A signal sent after the fault has its own si_code, SI_USER, not the
    // fault's.
    let act = [code_of as *const () as u64, (SA_SIGINFO | SA_RESTORER) as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGUSR1 as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64;
    syscall6(__NR_kill, me, SIGUSR1 as u64, 0, 0, 0, 0);
    println!("then SIGUSR1: code {}", unsafe { FAULT[0] });

    // kill: a sleeping child, by default, ends; one with a handler runs it.
    let act = [0, 0, 0, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    let child = |handle: bool| {
        let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
        if pid == 0 {
            if handle {
                let act = [usr1 as *const () as u64, SA_RESTORER as u64, restorer, 0];
                syscall6(__NR_rt_sigaction, SIGUSR1 as u64, act.as_ptr() as u64, 0, 8, 0, 0);
            }
            let ten = [10u64, 0];
            syscall6(__NR_nanosleep, ten.as_ptr() as u64, 0, 0, 0, 0, 0);
            guest::exit(9); // not killed
        }
        // Let it run up to its sleep.
        let ms = [0u64, 10_000_000];
        syscall6(__NR_nanosleep, ms.as_ptr() as u64, 0, 0, 0, 0, 0);
        pid as u64
    };
    let status = |pid: u64| {
        let mut status = 0u32;
        syscall6(__NR_wait4, pid, &raw mut status as u64, 0, 0, 0, 0);
        status
    };
    let pid = child(false);
    let alive = syscall6(__NR_kill, pid, 0, 0, 0, 0, 0);
    let r = syscall6(__NR_kill, pid, SIGTERM as u64, 0, 0, 0, 0);
    println!("kill {alive} {r}: status {:#x}", status(pid));
    let pid = child(true);
    syscall6(__NR_kill, pid, SIGUSR1 as u64, 0, 0, 0, 0);
    println!("kill, handled: status {:#x}", status(pid));
    let gone = syscall6(__NR_kill, pid, 0, 0, 0, 0, 0);
    println!("kill of a reaped child: ESRCH {}", -gone == ESRCH as i64);
    // A signal past 64: EINVAL, to a process or a thread.
    let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64;
    let bad = [
        syscall6(__NR_kill, me, 65, 0, 0, 0, 0),
        syscall6(__NR_tkill, me, 65, 0, 0, 0, 0),
        syscall6(__NR_tgkill, me, me, 65, 0, 0, 0),
    ];
    println!("signal 65: EINVAL {}", bad.iter().all(|&r| -r == EINVAL as i64));

    // A process of two threads, killed: once its first has exited, and
    // through its second while the first sleeps with the signal blocked.
    let threads = |leader_exits: bool| {
        let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
        if pid == 0 {
            let top = unsafe { (&raw mut STACK2).cast::<u64>().add(2048) } as u64;
            let (null, f) = (core::ptr::null_mut(), sleeper as extern "C" fn());
            let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
            unsafe { guest::spawn(flags as u64, top, null, null, f) };
            if leader_exits {
                syscall6(__NR_exit, 0, 0, 0, 0, 0, 0);
            }
            mask(SIG_BLOCK, 1 << (SIGTERM - 1));
            let twenty = [20u64, 0];
            syscall6(__NR_nanosleep, twenty.as_ptr() as u64, 0, 0, 0, 0, 0);
            guest::exit(8);
        }
        let ms = [0u64, 10_000_000];
        syscall6(__NR_nanosleep, ms.as_ptr() as u64, 0, 0, 0, 0, 0);
        syscall6(__NR_kill, pid as u64, SIGTERM as u64, 0, 0, 0, 0);
        status(pid as u64)
    };
    println!("killed, its first thread gone: status {:#x}", threads(true));
    println!("killed, through its second thread: status {:#x}", threads(false));

    // A fault with no handler ends only its process, killed by the signal.
    let crash = |code: fn()| {
        let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
        if pid == 0 {
            let act = [0u64, 0, 0, 0]; // the default, as a new program has
            syscall6(__NR_rt_sigaction, SIGSEGV as u64, act.as_ptr() as u64, 0, 8, 0, 0);
            code();
            guest::exit(0);
        }
        status(pid as u64) & 0x7f // not the core dump bit, which the host's ulimit sets
    };
    let null = || unsafe {
        core::ptr::read_volatile(core::ptr::null::<u64>());
    };
    let divide = || unsafe {
        core::arch::asm!("xor ecx, ecx", "div ecx", out("eax") _, out("ecx") _, out("edx") _)
    };
    println!("crashed: signals {} {}", crash(null), crash(divide));

    // A child killed: SIGCHLD's siginfo says so, with the signal.
    let act = [handler as *const () as u64, (SA_SIGINFO | SA_RESTORER) as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    let pid = child(false);
    syscall6(__NR_kill, pid, SIGTERM as u64, 0, 0, 0, 0);
    while syscall6(__NR_wait4, pid, 0, 0, 0, 0, 0) < 0 {}
    let [_, _, killed, _] = unsafe { GOT };
    println!("SIGCHLD of a killed child: code {}, status {killed}", unsafe { CODE });

    // A write to a pipe no one reads: SIGPIPE, which ends the writer by
    // default (`... | head`); ignored, the write is EPIPE.
    let act = [0u64, 0, 0, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    let broken = |ignore: bool| {
        let mut fds = [0u32; 2];
        syscall6(__NR_pipe2, fds.as_mut_ptr() as u64, 0, 0, 0, 0, 0);
        guest::close(fds[0] as u64);
        let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
        if pid == 0 {
            let act = [ignore as u64, 0, 0, 0]; // SIG_IGN or SIG_DFL
            syscall6(__NR_rt_sigaction, SIGPIPE as u64, act.as_ptr() as u64, 0, 8, 0, 0);
            let r = guest::write(fds[1] as u64, b"x");
            guest::exit((-r == EPIPE as i64) as u64);
        }
        guest::close(fds[1] as u64);
        status(pid as u64)
    };
    println!("SIGPIPE: status {:#x}, ignored {:#x}", broken(false) & 0x7f, broken(true));

    // pselect6 and ppoll wait with the mask they're given: GNU make blocks
    // SIGCHLD but in its wait for a job, which a child's exit ends.
    let act = [handler, (SA_SIGINFO | SA_RESTORER) as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    mask(SIG_BLOCK, chld);
    let mut fds = [0u32; 2];
    syscall6(__NR_pipe2, fds.as_mut_ptr() as u64, 0, 0, 0, 0, 0);
    let empty = 0u64;
    let waits = |ppoll: bool| {
        unsafe { GOT = [0; 4] };
        let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
        if pid == 0 {
            guest::exit(4);
        }
        let r = if ppoll {
            let pfd = [fds[0] as u64]; // fd, events 0: never ready
            syscall6(__NR_ppoll, pfd.as_ptr() as u64, 1, 0, &raw const empty as u64, 8, 0)
        } else {
            let set = 1u64 << fds[0];
            let sigmask = [&raw const empty as u64, 8];
            let (s, m) = (&raw const set as u64, sigmask.as_ptr() as u64);
            syscall6(__NR_pselect6, fds[0] as u64 + 1, s, 0, 0, 0, m)
        };
        syscall6(__NR_wait4, pid as u64, 0, 0, 0, 0, 0);
        let [sig, _, status, _] = unsafe { GOT };
        (-r == EINTR as i64, sig, status, mask(u32::MAX, 0) & chld != 0)
    };
    println!("pselect6 with a mask: {:?}; ppoll: {:?}", waits(false), waits(true));

    // Timers: setitimer's SIGALRM ends pause; alarm says what was left;
    // with no handler, an alarm ends its process.
    let act = [count as *const () as u64, SA_RESTORER as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGALRM as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    unsafe { CAUGHT = 0 };
    let ten_ms = [0u64, 0, 0, 10_000]; // it_interval, it_value: timevals
    syscall6(__NR_setitimer, ITIMER_REAL as u64, ten_ms.as_ptr() as u64, 0, 0, 0, 0);
    let paused = syscall6(__NR_pause, 0, 0, 0, 0, 0, 0);
    syscall6(__NR_alarm, 5, 0, 0, 0, 0, 0);
    let left = syscall6(__NR_alarm, 0, 0, 0, 0, 0, 0);
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        let act = [0u64, 0, 0, 0];
        syscall6(__NR_rt_sigaction, SIGALRM as u64, act.as_ptr() as u64, 0, 8, 0, 0);
        syscall6(__NR_alarm, 1, 0, 0, 0, 0, 0);
        let five = [5u64, 0];
        syscall6(__NR_nanosleep, five.as_ptr() as u64, 0, 0, 0, 0, 0);
        guest::exit(0);
    }
    let alarmed = status(pid as u64) & 0x7f;
    println!(
        "setitimer: pause EINTR {}, handler ran {}; alarm left {left}; unhandled: signal {alarmed}",
        -paused == EINTR as i64,
        unsafe { CAUGHT }
    );
    // A tv_usec far out of range (Linux: EINVAL) mustn't overflow; then
    // the timer is disarmed.
    let huge = [0u64, 0, 0, u64::MAX];
    syscall6(__NR_setitimer, ITIMER_REAL as u64, huge.as_ptr() as u64, 0, 0, 0, 0);
    let off = [0u64; 4];
    syscall6(__NR_setitimer, ITIMER_REAL as u64, off.as_ptr() as u64, 0, 0, 0, 0);

    // A blocked syscall a handler interrupts: EINTR without SA_RESTART;
    // but a read the child's write made ready returns it, then the handler
    // runs; a sleep tells what was left.
    let act = [count as *const () as u64, SA_RESTORER as u64, restorer, 0];
    syscall6(__NR_rt_sigaction, SIGCHLD as u64, act.as_ptr() as u64, 0, 8, 0, 0);
    mask(SIG_UNBLOCK, chld);
    let nap = || {
        let ten_ms = [0u64, 10_000_000];
        syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    };
    let interrupted = |write: bool| {
        let mut fds = [0u32; 2];
        syscall6(__NR_pipe2, fds.as_mut_ptr() as u64, 0, 0, 0, 0, 0);
        let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
        if pid == 0 {
            nap(); // the parent blocked first
            if write {
                guest::write(fds[1] as u64, b"x");
            }
            guest::exit(0);
        }
        let mut buf = [0u8; 1];
        let r = guest::read(fds[0] as u64, &mut buf);
        syscall6(__NR_wait4, pid as u64, 0, 0, 0, 0, 0);
        guest::close(fds[0] as u64);
        guest::close(fds[1] as u64);
        r
    };
    let eintr = interrupted(false);
    let ready = interrupted(true);
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        nap();
        guest::exit(0);
    }
    let one = [1u64, 0];
    let slept = syscall6(__NR_nanosleep, one.as_ptr() as u64, 0, 0, 0, 0, 0);
    syscall6(__NR_wait4, pid as u64, 0, 0, 0, 0, 0);
    println!(
        "read: EINTR {}; ready, then the handler: {ready}; sleep EINTR {}",
        -eintr == EINTR as i64,
        -slept == EINTR as i64,
    );

    // Process groups (dune puts each job in its own and kills it whole),
    // and sigtimedwait (OCaml's Thread.wait_signal).
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        syscall6(__NR_setpgid, 0, 0, 0, 0, 0, 0);
        let ten = [10u64, 0];
        syscall6(__NR_nanosleep, ten.as_ptr() as u64, 0, 0, 0, 0, 0);
        guest::exit(0);
    }
    syscall6(__NR_setpgid, pid as u64, pid as u64, 0, 0, 0, 0); // both, as shells do: no race
    let group = syscall6(__NR_getpgid, pid as u64, 0, 0, 0, 0, 0);
    let mine = syscall6(__NR_getpgid, 0, 0, 0, 0, 0, 0);
    syscall6(__NR_kill, (-pid) as u64, SIGTERM as u64, 0, 0, 0, 0);
    let killed = status(pid as u64) & 0x7f;
    let none = syscall6(__NR_kill, (-999_999i64) as u64, 0, 0, 0, 0, 0);
    println!(
        "process group: its own {}, not ours {}, killed whole: {killed}, none: ESRCH {}",
        group == pid,
        mine != pid,
        -none == ESRCH as i64
    );
    // An anti-debugging check (Terminal-Bench's vulnerable-secret) asks to
    // be traced, which succeeds with no tracer. In a child, which exits at
    // once: natively, its parent (this) traces it then.
    let pid = syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        const PTRACE_TRACEME: u64 = 0; // <linux/ptrace.h>
        let traced = syscall6(__NR_ptrace, PTRACE_TRACEME, 0, 0, 0, 0, 0);
        guest::exit(traced as u64);
    }
    println!("PTRACE_TRACEME: status {:#x}", status(pid as u64));
    // sudo's PAM session (pam_limits) asks the session and priority, and
    // sets the priority, and fails if it can't.
    let sid = syscall6(__NR_getsid, 0, 0, 0, 0, 0, 0);
    let priority = syscall6(__NR_getpriority, PRIO_PROCESS as u64, 0, 0, 0, 0, 0);
    let set = syscall6(__NR_setpriority, PRIO_PROCESS as u64, 0, 0, 0, 0, 0);
    println!("getsid {}, getpriority {}, setpriority {set}", sid > 0, (1..=40).contains(&priority));
    let usr2 = 1u64 << (SIGUSR2 - 1);
    mask(SIG_BLOCK, usr2);
    let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64;
    syscall6(__NR_kill, me, SIGUSR2 as u64, 0, 0, 0, 0);
    let mut info = [0u64; 16];
    let zero = [0u64, 0];
    let (set, inf, tmo) = (&raw const usr2 as u64, info.as_mut_ptr() as u64, zero.as_ptr() as u64);
    let got = syscall6(__NR_rt_sigtimedwait, set, inf, tmo, 8, 0, 0);
    let again = syscall6(__NR_rt_sigtimedwait, set, inf, tmo, 8, 0, 0);
    println!(
        "sigtimedwait: {got}, si_signo {}; again: EAGAIN {}",
        info[0] as u32,
        -again == EAGAIN as i64
    );
    // A signal ignored by default but blocked waits, not dropped.
    let winch = 1u64 << (SIGWINCH - 1);
    mask(SIG_BLOCK, winch);
    syscall6(__NR_kill, me, SIGWINCH as u64, 0, 0, 0, 0);
    let w = &raw const winch as u64;
    let kept = syscall6(__NR_rt_sigtimedwait, w, inf, tmo, 8, 0, 0);
    println!("blocked SIGWINCH kept: {}", kept == SIGWINCH as i64);
    0
}
