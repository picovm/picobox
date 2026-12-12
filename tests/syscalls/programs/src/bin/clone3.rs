//! clone3, as glibc's pthread_create and posix_spawn call it first: a
//! thread on a stack given as a range (it runs within it), its tid
//! written for the parent and zeroed at its exit (pthread_join's futex);
//! a fork, SIGCHLD its exit signal; a fork with CLONE_CLEAR_SIGHAND
//! (posix_spawn's), whose handlers are the default but for ignored
//! signals, and clone's flags, 32 bits, which can't ask it; a struct too
//! small, and a stack without a size, EINVAL.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{futex, println, syscall3};

guest::entry!(main);

static mut SHARED: u64 = 0;
static mut TID: u32 = 0;
static mut STACK: [u64; 2048] = [0; 2048];
/// Where the thread's stack was, a local's address.
static mut HERE: u64 = 0;

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

extern "C" fn handler(_: i32) {}

/// rt_sigaction: sets `sig`'s handler (if `new` isn't 0), and gives the old.
fn sigaction(sig: u32, new: u64) -> u64 {
    let (act, mut old) = ([new, 0, 0, 0], [0u64; 4]);
    let act = if new == 0 { 0 } else { act.as_ptr() as u64 };
    guest::syscall4(__NR_rt_sigaction, sig as u64, act, old.as_mut_ptr() as u64, 8);
    old[0]
}

extern "C" fn child() {
    let local = 0u8;
    unsafe { HERE = core::hint::black_box(&raw const local) as u64 };
    unsafe { SHARED = 42 };
}

fn main() -> u64 {
    let size = size_of::<clone_args>() as u64;
    let mut args: clone_args = unsafe { core::mem::zeroed() };
    args.flags = (guest::THREAD | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID) as u64;
    (args.parent_tid, args.child_tid) = (&raw mut TID as u64, &raw mut TID as u64);
    (args.stack, args.stack_size) = (&raw mut STACK as u64, size_of::<[u64; 2048]>() as u64);
    let tid = unsafe { guest::spawn3(&args, size, child) };
    loop {
        let t = unsafe { (&raw const TID).read_volatile() };
        if t == 0 {
            break;
        }
        futex(&raw const TID, FUTEX_WAIT, t, 0);
    }
    println!("a thread: {}, joined, shared = {}", tid > 0, unsafe { SHARED });
    let within = (args.stack..args.stack + args.stack_size).contains(&unsafe { HERE });
    println!("on its stack: {within}");

    let mut args: clone_args = unsafe { core::mem::zeroed() };
    args.exit_signal = SIGCHLD as u64;
    let pid = syscall3(__NR_clone3, &raw const args as u64, size, 0);
    if pid == 0 {
        guest::exit(7);
    }
    println!("a fork: exit {}", guest::wait(pid) >> 8);

    sigaction(SIGUSR1, handler as *const () as u64);
    sigaction(SIGUSR2, SIG_IGN);
    args.flags = CLONE_CLEAR_SIGHAND;
    let pid = syscall3(__NR_clone3, &raw const args as u64, size, 0);
    if pid == 0 {
        let reset = sigaction(SIGUSR1, 0) == SIG_DFL;
        let ignored = sigaction(SIGUSR2, 0) == SIG_IGN;
        guest::exit(reset as u64 | (ignored as u64) << 1);
    }
    let kept = sigaction(SIGUSR1, 0) == handler as *const () as u64;
    let status = guest::wait(pid) >> 8;
    println!("CLONE_CLEAR_SIGHAND: reset and ignored {status:#b}, the parent's kept {kept}");
    // clone's flags are 32 bits: bit 32, CLONE_CLEAR_SIGHAND's, is not it.
    let pid = syscall3(__NR_clone, SIGCHLD as u64 | CLONE_CLEAR_SIGHAND, 0, 0);
    if pid == 0 {
        guest::exit((sigaction(SIGUSR1, 0) == handler as *const () as u64) as u64);
    }
    println!("clone with bit 32: the handler kept {}", guest::wait(pid) >> 8 == 1);

    let small = syscall3(__NR_clone3, &raw const args as u64, CLONE_ARGS_SIZE_VER0 as u64 - 1, 0);
    args.stack = &raw mut STACK as u64; // and no size
    let sizeless = syscall3(__NR_clone3, &raw const args as u64, size, 0);
    let einval = |ret: i64| -ret == EINVAL as i64;
    println!("EINVAL: too small {}, a stack without a size {}", einval(small), einval(sizeless));
    0
}
