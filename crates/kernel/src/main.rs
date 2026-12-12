//! A tiny guest "OS": runs one static Linux program from the file system
//! image in user mode, and implements its syscalls. Architecture-specific
//! code (entry, traps, entering user mode) is in arch/; the VMM enters
//! `_start` there. The VMM's boot information (see worldline-abi) gives the
//! command and its environment.

#![no_std]
#![no_main]
#![allow(non_upper_case_globals)] // linux-raw-sys names, e.g. __NR_read

use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::slice;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use worldline_abi::BOOT;

/// Devices our VMM provides: MMIO addresses with no RAM behind them.
const CONSOLE: *mut u8 = worldline_abi::CONSOLE as *mut u8;
const EXIT: *mut u8 = worldline_abi::EXIT as *mut u8;
const PANIC: *mut u8 = worldline_abi::PANIC as *mut u8;
const LOG: *mut u8 = worldline_abi::LOG as *mut u8;

#[cfg_attr(target_arch = "x86_64", path = "arch/x86_64.rs")]
#[cfg_attr(target_arch = "aarch64", path = "arch/aarch64.rs")]
mod arch;
mod exec;
mod fs;
mod mm;
mod sys;

use arch::TrapFrame;

/// Kernel messages, which are not program output.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::Log, $($arg)*);
    }};
}

#[unsafe(no_mangle)]
extern "C" fn kmain() -> ! {
    arch::init();

    // The boot strings: argc arguments, then envc environment entries.
    let argc = unsafe { ((BOOT + 8) as *const u32).read() } as usize;
    let envc = unsafe { ((BOOT + 12) as *const u32).read() } as usize;
    assert!(argc >= 1 && argc + envc <= 256, "bad boot command");
    let mut next = (BOOT + 16) as *const u8;
    let strings: [&[u8]; 256] = core::array::from_fn(|i| {
        if i >= argc + envc {
            return &[][..];
        }
        let s = unsafe { core::ffi::CStr::from_ptr(next.cast()) }.to_bytes();
        next = next.wrapping_add(s.len() + 1);
        s
    });
    exec::exec(&strings[..argc], &strings[argc..argc + envc])
}

/// Called by the arch code for every syscall.
fn syscall(frame: &mut TrapFrame) {
    let [a0, a1, a2, a3, a4, a5] = frame.args();
    let ret = match frame.syscall_nr() as u32 {
        __NR_read => fs::read(a0, a1, a2),
        __NR_write => fs::write(a0, a1, a2),
        __NR_pread64 => fs::pread64(a0, a1, a2, a3),
        __NR_openat => fs::openat(a0, a1, a2),
        __NR_close => fs::close(a0),
        __NR_lseek => fs::lseek(a0, a1, a2),
        __NR_fstat => fs::fstat(a0, a1),
        __NR_newfstatat => fs::newfstatat(a0, a1, a2, a3),
        __NR_getdents64 => fs::getdents64(a0, a1, a2),
        __NR_readlinkat => fs::readlinkat(a0, a1, a2, a3),
        __NR_faccessat => fs::faccessat(a0, a1, a2),
        __NR_writev => sys::writev(a0, a1, a2),
        __NR_sendfile => fs::sendfile(a0, a1, a2, a3),
        __NR_ioctl => fs::ioctl(a0, a1),
        __NR_fcntl => fs::fcntl(a0, a1, a2),
        __NR_dup => fs::dup(a0, 0),
        __NR_dup3 => fs::dup2(a0, a1),
        __NR_brk => mm::brk(a0),
        __NR_mmap => mm::mmap(a0, a1, a3, a4, a5),
        __NR_munmap | __NR_mprotect | __NR_madvise => Ok(0), // nothing to free or protect yet
        __NR_clock_gettime => sys::clock_gettime(a0, a1),
        __NR_gettimeofday => sys::gettimeofday(a0),
        __NR_uname => sys::uname(a0),
        __NR_rt_sigaction => sys::rt_sigaction(a2, a3),
        __NR_rt_sigprocmask => sys::rt_sigprocmask(a2, a3),
        __NR_getcwd => sys::getcwd(a0),
        __NR_set_tid_address | __NR_getpid | __NR_gettid => Ok(1),
        __NR_getppid => Ok(0),
        __NR_getuid | __NR_geteuid | __NR_getgid | __NR_getegid => Ok(0), // root
        __NR_exit | __NR_exit_group => sys_exit(a0),
        // x86-64's older forms of the calls above.
        #[cfg(target_arch = "x86_64")]
        __NR_open => fs::openat(AT_FDCWD as u64, a0, a1),
        #[cfg(target_arch = "x86_64")]
        __NR_stat => fs::newfstatat(AT_FDCWD as u64, a0, a1, 0),
        #[cfg(target_arch = "x86_64")]
        __NR_lstat => fs::newfstatat(AT_FDCWD as u64, a0, a1, AT_SYMLINK_NOFOLLOW as u64),
        #[cfg(target_arch = "x86_64")]
        __NR_readlink => fs::readlinkat(AT_FDCWD as u64, a0, a1, a2),
        #[cfg(target_arch = "x86_64")]
        __NR_access => fs::faccessat(AT_FDCWD as u64, a0, a1),
        #[cfg(target_arch = "x86_64")]
        __NR_dup2 => fs::dup2(a0, a1),
        #[cfg(target_arch = "x86_64")]
        __NR_time => sys::time(a0),
        #[cfg(target_arch = "x86_64")]
        __NR_arch_prctl => arch::arch_prctl(a0, a1),
        nr => {
            log!("unimplemented syscall {nr}");
            Err(ENOSYS)
        }
    };
    frame.set_ret(ret.unwrap_or_else(|e| -(e as i64) as u64));
}

/// exit(code): like Linux, only the low 8 bits of the code count.
fn sys_exit(code: u64) -> ! {
    unsafe { EXIT.write_volatile(code as u8) };
    unreachable_vm_stopped()
}

/// The program's memory, at an address it passed us. Virtual == physical
/// and the program may access all of RAM, so there is nothing to check yet
/// (an empty range may come with a NULL pointer).
fn user_bytes(addr: u64, len: usize) -> &'static [u8] {
    user_bytes_mut(addr, len)
}

fn user_bytes_mut(addr: u64, len: usize) -> &'static mut [u8] {
    match len {
        0 => &mut [],
        _ => unsafe { slice::from_raw_parts_mut(addr as *mut u8, len) },
    }
}

/// A NUL-terminated path from the program.
fn user_cstr(addr: u64) -> fs::Result<&'static [u8]> {
    let bytes = user_bytes(addr, PATH_MAX as usize);
    let len = bytes.iter().position(|&b| b == 0).ok_or(ENAMETOOLONG)?;
    Ok(&bytes[..len])
}

/// Every MMIO write is a VM exit, so send 8 bytes per write; the VMM
/// prints however many bytes each write carries.
fn mmio_write(reg: *mut u8, bytes: &[u8]) {
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        unsafe { reg.cast::<u64>().write_volatile(u64::from_le_bytes(*word)) };
    }
    for &b in rest {
        unsafe { reg.write_volatile(b) };
    }
}

fn console_write(bytes: &[u8]) {
    mmio_write(CONSOLE, bytes);
}

/// After a write to EXIT or PANIC the VMM stops the VM; this never runs.
fn unreachable_vm_stopped() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

pub struct Log;

impl Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        mmio_write(LOG, s.as_bytes());
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log!("kernel {info}");
    unsafe { PANIC.write_volatile(0) };
    unreachable_vm_stopped()
}
