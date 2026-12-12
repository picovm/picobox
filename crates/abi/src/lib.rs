//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! Guest physical memory map:
//!
//! ```text
//! 0x00_0000_0000  RAM, RAM_SIZE bytes
//!   0x0000_1000    x86-64: the boot page tables, written by the VMM
//!   0x0010_0000    kernel, a flat binary; its stack grows down from here
//!   0x0018_0000    BOOT: boot information, written by the VMM (up to IO_BUF)
//!   0x001c_0000    IO_BUF: what crosses the boundary, IO_BUF_SIZE bytes
//!   0x0020_0000    the rest: the kernel's (its heap, page frames)
//! 0x40_0000_0000  CONSOLE: the length written here (u64) of IO_BUF is output
//! 0x40_0000_0008  EXIT: the VM is done; the u64 written is the program's exit
//!                 code, or EXIT_PANIC if the kernel panicked (after logging why)
//! 0x40_0000_0010  LOG: kernel messages, like CONSOLE but not program output
//! 0x40_0000_0018  READ: read stdin, at most the u64 written; the VMM puts
//!                 how much it read (u64, 0 at the end) and then the bytes
//!                 in IO_BUF
//! 0x60_0000_0000  IMAGE: the file system image (worldline-image), read-only
//! ```
//!
//! On x86-64 the kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_ADDR, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program. (arm64 runs with
//! the MMU off: virtual == physical.)
//!
//! Boot information, little-endian: the image's length (u64), argc (u32),
//! envc (u32), flags (u32, `BOOT_*`), then argc + envc + 1 NUL-terminated
//! strings: the command, its environment, and its working directory.

#![no_std]

/// The host allocates only what the guest touches, but registering the
/// memory with KVM takes time in proportion to its size (1 ms at 4 GiB).
pub const RAM_SIZE: u64 = 1 << 30;

pub const PAGE_TABLES: u64 = 0x1000;
/// The kernel's link address (see crates/kernel/build.rs).
pub const KERNEL_ADDR: u64 = 0x10_0000;
/// Below 2 MiB with the kernel, so that a run touches few of the host's
/// 2 MiB pages, each of which the host zeroes on first touch.
pub const BOOT: u64 = 0x18_0000;
/// Boot flag: log where the kernel's time went, at exit.
pub const BOOT_PROFILE: u32 = 1;
/// Boot flag: fd 0 reads from READ; otherwise it is /dev/null.
pub const BOOT_STDIN: u32 = 2;
/// Data goes through memory: a VM exit per write or read, not per 8 bytes.
pub const IO_BUF: u64 = 0x1c_0000;
pub const IO_BUF_SIZE: usize = 64 << 10;

/// MMIO and the image sit far above RAM (256 and 384 GiB), within the
/// kernel's 512 GiB direct map, so RAM can grow.
pub const CONSOLE: u64 = 0x40_0000_0000;
pub const EXIT: u64 = 0x40_0000_0008;
pub const LOG: u64 = 0x40_0000_0010;
pub const READ: u64 = 0x40_0000_0018;
pub const EXIT_PANIC: u64 = 256;

pub const IMAGE: u64 = 0x60_0000_0000;

pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
