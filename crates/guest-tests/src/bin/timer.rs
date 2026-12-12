//! Reading the counter would make the program nondeterministic, so the
//! kernel blocks it: this must trap and panic (natively it just works).

#![no_std]
#![no_main]

guest::entry!(main);

fn main() -> u64 {
    let _t: u64;
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) _t) };
    0
}
