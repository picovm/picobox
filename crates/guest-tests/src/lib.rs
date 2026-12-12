//! Shared runtime for the test programs: raw Linux syscalls, the entry point,
//! and a panic handler. Each program in src/bin/ is a `no_std` static Linux
//! executable, so it runs both natively on the host and in our VM.

#![no_std]

use core::arch::asm;

pub const SYS_WRITE: u64 = 64;
pub const SYS_EXIT: u64 = 93;

pub fn syscall3(nr: u64, a: u64, b: u64, c: u64) -> u64 {
    let ret;
    unsafe { asm!("svc #0", in("x8") nr, inlateout("x0") a => ret, in("x1") b, in("x2") c) };
    ret
}

pub fn write(fd: u64, buf: &[u8]) -> u64 {
    syscall3(SYS_WRITE, fd, buf.as_ptr() as u64, buf.len() as u64)
}

pub fn exit(code: u64) -> ! {
    syscall3(SYS_EXIT, code, 0, 0);
    loop {
        core::hint::spin_loop(); // exit does not return
    }
}

/// `entry!(main)` makes `fn main() -> u64` the program's entry point; its
/// return value is the exit code.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[unsafe(no_mangle)]
        extern "C" fn _start() -> ! {
            $crate::exit($main())
        }
    };
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    write(2, b"test program panicked\n");
    exit(101)
}
