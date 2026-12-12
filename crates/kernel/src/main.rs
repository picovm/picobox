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
use core::{ptr, slice};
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
mod fs;

use arch::TrapFrame;

/// Kernel messages, which are not program output.
macro_rules! log {
    ($($arg:tt)*) => { let _ = writeln!(Log, $($arg)*); };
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
        if i == argc + envc {
            return &[][..];
        }
        let s = unsafe { core::ffi::CStr::from_ptr(next.cast()) }.to_bytes();
        next = next.wrapping_add(s.len() + 1);
        s
    });
    let (argv, envp) = (&strings[..argc], &strings[argc..argc + envc]);

    let file = match find_program(argv[0], envp) {
        Ok(file) => file,
        Err(e) => {
            log!(
                "{}: errno {e}",
                core::str::from_utf8(argv[0]).unwrap_or("?")
            );
            sys_exit(127) // like a shell's "command not found"
        }
    };
    let entry = load_elf(fs::image().data(&file));
    let sp = build_stack(BOOT as usize, argv, envp);
    arch::enter_user(entry, sp)
}

/// The program file for a command, searching PATH if it has no slash.
fn find_program(cmd: &[u8], envp: &[&[u8]]) -> fs::Result<worldline_image::Entry> {
    let is_program = |path: &[u8]| {
        let e = fs::lookup(AT_FDCWD as u64, path, true)?;
        match e.mode & S_IFMT == S_IFREG && e.mode & 0o111 != 0 {
            true => Ok(e),
            false => Err(EACCES),
        }
    };
    if cmd.contains(&b'/') {
        return is_program(cmd);
    }
    let path = envp
        .iter()
        .find_map(|e| e.strip_prefix(b"PATH="))
        .unwrap_or(b"");
    let mut buf = [0u8; 4096];
    for dir in path.split(|&b| b == b':') {
        let len = dir.len() + 1 + cmd.len();
        if len > buf.len() {
            continue;
        }
        buf[..dir.len()].copy_from_slice(dir);
        buf[dir.len()] = b'/';
        buf[dir.len() + 1..len].copy_from_slice(cmd);
        if let Ok(e) = is_program(&buf[..len]) {
            return Ok(e);
        }
    }
    Err(ENOENT)
}

/// Linux starts a program with sp at argc, then argv, envp, and auxv, each
/// NULL-terminated, with the strings above them. Build that below `top`.
fn build_stack(top: usize, argv: &[&[u8]], envp: &[&[u8]]) -> *mut u64 {
    let strings: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum();
    let mut str_at = top - strings;
    let slots = 1 + argv.len() + 1 + envp.len() + 1 + 2; // auxv: just AT_NULL
    let sp = (str_at - slots * 8) & !15;
    let words = unsafe { slice::from_raw_parts_mut(sp as *mut u64, slots) };
    words.fill(0);
    words[0] = argv.len() as u64;
    let ptrs = (1..=argv.len()).chain(argv.len() + 2..argv.len() + 2 + envp.len());
    for (s, slot) in argv.iter().chain(envp).zip(ptrs) {
        unsafe {
            ptr::copy_nonoverlapping(s.as_ptr(), str_at as *mut u8, s.len());
            (str_at as *mut u8).add(s.len()).write(0);
        }
        words[slot] = str_at as u64;
        str_at += s.len() + 1;
    }
    sp as *mut u64
}

/// Copy each PT_LOAD segment to its address (virtual == physical),
/// zero the rest of it (.bss), and return the entry point.
fn load_elf(elf: &[u8]) -> u64 {
    let u16_at = |o: usize| u16::from_le_bytes(elf[o..o + 2].try_into().unwrap());
    let u32_at = |o: usize| u32::from_le_bytes(elf[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(elf[o..o + 8].try_into().unwrap());

    assert!(
        elf.starts_with(b"\x7fELF\x02"),
        "program is not a 64-bit ELF file"
    );
    assert!(
        u16_at(16) == 2,
        "only static, non-PIE programs (ET_EXEC) for now"
    );
    let phoff = u64_at(32) as usize;
    let phentsize = u16_at(54) as usize;
    let phnum = u16_at(56) as usize;

    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if u32_at(ph) != 1 {
            continue; // not PT_LOAD
        }
        let offset = u64_at(ph + 8) as usize;
        let addr = u64_at(ph + 16) as *mut u8;
        let filesz = u64_at(ph + 32) as usize;
        let memsz = u64_at(ph + 40) as usize;
        // A .bss-only segment has filesz 0, and its offset may be past EOF.
        let data = if filesz == 0 {
            &elf[..0]
        } else {
            &elf[offset..offset + filesz]
        };
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), addr, filesz);
            ptr::write_bytes(addr.add(filesz), 0, memsz - filesz);
        }
    }
    u64_at(24) // e_entry
}

/// Called by the arch code for every syscall.
fn syscall(frame: &mut TrapFrame) {
    let [a0, a1, a2, a3, ..] = frame.args();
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
/// and the program may access all of RAM, so there is nothing to check yet.
fn user_bytes(addr: u64, len: usize) -> &'static [u8] {
    unsafe { slice::from_raw_parts(addr as *const u8, len) }
}

fn user_bytes_mut(addr: u64, len: usize) -> &'static mut [u8] {
    unsafe { slice::from_raw_parts_mut(addr as *mut u8, len) }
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

struct Log;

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
