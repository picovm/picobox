//! Shared runtime for the test programs: raw Linux syscalls, the entry point,
//! `println!`, and a panic handler. Each program in src/bin/ is a `no_std`
//! static Linux executable, so it runs both natively on the host and in our
//! VM.

#![no_std]

use core::arch::asm;
use core::ffi::CStr;
use core::fmt;
use linux_raw_sys::general::*;

pub use linux_raw_sys::errno;
pub use linux_raw_sys::general as linux;
pub use linux_raw_sys::net;

/// A syscall; the result is a value or -errno, as the kernel returns it.
#[cfg(target_arch = "x86_64")]
pub fn syscall4(nr: u32, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let ret: u64;
    unsafe {
        asm!("syscall", inlateout("rax") nr as u64 => ret, in("rdi") a, in("rsi") b, in("rdx") c,
             in("r10") d, lateout("rcx") _, lateout("r11") _)
    };
    ret as i64
}

#[cfg(target_arch = "aarch64")]
pub fn syscall4(nr: u32, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let ret: u64;
    unsafe {
        asm!("svc #0", in("x8") nr, inlateout("x0") a => ret, in("x1") b, in("x2") c, in("x3") d)
    };
    ret as i64
}

/// # Safety
/// The arguments must be valid for the syscall.
#[cfg(target_arch = "x86_64")]
pub unsafe fn syscall6(nr: u32, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let ret: u64;
    unsafe {
        asm!("syscall", inlateout("rax") nr as u64 => ret, in("rdi") a, in("rsi") b, in("rdx") c,
             in("r10") d, in("r8") e, in("r9") f, lateout("rcx") _, lateout("r11") _)
    };
    ret as i64
}

#[cfg(target_arch = "aarch64")]
pub unsafe fn syscall6(nr: u32, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let ret: u64;
    unsafe {
        asm!("svc #0", in("x8") nr, inlateout("x0") a => ret, in("x1") b, in("x2") c, in("x3") d,
             in("x4") e, in("x5") f)
    };
    ret as i64
}

pub fn syscall3(nr: u32, a: u64, b: u64, c: u64) -> i64 {
    syscall4(nr, a, b, c, 0)
}

pub fn write(fd: u64, buf: &[u8]) -> i64 {
    syscall3(__NR_write, fd, buf.as_ptr() as u64, buf.len() as u64)
}

pub fn read(fd: u64, buf: &mut [u8]) -> i64 {
    syscall3(__NR_read, fd, buf.as_mut_ptr() as u64, buf.len() as u64)
}

pub fn open(path: &CStr, flags: u32) -> i64 {
    syscall3(
        __NR_openat,
        AT_FDCWD as u64,
        path.as_ptr() as u64,
        flags as u64,
    )
}

pub fn close(fd: u64) -> i64 {
    syscall3(__NR_close, fd, 0, 0)
}

/// stat, or lstat with AT_SYMLINK_NOFOLLOW.
pub fn stat(path: &CStr, flags: u32) -> Result<stat, i64> {
    let mut st: stat = unsafe { core::mem::zeroed() };
    let ptr = &mut st as *mut stat as u64;
    let ret = syscall4(
        __NR_newfstatat,
        AT_FDCWD as u64,
        path.as_ptr() as u64,
        ptr,
        flags as u64,
    );
    if ret < 0 { Err(ret) } else { Ok(st) }
}

pub fn exit(code: u64) -> ! {
    syscall3(__NR_exit, code, 0, 0);
    loop {
        core::hint::spin_loop(); // exit does not return
    }
}

pub struct Stdout;

impl fmt::Write for Stdout {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write(1, s.as_bytes());
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::Stdout, $($arg)*);
    }};
}

/// `entry!(main)` makes `fn main() -> u64` the program's entry point; its
/// return value is the exit code.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        /// The initial stack pointer points at argc, then argv.
        #[unsafe(naked)]
        #[unsafe(no_mangle)]
        extern "C" fn _start() -> ! {
            #[cfg(target_arch = "x86_64")]
            core::arch::naked_asm!("mov rdi, rsp", "call {}", sym start);
            #[cfg(target_arch = "aarch64")]
            core::arch::naked_asm!("mov x0, sp", "b {}", sym start);
        }

        extern "C" fn start(sp: *const u64) -> ! {
            $crate::set_args(sp);
            $crate::exit($main())
        }
    };
}

static mut ARGS: *const u64 = core::ptr::null();

#[doc(hidden)]
pub fn set_args(sp: *const u64) {
    unsafe { ARGS = sp };
}

/// The program's arguments.
pub fn args() -> impl Iterator<Item = &'static CStr> {
    let sp = unsafe { ARGS };
    let argc = unsafe { *sp } as usize;
    (1..=argc).map(move |i| unsafe { CStr::from_ptr(*sp.add(i) as *const _) })
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write as _;
    let _ = writeln!(Stdout, "test program {info}");
    exit(101)
}
