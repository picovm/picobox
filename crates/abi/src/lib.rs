//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! Guest physical memory map (the guest MMU stays off, so virtual ==
//! physical):
//!
//! ```text
//! 0x0000_0000  RAM, RAM_SIZE bytes
//!   0x0010_0000  kernel, a flat binary
//!   0x0080_0000  program file, as-is; the kernel loads it from here
//! 0x1000_0000  CONSOLE: bytes written here (1-8 per write) are output
//! 0x1000_0008  EXIT: the program exited; the byte written is its exit code
//! 0x1000_0010  PANIC: the kernel panicked (after printing why)
//! ```
//!
//! The VMM starts the kernel at `KERNEL_ADDR` with x0 = `PROGRAM_ADDR` and
//! x1 = the program file's length.

#![no_std]

pub const RAM_SIZE: u64 = 16 << 20;

/// Must match the kernel's link address in `.cargo/config.toml`.
pub const KERNEL_ADDR: u64 = 0x10_0000;
pub const PROGRAM_ADDR: u64 = 0x80_0000;

pub const CONSOLE: u64 = 0x1000_0000;
pub const EXIT: u64 = 0x1000_0008;
pub const PANIC: u64 = 0x1000_0010;
