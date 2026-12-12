//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! Guest physical memory map:
//!
//! ```text
//! 0x00_0000_0000  RAM, RAM_SIZE bytes
//!   0x0000_1000    the boot page tables, written by the VMM
//!   0x0010_0000    kernel, a flat binary; its stack grows down from here
//!   0x0018_0000    BOOT: boot information, written by the VMM (up to IO_BUF)
//!   0x001c_0000    IO_BUF: what crosses the boundary, IO_BUF_SIZE bytes
//!   0x001f_f000    the kernel's scratch frame (`frame::alloc_user`)
//!   0x0020_0000    the rest: the kernel's (its heap, page frames); the
//!                  heap starts with the frame lists, room for all of RAM
//! 0x40_0000_0000  STDOUT: the length written here (u64) of IO_BUF is the
//!                 program's output (fd 1)
//! 0x40_0000_0008  EXIT: the VM is done; the u64 written is the program's exit
//!                 code, or EXIT_PANIC if the kernel panicked (after logging why)
//! 0x40_0000_0010  LOG: kernel messages, like STDOUT but not the program's
//! 0x40_0000_0018  STDIN: read stdin, at most the u64 written; the VMM puts
//!                 how much it read (u64, 0 at the end), the host's time
//!                 when it came (u64 ns since 1970, or 0 for none), and then
//!                 the bytes in IO_BUF
//! 0x40_0000_0020  NET: a network request (see below) of the u64 written
//!                 bytes in IO_BUF; the VMM puts the answer there
//! 0x40_0000_0028  RELEASE: free frames the host may take back (they read as
//!                 their old data or zero after): the u64 written is how many bytes of their
//!                 addresses (u64s) are in IO_BUF
//! 0x40_0000_0030  STDERR: like STDOUT, for fd 2
//! 0x60_0000_0000  IMAGE: the file system image (worldline-image), read-only
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_ADDR, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.
//!
//! A network request is an op (u32, `NET_*`), a socket (u32), and the op's
//! data; the answer is a result (i64: >= 0, or -errno), the host's time
//! (u64 ns since 1970: the guest's wall clock catches up to it), and the
//! op's data:
//!
//! ```text
//! NET_SOCKET    socket: the type (SOCK_STREAM or SOCK_DGRAM), data: the
//!               family (u32, AF_INET or AF_INET6); result: a new socket
//! NET_CONNECT   data: a sockaddr (connecting waits)
//! NET_SEND      data: a sockaddr's length (u32: 0 for none, to send to the
//!               peer) and the sockaddr, then the bytes; result: how many sent
//! NET_RECV      data: the most to receive (u32); result: how many; data: the
//!               sender's sockaddr's length (u32) and the sockaddr (in
//!               NET_ADDR_SIZE bytes), then the bytes
//! NET_SHUTDOWN  data: how (u32)
//! NET_CLOSE
//! NET_WAIT      data: a timeout (u64 ns, u64::MAX for none), then sockets and
//!               the POLL* events awaited (u32 pairs); result: the ns that
//!               passed; data: each socket's events that came (u32s)
//! ```
//!
//! Sockets are the VMM's host sockets; only connecting waits.
//!
//! Boot information, little-endian: the image's length (u64), the wall
//! clock at boot (u64 ns since 1970), argc (u32), envc (u32), flags (u32,
//! `BOOT_*`), RAM's size (u64 bytes), then argc + envc + 1 NUL-terminated
//! strings: the command, its environment, and its working directory.

#![no_std]

/// RAM unless a run asks for another size (`wl run -m`). The host
/// allocates only what the guest touches, but registering the memory with
/// KVM takes time in proportion to its size (0.16 ms a GiB: a run starts
/// in 6.0 ms with 8 GiB, 4.9 ms with 1 GiB). cargo building tokio or ruff
/// needs more than 1 GiB; Docker sets no limit.
pub const RAM_SIZE: u64 = 8 << 30;

/// The host backs RAM above this with 2 MiB pages, below it with 4 KiB
/// ones: the kernel, its frame lists (10 bytes a frame, the heap's first
/// allocations), and the heap's next 2 MiB touch little of theirs.
pub const fn small_pages(ram: u64) -> u64 {
    (4 << 20) + (ram / 4096 * 10).next_multiple_of(2 << 20)
}

pub const PAGE_TABLES: u64 = 0x1000;
/// The kernel's link address (see crates/kernel/build.rs).
pub const KERNEL_ADDR: u64 = 0x10_0000;
/// Below 2 MiB with the kernel, so that a run touches few of the host's
/// 2 MiB pages, each of which the host zeroes on first touch.
pub const BOOT: u64 = 0x18_0000;
/// Boot flag: fd 0 reads from STDIN; otherwise it is /dev/null.
pub const BOOT_STDIN: u32 = 1;
/// Data goes through memory: a VM exit per write or read, not per 8 bytes.
pub const IO_BUF: u64 = 0x1c_0000;
pub const IO_BUF_SIZE: usize = 64 << 10;

/// MMIO and the image sit far above RAM (256 and 384 GiB), within the
/// kernel's 512 GiB direct map, so RAM can grow.
pub const STDOUT: u64 = 0x40_0000_0000;
pub const EXIT: u64 = 0x40_0000_0008;
pub const LOG: u64 = 0x40_0000_0010;
pub const STDIN: u64 = 0x40_0000_0018;
pub const NET: u64 = 0x40_0000_0020;
pub const RELEASE: u64 = 0x40_0000_0028;
pub const STDERR: u64 = 0x40_0000_0030;
pub const EXIT_PANIC: u64 = 256;

pub const NET_SOCKET: u32 = 1;
pub const NET_CONNECT: u32 = 2;
pub const NET_SEND: u32 = 3;
pub const NET_RECV: u32 = 4;
pub const NET_SHUTDOWN: u32 = 5;
pub const NET_CLOSE: u32 = 6;
pub const NET_WAIT: u32 = 7;
/// A request's op and socket, before the op's data.
pub const NET_REQUEST_HEAD: usize = 8;
/// An answer's result and the host's time, before the op's data.
pub const NET_ANSWER_HEAD: usize = 16;
/// Room for a sockaddr_in6, the largest internet address.
pub const NET_ADDR_SIZE: usize = 28;

pub const IMAGE: u64 = 0x60_0000_0000;

pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
