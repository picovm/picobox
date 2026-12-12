//! Signals: a SIGCHLD handler runs when a child exits, with the signal and
//! the child's pid and status in its siginfo; rt_sigsuspend waits for it,
//! and after the handler the program's mask is back. Asked for, the
//! handler runs on the alternate signal stack (Go's do). Last, a handler
//! writing to a pipe (tokio's self-pipe) runs though its thread waits in a
//! futex, and one runs as its thread wakes from a futex wait. A read of
//! address 0 is a SIGSEGV whose handler can skip it (the JVM's null
//! checks), all registers kept, and a signal after it has its own
//! si_code. kill: a child's handler runs, or by
//! default it ends, killed. A process's threads share its handlers and
//! its group, and a signal for it goes to the thread that doesn't block
//! it, also once its first thread has gone; a fault in one thread ends
//! them all. An undefined instruction (ud2, a compiler's trap) is a
//! SIGILL at it, its handler able to skip it. A child's uid after a
//! setuid is in waitid's siginfo and its SIGCHLD's.

#![no_std]
#![no_main]

use guest::errno::{EAGAIN, EINTR, EINVAL, EPERM, EPIPE, ESRCH};
use guest::linux::*;
use guest::{println, syscall6};

guest::entry!(main);

static mut GOT: [i64; 4] = [0; 4];
static mut CODE: i32 = 0;
static mut UID: i32 = 0;
static mut ALT: [u8; 16384] = [0; 16384];

static mut ON_STACK: bool = false;

/// Whether the handler runs on the alternate stack.
extern "C" fn on_stack(_: i32) {
    let alt = &raw const ALT as usize;
    let local = 0u8;
    unsafe { ON_STACK = (alt..alt + 16384).contains(&(&raw const local as usize)) };
}

extern "C" fn handler(sig: i32, info: *const i32, _uc: *const u8) {
    let here = &raw const sig as usize;
    let alt = &raw const ALT as usize;
    let on_alt = (alt..alt + 16384).contains(&here) as i64;
    // siginfo: si_signo at 0, si_code at 8, si_pid at 16, si_uid at 20,
    // si_status at 24.
    unsafe { GOT = [sig as i64, *info.add(4) as i64, *info.add(6) as i64, on_alt] };
    unsafe { CODE = *info.add(2) };
    unsafe { UID = *info.add(5) };
}

static mut PIPE: (u64, u64) = (0, 0);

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
    let pid = guest::fork();
    if pid == 0 {
        guest::exit(0);
    }
    unsafe { (&raw mut WOKEN).write_volatile(1) };
    guest::futex(&raw const WOKEN, FUTEX_WAKE, 1, 0);
    guest::wait(pid);
}

extern "C" fn wake(_: i32) {
    guest::write(unsafe { PIPE.1 }, b"x");
}

