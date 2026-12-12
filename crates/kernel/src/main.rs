//! A tiny guest "OS": loads one static Linux program, runs it at EL0, and
//! implements its syscalls.
//!
//! The VMM enters `_start` at EL1 with the MMU off (virtual == physical),
//! with x0/x1 = address/length of the program's ELF file in guest RAM.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::{ptr, slice};

/// Devices our VMM provides: MMIO addresses with no RAM behind them.
const CONSOLE: *mut u8 = worldline_abi::CONSOLE as *mut u8;
const EXIT: *mut u8 = worldline_abi::EXIT as *mut u8;
const PANIC: *mut u8 = worldline_abi::PANIC as *mut u8;

global_asm!(
    r#"
    .section .boot, "ax"        // placed first, at 0x100000 (see .cargo/config.toml)
    .global _start
_start:
    adr     x2, _start          // kernel stack grows down from our image
    mov     sp, x2
    b       kmain               // x0, x1 pass through as arguments

    // Exception vectors: 16 entries of 0x80 bytes, 2 KiB aligned. All of
    // them go to `trap`; handle_trap reads ESR_EL1 to see what happened.
    .balign 0x800
    .global vectors
vectors:
    .rept   16
    b       trap
    .balign 0x80
    .endr

    // Save the registers a Rust function may clobber (x0-x18, x30) as a
    // TrapFrame, handle it in Rust, restore, and return to the program
    // (ELR_EL1 already points past the svc). Rust preserves x19-x29 itself.
trap:
    stp     x0, x1, [sp, #-160]!
    stp     x2, x3, [sp, #16]
    stp     x4, x5, [sp, #32]
    stp     x6, x7, [sp, #48]
    stp     x8, x9, [sp, #64]
    stp     x10, x11, [sp, #80]
    stp     x12, x13, [sp, #96]
    stp     x14, x15, [sp, #112]
    stp     x16, x17, [sp, #128]
    stp     x18, x30, [sp, #144]

    mov     x0, sp
    bl      handle_trap

    ldp     x2, x3, [sp, #16]
    ldp     x4, x5, [sp, #32]
    ldp     x6, x7, [sp, #48]
    ldp     x8, x9, [sp, #64]
    ldp     x10, x11, [sp, #80]
    ldp     x12, x13, [sp, #96]
    ldp     x14, x15, [sp, #112]
    ldp     x16, x17, [sp, #128]
    ldp     x18, x30, [sp, #144]
    ldp     x0, x1, [sp], #160
    eret
"#
);

#[unsafe(no_mangle)]
extern "C" fn kmain(elf: *const u8, elf_len: usize) -> ! {
    unsafe {
        asm!(
            "adr {t}, vectors",
            "msr vbar_el1, {t}",     // exceptions (incl. svc) go to `vectors`
            "msr cpacr_el1, {fpen}", // let the program use FP/SIMD
            "msr cntkctl_el1, xzr",  // no timer/counter access from EL0
            t = out(reg) _,
            fpen = in(reg) 3u64 << 20,
        );
    }

    let elf = unsafe { slice::from_raw_parts(elf, elf_len) };
    let entry = load_elf(elf);

    // The program's stack grows down from where its ELF file sits. Linux
    // starts a program with sp at argc, then argv, envp, and auxv, each
    // NULL-terminated; we give it argc = 0 and empty lists.
    let sp = (elf.as_ptr() as usize - 32) as *mut u64;
    unsafe { ptr::write_bytes(sp, 0, 4) };

    // "Return" to the program at EL0.
    unsafe {
        asm!(
            "msr sp_el0, {sp}",
            "msr elr_el1, {entry}",
            "msr spsr_el1, {spsr}",
            "eret",
            sp = in(reg) sp,
            entry = in(reg) entry,
            spsr = in(reg) 0x3c0u64, // EL0, interrupts masked
            options(noreturn),
        )
    }
}

/// Copy each PT_LOAD segment to its address (physical, since the MMU is off),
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

/// The program's registers x0-x18 and x30, saved by `trap`.
#[repr(C)]
struct TrapFrame {
    x: [u64; 19],
    _x30: u64,
}

#[unsafe(no_mangle)]
extern "C" fn handle_trap(frame: &mut TrapFrame) {
    let esr: u64;
    unsafe { asm!("mrs {}, esr_el1", out(reg) esr) };
    if esr >> 26 != 0x15 {
        panic!("unexpected exception, ESR_EL1={esr:#x}");
    }

    // Linux syscall ABI: number in x8, arguments in x0-x5, result in x0.
    let x = &frame.x;
    frame.x[0] = match x[8] {
        64 => sys_write(x[1] as *const u8, x[2] as usize),
        93 | 94 => sys_exit(x[0]), // exit, exit_group
        _ => -38i64 as u64,        // -ENOSYS
    };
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
