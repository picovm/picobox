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
const CONSOLE: *mut u8 = 0x1000_0000 as *mut u8; // write a byte to print it
const EXIT: *mut u32 = 0x1000_0008 as *mut u32; // write a code to end the VM

global_asm!(
    r#"
    .section .text.boot
    .global _start
_start:
    adr     x2, _start          // kernel stack grows down from our image
    mov     sp, x2
    adr     x2, vectors
    msr     vbar_el1, x2
    mov     x2, #(3 << 20)      // CPACR_EL1.FPEN: let the program use FP/SIMD
    msr     cpacr_el1, x2
    msr     cntkctl_el1, xzr    // no timer/counter access from EL0
    b       kmain               // x0, x1 pass through as arguments

    // Exception vectors: 16 entries of 0x80 bytes, 2 KiB aligned. All of
    // them go to `trap`; handle_trap reads ESR_EL1 to see what happened.
    .balign 0x800
vectors:
    .rept   16
    b       trap
    .balign 0x80
    .endr

    // Save x0-x30 as a TrapFrame, let Rust handle it, restore, and return
    // to the program (ELR_EL1 already points past the svc).
trap:
    sub     sp, sp, #256
    stp     x0, x1, [sp, #0]
    stp     x2, x3, [sp, #16]
    stp     x4, x5, [sp, #32]
    stp     x6, x7, [sp, #48]
    stp     x8, x9, [sp, #64]
    stp     x10, x11, [sp, #80]
    stp     x12, x13, [sp, #96]
    stp     x14, x15, [sp, #112]
    stp     x16, x17, [sp, #128]
    stp     x18, x19, [sp, #144]
    stp     x20, x21, [sp, #160]
    stp     x22, x23, [sp, #176]
    stp     x24, x25, [sp, #192]
    stp     x26, x27, [sp, #208]
    stp     x28, x29, [sp, #224]
    str     x30, [sp, #240]

    mov     x0, sp
    bl      handle_trap

    ldp     x0, x1, [sp, #0]
    ldp     x2, x3, [sp, #16]
    ldp     x4, x5, [sp, #32]
    ldp     x6, x7, [sp, #48]
    ldp     x8, x9, [sp, #64]
    ldp     x10, x11, [sp, #80]
    ldp     x12, x13, [sp, #96]
    ldp     x14, x15, [sp, #112]
    ldp     x16, x17, [sp, #128]
    ldp     x18, x19, [sp, #144]
    ldp     x20, x21, [sp, #160]
    ldp     x22, x23, [sp, #176]
    ldp     x24, x25, [sp, #192]
    ldp     x26, x27, [sp, #208]
    ldp     x28, x29, [sp, #224]
    ldr     x30, [sp, #240]
    add     sp, sp, #256
    eret
"#
);

#[unsafe(no_mangle)]
extern "C" fn kmain(elf: *const u8, elf_len: usize) -> ! {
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

    assert!(elf.starts_with(b"\x7fELF\x02"), "program is not a 64-bit ELF file");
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
        let data = &elf[offset..offset + filesz];
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), addr, filesz);
            ptr::write_bytes(addr.add(filesz), 0, memsz - filesz);
        }
    }
    u64_at(24) // e_entry
}

/// The program's registers x0-x30, saved by `trap`.
#[repr(C)]
struct TrapFrame {
    x: [u64; 31],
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
        93 | 94 => sys_exit(x[0] as u32), // exit, exit_group
        _ => -38i64 as u64,                // -ENOSYS
    };
}

/// write(fd, buf, len): every fd goes to the console.
fn sys_write(buf: *const u8, len: usize) -> u64 {
    let bytes = unsafe { slice::from_raw_parts(buf, len) };
    for &b in bytes {
        putc(b);
    }
    len as u64
}

fn sys_exit(code: u32) -> ! {
    unsafe { EXIT.write_volatile(code) };
    loop {}
}

fn putc(b: u8) {
    unsafe { CONSOLE.write_volatile(b) };
}

struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        s.bytes().for_each(putc);
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let _ = writeln!(Console, "\nkernel {info}");
    sys_exit(255)
}
