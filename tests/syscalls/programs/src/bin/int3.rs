//! `int3`, a breakpoint (Chrome's IMMEDIATE_CRASH is int3 then ud2): SIGTRAP
//! after the instruction, as Linux's, its handler going on from there;
//! with none, the process ends by SIGTRAP.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};
use guest::linux::*;

guest::entry!(main);

/// The handler's si_code, si_addr, and the rip it would return to.
static CODE: AtomicU64 = AtomicU64::new(0);
static ADDR: AtomicU64 = AtomicU64::new(1);
static RIP: AtomicU64 = AtomicU64::new(0);

extern "C" fn trap(_: i32, info: *const u32, uc: *const u64) {
    CODE.store(unsafe { info.add(2).read() } as u64, SeqCst);
    ADDR.store(unsafe { (info as *const u64).add(2).read() }, SeqCst);
    RIP.store(unsafe { uc.add(5 + 16).read() }, SeqCst); // mcontext's rip
}

fn main() -> u64 {
    guest::sigaction(SIGTRAP, trap as *const () as u64, SA_SIGINFO);
    let after: u64;
    unsafe { core::arch::asm!("int3", "2: lea {}, [rip + 2b]", out(reg) after) };
    let (code, addr) = (CODE.load(SeqCst), ADDR.load(SeqCst));
    let past = RIP.load(SeqCst) == after;
    guest::println!("int3: SIGTRAP si_code {code}, si_addr {addr}, rip past it {past}");
    guest::sigaction(SIGTRAP, 0, 0); // SIG_DFL
    let pid = guest::fork();
    if pid == 0 {
        unsafe { core::arch::asm!("int3") };
        guest::exit(0);
    }
    // The signal alone: whether a core was dumped is the host's setting.
    guest::println!("with no handler: killed by {}", guest::wait(pid) & 0x7f);
    0
}