extern "C" fn reader() {
    let mut buf = [0u8; 8];
    let n = guest::read(unsafe { PIPE.0 }, &mut buf);
    unsafe { (&raw mut DONE).write_volatile(n as u32) };
    guest::futex(&raw const DONE, FUTEX_WAKE, 1, 0);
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

extern "C" fn ill(_: i32, info: *const u64, uc: *mut u64) {
    // siginfo: si_code at 8, si_addr at 16; mcontext's rip.
    unsafe {
        FAULT = [*info.add(1) & 0xffff_ffff, (*info.add(2) == *uc.add(5 + 16)) as u64];
        *uc.add(5 + 16) += 2; // past ud2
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

static mut READY: u32 = 0;
/// The thread `by_thread` ran on.
static mut BY: i64 = 0;

extern "C" fn by_thread(_: i32) {
    unsafe { (&raw mut BY).write_volatile(syscall6(__NR_gettid, 0, 0, 0, 0, 0, 0)) };
}

// The second thread of a process whose first blocks SIGUSR1: it sets the
// handler and the group for both, lets SIGUSR1 in, and waits for it; then
// ends the process, 3 if the handler ran here.
extern "C" fn unblocker() {
    guest::sigaction(SIGUSR1, by_thread as *const () as u64, 0);
    syscall6(__NR_setpgid, 0, 0, 0, 0, 0, 0);
    mask(SIG_UNBLOCK, 1 << (SIGUSR1 - 1));
    unsafe { (&raw mut READY).write_volatile(1) };
    guest::futex(&raw const READY, FUTEX_WAKE, 1, 0);
    while unsafe { (&raw const BY).read_volatile() } == 0 {
        syscall6(__NR_pause, 0, 0, 0, 0, 0, 0);
    }
    let me = syscall6(__NR_gettid, 0, 0, 0, 0, 0, 0);
    let code = if unsafe { BY } == me { 3 } else { 4 };
    syscall6(__NR_exit_group, code, 0, 0, 0, 0, 0);
}

extern "C" fn faults() {
    unsafe { core::ptr::read_volatile(core::ptr::null::<u64>()) };
}

/// Return once the parent sleeps in the call it went on to (its /proc
/// stat's state `S`), so what the child does next interrupts that call:
/// a nap alone loses the race on a busy host. In the VM the nap is the
/// order (the parent runs until it blocks), and the state is always `S`.
fn parent_waits() {
    let ten_ms = [0u64, 10_000_000];
    syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    // "/proc/<ppid>/stat", its digits written from the last.
    let mut digits = [0u8; 10];
    let mut at = digits.len();
    let mut ppid = syscall6(__NR_getppid, 0, 0, 0, 0, 0, 0) as u64;
    while ppid > 0 {
        at -= 1;
        digits[at] = b'0' + (ppid % 10) as u8;
        ppid /= 10;
    }
    let mut path = [0u8; 32];
    let parts: [&[u8]; 3] = [b"/proc/", &digits[at..], b"/stat\0"];
    let mut len = 0;
    for part in parts {
        path[len..][..part.len()].copy_from_slice(part);
        len += part.len();
    }
    let path = core::ffi::CStr::from_bytes_until_nul(&path).unwrap();
    loop {
        let mut stat = [0u8; 512];
        let fd = guest::open(path, O_RDONLY) as u64;
        let n = guest::read(fd, &mut stat) as usize;
        guest::close(fd);
        // "pid (comm) S ...": the state follows the name's last ')'.
        let end = stat[..n].iter().rposition(|&b| b == b')').unwrap();
        if stat[end + 2] == b'S' {
            return;
        }
        syscall6(__NR_sched_yield, 0, 0, 0, 0, 0, 0);
    }
}

fn mask(how: u32, set: u64) -> u64 {
    let mut old = 0u64;
    let set_ptr = if how == u32::MAX { 0 } else { &raw const set as u64 };
    let how = if how == u32::MAX { SIG_BLOCK } else { how };
    syscall6(__NR_rt_sigprocmask, how as u64, set_ptr, &raw mut old as u64, 8, 0, 0);
    old
}

fn main() -> u64 {
    let stack = [&raw const ALT as u64, 0, 16384]; // stack_t: sp, flags, size
    syscall6(__NR_sigaltstack, stack.as_ptr() as u64, 0, 0, 0, 0, 0);
    guest::sigaction(SIGCHLD, handler as *const () as u64, SA_SIGINFO | SA_ONSTACK);
    // Blocked until we wait for it, so it can't come too early.
    let chld = 1u64 << (SIGCHLD - 1);
    mask(SIG_BLOCK, chld);
    let pid = guest::fork();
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
    unsafe { PIPE = guest::pipe(0) };
    guest::sigaction(SIGCHLD, wake as *const () as u64, 0);
    mask(SIG_UNBLOCK, chld);
    guest::thread(&raw mut STACK, reader);
    if guest::fork() == 0 {
        guest::exit(0);
    }
    while unsafe { (&raw const DONE).read_volatile() } == 0 {
        guest::futex(&raw const DONE, FUTEX_WAIT, 0, 0);
    }
    println!("the other thread read: {}", unsafe { DONE });

    // Woken from a futex wait with a signal waiting: the handler's first
    // syscall, rt_sigreturn here (Go's handlers), is its own.
    guest::sigaction(SIGCHLD, count as *const () as u64, 0);
    let top = unsafe { (&raw mut STACK2).cast::<u64>().add(2048) } as u64;
    let flags = guest::THREAD | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
    unsafe { guest::spawn(flags as u64, top, &raw mut TID, &raw mut TID, waker) };
    while unsafe { (&raw const WOKEN).read_volatile() } == 0 {
        guest::futex(&raw const WOKEN, FUTEX_WAIT, 0, 0);
    }
    loop {
        let t = unsafe { (&raw const TID).read_volatile() };
        if t == 0 {
            break;
        }
        guest::futex(&raw const TID, FUTEX_WAIT, t, 0);
    }
    println!("handler ran, after the wake: {}", unsafe { CAUGHT });

    guest::sigaction(SIGSEGV, segv as *const () as u64, SA_SIGINFO);
    // While a SIGCHLD waits, blocked: it keeps its own siginfo.
    guest::sigaction(SIGCHLD, handler as *const () as u64, SA_SIGINFO);
    mask(SIG_BLOCK, chld);
    let pid = guest::fork();
    if pid == 0 {
        guest::exit(3);
    }
    guest::wait(pid);
    let got = unsafe { probe() };
    let [code, addr] = unsafe { FAULT };
    println!("SIGSEGV: code {code}, address {addr}, then {}", got == 42 + 0x1234 + 0x5678);
    mask(SIG_UNBLOCK, chld);
    let [sig, from, status, _] = unsafe { GOT };
    println!("then SIGCHLD: signal {sig}, from the child: {}, status {status}", from == pid);
    // A signal sent after the fault has its own si_code, SI_USER, not the
    // fault's.
    guest::sigaction(SIGUSR1, code_of as *const () as u64, SA_SIGINFO);
    let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64;
    syscall6(__NR_kill, me, SIGUSR1 as u64, 0, 0, 0, 0);
    println!("then SIGUSR1: code {}", unsafe { FAULT[0] });

    // kill: a sleeping child, by default, ends; one with a handler runs it.
    guest::sigaction(SIGCHLD, 0, 0);
    let child = |handle: bool| {
        let pid = guest::fork();
        if pid == 0 {
            if handle {
                guest::sigaction(SIGUSR1, usr1 as *const () as u64, 0);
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
    let pid = child(false);
    let alive = syscall6(__NR_kill, pid, 0, 0, 0, 0, 0);
    let r = syscall6(__NR_kill, pid, SIGTERM as u64, 0, 0, 0, 0);
    println!("kill {alive} {r}: status {:#x}", guest::wait(pid as i64));
    let pid = child(true);
    syscall6(__NR_kill, pid, SIGUSR1 as u64, 0, 0, 0, 0);
    println!("kill, handled: status {:#x}", guest::wait(pid as i64));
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
        let pid = guest::fork();
        if pid == 0 {
            guest::thread(&raw mut STACK2, sleeper);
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
        guest::wait(pid)
    };
    println!("killed, its first thread gone: status {:#x}", threads(true));
    println!("killed, through its second thread: status {:#x}", threads(false));

    // A fault with no handler ends only its process, killed by the signal.
    let crash = |code: fn()| {
        let pid = guest::fork();
        if pid == 0 {
            guest::sigaction(SIGSEGV, 0, 0); // the default, as a new program has
            code();
            guest::exit(0);
        }
        guest::wait(pid) & 0x7f // not the core dump bit, which the host's ulimit sets
    };
    let null = || unsafe {
        core::ptr::read_volatile(core::ptr::null::<u64>());
    };
    let divide = || unsafe {
        core::arch::asm!("xor ecx, ecx", "div ecx", out("eax") _, out("ecx") _, out("edx") _);
    };
    println!("crashed: signals {} {}", crash(null), crash(divide));
    // A fault in a second thread ends the whole process, the first too.
    let in_thread = || {
        guest::thread(&raw mut STACK, faults);
        let one = [1u64, 0];
        syscall6(__NR_nanosleep, one.as_ptr() as u64, 0, 0, 0, 0, 0);
    };
    println!("crashed in a second thread: signal {}", crash(in_thread));

    // A child killed: SIGCHLD's siginfo says so, with the signal.
    guest::sigaction(SIGCHLD, handler as *const () as u64, SA_SIGINFO);
    let pid = child(false);
    syscall6(__NR_kill, pid, SIGTERM as u64, 0, 0, 0, 0);
    while syscall6(__NR_wait4, pid, 0, 0, 0, 0, 0) < 0 {}
    let [_, _, killed, _] = unsafe { GOT };
    println!("SIGCHLD of a killed child: code {}, status {killed}", unsafe { CODE });

    // A write to a pipe no one reads: SIGPIPE, which ends the writer by
    // default (`... | head`); ignored, the write is EPIPE.
    guest::sigaction(SIGCHLD, 0, 0);
    let broken = |ignore: bool| {
        let (r, w) = guest::pipe(0);
        guest::close(r);
        let pid = guest::fork();
        if pid == 0 {
            guest::sigaction(SIGPIPE, ignore as u64, 0); // SIG_IGN or SIG_DFL
            let r = guest::write(w, b"x");
            guest::exit((-r == EPIPE as i64) as u64);
        }
        guest::close(w);
        guest::wait(pid)
    };
    println!("SIGPIPE: status {:#x}, ignored {:#x}", broken(false) & 0x7f, broken(true));

    // pselect6 and ppoll wait with the mask they're given: GNU make blocks
    // SIGCHLD but in its wait for a job, which a child's exit ends.
    guest::sigaction(SIGCHLD, handler as *const () as u64, SA_SIGINFO);
    mask(SIG_BLOCK, chld);
    let (r, _) = guest::pipe(0);
    let empty = 0u64;
    let waits = |ppoll: bool| {
        unsafe { GOT = [0; 4] };
        let pid = guest::fork();
        if pid == 0 {
            guest::exit(4);
        }
        let ret = if ppoll {
            let pfd = [r]; // fd, events 0: never ready
            syscall6(__NR_ppoll, pfd.as_ptr() as u64, 1, 0, &raw const empty as u64, 8, 0)
        } else {
            let set = 1u64 << r;
            let sigmask = [&raw const empty as u64, 8];
            let (s, m) = (&raw const set as u64, sigmask.as_ptr() as u64);
            syscall6(__NR_pselect6, r + 1, s, 0, 0, 0, m)
        };
        guest::wait(pid);
        let [sig, _, status, _] = unsafe { GOT };
        (-ret == EINTR as i64, sig, status, mask(u32::MAX, 0) & chld != 0)
    };
    println!("pselect6 with a mask: {:?}; ppoll: {:?}", waits(false), waits(true));

    // Timers: setitimer's SIGALRM ends pause; alarm says what was left;
    // with no handler, an alarm ends its process.
    guest::sigaction(SIGALRM, count as *const () as u64, 0);
    unsafe { CAUGHT = 0 };
    let ten_ms = [0u64, 0, 0, 10_000]; // it_interval, it_value: timevals
    syscall6(__NR_setitimer, ITIMER_REAL as u64, ten_ms.as_ptr() as u64, 0, 0, 0, 0);
    let paused = syscall6(__NR_pause, 0, 0, 0, 0, 0, 0);
    syscall6(__NR_alarm, 5, 0, 0, 0, 0, 0);
    let left = syscall6(__NR_alarm, 0, 0, 0, 0, 0, 0);
    let pid = guest::fork();
    if pid == 0 {
        guest::sigaction(SIGALRM, 0, 0);
        syscall6(__NR_alarm, 1, 0, 0, 0, 0, 0);
        let five = [5u64, 0];
        syscall6(__NR_nanosleep, five.as_ptr() as u64, 0, 0, 0, 0, 0);
        guest::exit(0);
    }
    let alarmed = guest::wait(pid) & 0x7f;
    println!(
        "setitimer: pause EINTR {}, handler ran {}; alarm left {left}; unhandled: signal {alarmed}",
        -paused == EINTR as i64,
        unsafe { CAUGHT }
    );
    // One buffer for the new value and the old: the new is read before the
    // old is written over it, so the timer is armed for 5 s.
    let mut both = [0u64, 0, 5, 0];
    let at = both.as_mut_ptr() as u64;
    syscall6(__NR_setitimer, ITIMER_REAL as u64, at, at, 0, 0, 0);
    let armed = syscall6(__NR_alarm, 0, 0, 0, 0, 0, 0);
    println!("setitimer into its own new value: armed {armed}, old {both:?}");
    // A tv_usec far out of range (Linux: EINVAL) mustn't overflow, nor
    // write the old value; then the timer is disarmed.
    let (huge, mut kept) = ([0u64, 0, 0, u64::MAX], [7u64; 4]);
    let (at, old) = (huge.as_ptr() as u64, kept.as_mut_ptr() as u64);
    let refused = syscall6(__NR_setitimer, ITIMER_REAL as u64, at, old, 0, 0, 0);
    println!("setitimer of a bad tv_usec: {refused}, the old one unwritten {}", kept == [7; 4]);
    let off = [0u64; 4];
    syscall6(__NR_setitimer, ITIMER_REAL as u64, off.as_ptr() as u64, 0, 0, 0, 0);

    // A blocked syscall a handler interrupts: EINTR without SA_RESTART;
    // but a read the child's write made ready returns it, then the handler
    // runs.
    guest::sigaction(SIGCHLD, count as *const () as u64, 0);
    mask(SIG_UNBLOCK, chld);
    let nap = || {
        let ten_ms = [0u64, 10_000_000];
        syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    };
    let interrupted = |write: bool| {
        let (r, w) = guest::pipe(0);
        let pid = guest::fork();
        if pid == 0 {
            parent_waits();
            if write {
                guest::write(w, b"x");
            }
            guest::exit(0);
        }
        let mut buf = [0u8; 1];
        let got = guest::read(r, &mut buf);
        guest::wait(pid);
        guest::close(r);
        guest::close(w);
        got
    };
    let eintr = interrupted(false);
    let ready = interrupted(true);
    let pid = guest::fork();
    if pid == 0 {
        parent_waits();
        guest::exit(0);
    }
    let one = [1u64, 0];
    let slept = syscall6(__NR_nanosleep, one.as_ptr() as u64, 0, 0, 0, 0, 0);
    guest::wait(pid);
    println!(
        "read: EINTR {}; ready, then the handler: {ready}; sleep EINTR {}",
        -eintr == EINTR as i64,
        -slept == EINTR as i64,
    );
    // With SA_RESTART, a read the handler interrupted runs again, and
    // gets what is written after; a poll, a sleep, and a futex wait with a
    // timeout don't: EINTR (the timeout isn't started again).
    guest::sigaction(SIGUSR1, count as *const () as u64, SA_RESTART);
    let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64;
    mask(SIG_BLOCK, chld); // the child's exit mustn't end the wait instead
    let restarted = |wait: &str| {
        unsafe { CAUGHT = 0 };
        let (r, w) = guest::pipe(0);
        let pid = guest::fork();
        if pid == 0 {
            parent_waits();
            syscall6(__NR_kill, me, SIGUSR1 as u64, 0, 0, 0, 0);
            nap();
            guest::write(w, b"x");
            guest::exit(0);
        }
        let pfd = [r | (POLLIN as u64) << 32]; // struct pollfd: fd, events
        let one = [1u64, 0];
        let word = 0u32;
        let got = match wait {
            "futex" => guest::futex(&raw const word, FUTEX_WAIT, 0, one.as_ptr() as u64),
            "read" => guest::read(r, &mut [0u8; 1]),
            "poll" => syscall6(__NR_poll, pfd.as_ptr() as u64, 1, u64::MAX, 0, 0, 0),
            _ => syscall6(__NR_nanosleep, one.as_ptr() as u64, 0, 0, 0, 0, 0),
        };
        let caught = unsafe { CAUGHT } > 0;
        guest::wait(pid);
        guest::close(r);
        guest::close(w);
        (got, caught)
    };
    println!(
        "SA_RESTART: read {:?}, poll {:?}, sleep {:?}, futex {:?}",
        restarted("read"),
        restarted("poll"),
        restarted("sleep"),
        restarted("futex")
    );
    mask(SIG_UNBLOCK, chld);

    // Process groups (dune puts each job in its own and kills it whole),
    // and sigtimedwait (OCaml's Thread.wait_signal).
    let pid = guest::fork();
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
    let killed = guest::wait(pid) & 0x7f;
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
    let pid = guest::fork();
    if pid == 0 {
        const PTRACE_TRACEME: u64 = 0; // <linux/ptrace.h>
        let traced = syscall6(__NR_ptrace, PTRACE_TRACEME, 0, 0, 0, 0, 0);
        guest::exit(traced as u64);
    }
    println!("PTRACE_TRACEME: status {:#x}", guest::wait(pid));
    // sudo's PAM session (pam_limits) asks the session and priority, and
    // sets the priority, and fails if it can't.
    let sid = syscall6(__NR_getsid, 0, 0, 0, 0, 0, 0);
    let priority = syscall6(__NR_getpriority, PRIO_PROCESS as u64, 0, 0, 0, 0, 0);
    // The raw call answers 20 - nice; setting the same nice back is allowed
    // where lowering it isn't (a host run under `nice 19`).
    let nice = 20 - priority;
    let set = syscall6(__NR_setpriority, PRIO_PROCESS as u64, 0, nice as u64, 0, 0, 0);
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

    // Threads: one's handler and group are the other's, and a signal for
    // the process goes to the one that doesn't block it, its first gone.
    let (r, w) = guest::pipe(0);
    let pid = guest::fork();
    if pid == 0 {
        mask(SIG_BLOCK, 1 << (SIGUSR1 - 1));
        guest::thread(&raw mut STACK, unblocker);
        while unsafe { (&raw const READY).read_volatile() } == 0 {
            guest::futex(&raw const READY, FUTEX_WAIT, 0, 0);
        }
        let mut act = [0u64; 4];
        syscall6(__NR_rt_sigaction, SIGUSR1 as u64, 0, act.as_mut_ptr() as u64, 8, 0, 0);
        let me = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0);
        println!(
            "threads: the handler shared {}, the group {}",
            act[0] == by_thread as *const () as u64,
            syscall6(__NR_getpgrp, 0, 0, 0, 0, 0, 0) == me
        );
        guest::write(w, b"r");
        guest::exit(0); // this thread only
    }
    guest::read(r, &mut [0u8; 1]);
    syscall6(__NR_kill, pid as u64, SIGUSR1 as u64, 0, 0, 0, 0);
    println!("a signal for the process, to its other thread: status {:#x}", guest::wait(pid));

    // The alarm is the process's: a fork's child has none, and its parent
    // keeps its own.
    syscall6(__NR_alarm, 50, 0, 0, 0, 0, 0);
    let pid = guest::fork();
    if pid == 0 {
        guest::exit(syscall6(__NR_alarm, 0, 0, 0, 0, 0, 0) as u64);
    }
    let child = guest::wait(pid);
    println!("alarm: the child's {child:#x}, ours {}", syscall6(__NR_alarm, 0, 0, 0, 0, 0, 0));

    // The trap flag set (as a sigreturn can set it too): the next
    // instruction traps, and the process ends, SIGTRAP.
    let pid = guest::fork();
    if pid == 0 {
        unsafe { core::arch::asm!("pushfq", "or qword ptr [rsp], 0x100", "popfq", "nop") };
        guest::exit(0);
    }
    println!("the trap flag set: killed by {}", guest::wait(pid) & 0x7f);
    // The direction flag set at a fault (a sigreturn can set it too): the
    // kernel's copies go forward all the same, and the process ends, SIGSEGV.
    let pid = guest::fork();
    if pid == 0 {
        unsafe { core::arch::asm!("std", "mov rax, [0]", out("rax") _) };
        guest::exit(0);
    }
    println!("the direction flag set at a fault: killed by {}", guest::wait(pid) & 0x7f);
    // A stack pointer that isn't canonical (as a sigreturn can set it):
    // the push is a stack fault, and the process ends, SIGBUS.
    let pid = guest::fork();
    if pid == 0 {
        unsafe { core::arch::asm!("mov rsp, {}", "push rax", in(reg) 0x4141_4141_4141_4141u64) };
        guest::exit(0);
    }
    println!("a stack pointer not canonical: killed by {}", guest::wait(pid) & 0x7f);
    // ud2: SIGILL, ILL_ILLOPN, at the instruction; its handler skips it,
    // and with none the process ends, SIGILL.
    guest::sigaction(SIGILL, ill as *const () as u64, SA_SIGINFO);
    unsafe { core::arch::asm!("ud2") };
    let [code, at_rip] = unsafe { FAULT };
    println!("ud2: SIGILL, code {code}, at the instruction {}", at_rip == 1);
    let pid = guest::fork();
    if pid == 0 {
        guest::sigaction(SIGILL, 0, 0);
        unsafe { core::arch::asm!("ud2") };
        guest::exit(0);
    }
    println!("ud2 with no handler: killed by {}", guest::wait(pid) & 0x7f);

    // An alternate stack whose end is past the address space's is taken;
    // a handler on it ends its process or not (this host's Linux has done
    // both), but not the run (a debug kernel's add overflowed).
    let set = |sp: u64, flags: u64, size: u64| {
        let ss = [sp, flags, size];
        -syscall6(__NR_sigaltstack, ss.as_ptr() as u64, 0, 0, 0, 0, 0)
    };
    let alt = &raw const ALT as u64;
    set(alt, 0, 16384);
    guest::sigaction(SIGUSR2, on_stack as *const () as u64, SA_ONSTACK);
    mask(SIG_UNBLOCK, 1 << (SIGUSR2 - 1));
    let raise = || {
        syscall6(
            __NR_kill,
            syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u64,
            SIGUSR2 as u64,
            0,
            0,
            0,
            0,
        )
    };
    let pid = guest::fork();
    if pid == 0 {
        set(u64::MAX - 4095, 0, 16384);
        raise();
        guest::exit(0);
    }
    guest::wait(pid);
    println!("a stack past the end: the parent goes on");
    // One whose end wraps to 1,284: the frame's address arithmetic wraps
    // too (the FPU state 836 bytes below, at 448, and the frame's 440
    // below that put its sp at 2^64 - 8: a debug kernel's sp + 8
    // overflowed; any top in 1,284..1,348 does, while XSAVE_SIZE is 832),
    // the frame lands where nothing is mapped, and the process ends,
    // SIGSEGV (Linux's would go to a SIGSEGV handler: none here). (Linux
    // refuses a stack smaller than its frame, so not 1,284 bytes at 0.)
    let pid = guest::fork();
    if pid == 0 {
        guest::sigaction(SIGSEGV, 0, 0);
        if set(1284u64.wrapping_sub(65536), 0, 65536) != 0 {
            guest::exit(1);
        }
        raise();
        guest::exit(0);
    }
    println!("a stack that wraps to 1,284: killed by {}", guest::wait(pid) & 0x7f);
    // A forked child keeps it (Rust's and Go's stack-overflow handlers):
    // its handler runs on it.
    let pid = guest::fork();
    if pid == 0 {
        raise();
        guest::exit(unsafe { ON_STACK } as u64);
    }
    println!("a forked child's handler on the stack: {}", guest::wait(pid) >> 8 == 1);

    // A child's uid, its own after a setuid, is in waitid's siginfo and
    // its SIGCHLD's (apt's methods drop to _apt so): 42 as root, else the
    // uid it has.
    let uid = match syscall6(__NR_getuid, 0, 0, 0, 0, 0, 0) {
        0 => 42,
        own => own as u32,
    };
    guest::sigaction(SIGCHLD, handler as *const () as u64, SA_SIGINFO);
    let old = mask(SIG_BLOCK, chld);
    let pid = guest::fork();
    if pid == 0 {
        syscall6(__NR_setuid, uid as u64, 0, 0, 0, 0, 0);
        guest::exit(0);
    }
    let mut info = [0u32; 32]; // siginfo_t: si_uid at 20
    let flags = (WEXITED | WNOWAIT) as u64;
    syscall6(__NR_waitid, P_PID as u64, pid as u64, info.as_mut_ptr() as u64, flags, 0, 0);
    let none = 0u64;
    syscall6(__NR_rt_sigsuspend, &raw const none as u64, 8, 0, 0, 0, 0);
    guest::wait(pid);
    mask(SIG_SETMASK, old);
    let sigchld = unsafe { UID } as u32;
    println!("a setuid child's uid: waitid's {}, SIGCHLD's {}", info[5] == uid, sigchld == uid);
    // setgroups by a user not root: EPERM.
    let pid = guest::fork();
    if pid == 0 {
        syscall6(__NR_setuid, uid as u64, 0, 0, 0, 0, 0);
        let set = syscall6(__NR_setgroups, 0, 0, 0, 0, 0, 0);
        guest::exit((-set == EPERM as i64) as u64);
    }
    println!("setgroups not as root: EPERM {}", guest::wait(pid) >> 8 == 1);
    0
}
