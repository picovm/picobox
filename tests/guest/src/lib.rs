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
pub use linux_raw_sys::ioctl;
pub use linux_raw_sys::net;

/// A syscall; the result is a value or -errno, as the kernel returns it.
pub fn syscall4(nr: u32, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let ret: u64;
    unsafe {
        asm!("syscall", inlateout("rax") nr as u64 => ret, in("rdi") a, in("rsi") b, in("rdx") c,
             in("r10") d, lateout("rcx") _, lateout("r11") _)
    };
    ret as i64
}

pub fn syscall6(nr: u32, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let ret: u64;
    unsafe {
        asm!("syscall", inlateout("rax") nr as u64 => ret, in("rdi") a, in("rsi") b, in("rdx") c,
             in("r10") d, in("r8") e, in("r9") f, lateout("rcx") _, lateout("r11") _)
    };
    ret as i64
}

core::arch::global_asm!(
    r#"
    // spawn(flags, stack, ptid, ctid, f): clone a thread that runs f() on
    // stack, then exits. Returns the thread's tid.
    .global spawn
spawn:
    mov     [rsi - 8], r8
    sub     rsi, 16
    mov     r10, rcx
    xor     r8, r8
    mov     eax, 56             // clone
    syscall
    test    rax, rax
    jnz     1f
    call    [rsp + 8]
    xor     edi, edi
    mov     eax, 60             // exit: this thread only
    syscall
1:
    ret
"#
);

unsafe extern "C" {
    pub fn spawn(flags: u64, stack: u64, ptid: *mut u32, ctid: *mut u32, f: extern "C" fn())
    -> i64;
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
    syscall3(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags as u64)
}

pub fn close(fd: u64) -> i64 {
    syscall3(__NR_close, fd, 0, 0)
}

/// stat, or lstat with AT_SYMLINK_NOFOLLOW.
pub fn stat(path: &CStr, flags: u32) -> Result<stat, i64> {
    let mut st: stat = unsafe { core::mem::zeroed() };
    let ptr = &mut st as *mut stat as u64;
    let ret = syscall4(__NR_newfstatat, AT_FDCWD as u64, path.as_ptr() as u64, ptr, flags as u64);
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
            core::arch::naked_asm!("mov rdi, rsp", "call {}", sym start);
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

/// The value of auxv's entry `key`, which follows argv and envp, each
/// NULL-terminated.
pub fn aux(key: u64) -> Option<u64> {
    let sp = unsafe { ARGS };
    let argc = unsafe { *sp } as usize;
    let mut p = unsafe { sp.add(1 + argc + 1) }; // envp
    while unsafe { *p } != 0 {
        p = unsafe { p.add(1) };
    }
    p = unsafe { p.add(1) };
    loop {
        let entry = unsafe { [*p, *p.add(1)] };
        match entry {
            [0, _] => return None,
            [k, value] if k == key => return Some(value),
            _ => p = unsafe { p.add(2) },
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write as _;
    let _ = writeln!(Stdout, "test program {info}");
    exit(101)
}
