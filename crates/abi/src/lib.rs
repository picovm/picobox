//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! Guest physical memory map (virtual == physical: x86-64 runs with an
//! identity map, arm64 with the MMU off):
//!
//! ```text
//! 0x0000_0000  RAM, RAM_SIZE bytes
//!   0x0000_1000  x86-64: identity-map page tables, written by the VMM
//!   0x0010_0000  kernel, a flat binary; its stack grows down from here
//!   0x0080_0000  program file, as-is; the kernel loads it from here
//! 0x4000_0000  CONSOLE: bytes written here (1-8 per write) are output
//! 0x4000_0008  EXIT: the program exited; the byte written is its exit code
//! 0x4000_0010  PANIC: the kernel panicked (after printing why)
//! ```
//!
//! The VMM starts the kernel at `KERNEL_ADDR` with the program file's
//! address and length as the first two arguments (rdi/rsi or x0/x1).

#![no_std]

pub const RAM_SIZE: u64 = 16 << 20;

pub const PAGE_TABLES: u64 = 0x1000;
/// The kernel's link address (see crates/kernel/build.rs).
pub const KERNEL_ADDR: u64 = 0x10_0000;
pub const PROGRAM_ADDR: u64 = 0x80_0000;

/// At 1 GiB, so that page tables can map RAM and MMIO with one entry each.
pub const CONSOLE: u64 = 0x4000_0000;
pub const EXIT: u64 = 0x4000_0008;
pub const PANIC: u64 = 0x4000_0010;
