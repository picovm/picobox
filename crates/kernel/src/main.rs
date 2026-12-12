//! A tiny guest "OS": loads one static Linux program, runs it in user mode,
//! and implements its syscalls. Architecture-specific code (entry, traps,
//! entering user mode) is in arch/; the VMM enters `_start` there.

#![no_std]
#![no_main]

use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::{ptr, slice};

/// Devices our VMM provides: MMIO addresses with no RAM behind them.
const CONSOLE: *mut u8 = worldline_abi::CONSOLE as *mut u8;
const EXIT: *mut u8 = worldline_abi::EXIT as *mut u8;
const PANIC: *mut u8 = worldline_abi::PANIC as *mut u8;

#[cfg_attr(target_arch = "x86_64", path = "arch/x86_64.rs")]
#[cfg_attr(target_arch = "aarch64", path = "arch/aarch64.rs")]
mod arch;

use arch::{TrapFrame, nr};

#[unsafe(no_mangle)]
extern "C" fn kmain(elf: *const u8, elf_len: usize) -> ! {
    arch::init();

    let elf = unsafe { slice::from_raw_parts(elf, elf_len) };
    let entry = load_elf(elf);

    // The program's stack grows down from where its ELF file sits. Linux
    // starts a program with sp at argc, then argv, envp, and auxv, each
    // NULL-terminated; we give it argc = 0 and empty lists.
    let sp = (elf.as_ptr() as usize - 32) as *mut u64;
    unsafe { ptr::write_bytes(sp, 0, 4) };

    arch::enter_user(entry, sp)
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
    let [a0, a1, a2, ..] = frame.args();
    let ret = match frame.syscall_nr() {
        nr::WRITE => sys_write(a1 as *const u8, a2 as usize),
        nr::EXIT | nr::EXIT_GROUP => sys_exit(a0),
        _ => -38i64 as u64, // -ENOSYS
    };
    frame.set_ret(ret);
}

/// write(fd, buf, len): every fd goes to the console.
fn sys_write(buf: *const u8, len: usize) -> u64 {
    console_write(unsafe { slice::from_raw_parts(buf, len) });
    len as u64
}

/// exit(code): like Linux, only the low 8 bits of the code count.
fn sys_exit(code: u64) -> ! {
    unsafe { EXIT.write_volatile(code as u8) };
    unreachable_vm_stopped()
}

/// Every MMIO write is a VM exit, so send 8 bytes per write; the VMM
/// prints however many bytes each write carries.
fn console_write(bytes: &[u8]) {
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        unsafe {
            CONSOLE
                .cast::<u64>()
                .write_volatile(u64::from_le_bytes(*word))
        };
    }
    for &b in rest {
        unsafe { CONSOLE.write_volatile(b) };
    }
}

/// After a write to EXIT or PANIC the VMM stops the VM; this never runs.
fn unreachable_vm_stopped() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        console_write(s.as_bytes());
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let _ = writeln!(Console, "\nkernel {info}");
    unsafe { PANIC.write_volatile(0) };
    unreachable_vm_stopped()
}
