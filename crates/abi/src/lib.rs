//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! Guest physical memory map:
//!
//! ```text
//! 0x00_0000_0000  RAM, Boot::memory bytes
//!   0x0000_1000    the boot page tables, written by the VMM
//!   0x0010_0000    kernel, a flat binary; its stack grows down from here
//!   0x0018_0000    BOOT: boot information, written by the VMM (up to IO_BUF)
//!   0x001c_0000    IO_BUF: what crosses the boundary, IO_BUF_SIZE bytes
//!   0x0020_0000    HEAP_START: the rest, the kernel's to lay out
//!                  (docs/memory.md)
//! 0x40_0000_0000  CALL: the one register. Writing the length (u64) of a
//!                 request in IO_BUF asks the VMM for it; when the write
//!                 completes, the answer is in IO_BUF
//! 0x60_0000_0000  IMAGE: the file system image (worldline-image), read-only
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_ADDR, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.
//!
//! A request is an op (u32), a handle (u32: a stream, a socket, or an exit
//! code), and the op's data; the answer is a result (i64: >= 0, or -errno),
//! the host's time (u64 ns since 1970, or 0: the guest's wall clock catches
//! up to it; only READ and the NET ops bring it), and the op's data, all
//! little-endian (`request_head` and `answer_head` read the heads, and
//! `set_request_head` and `set_answer_head` write them):
//!
//! ```text
//! WRITE         handle: STDOUT, STDERR, or LOG; data: the bytes
//! READ          stdin; data: the most to read (u32); result: how many (0
//!               at its end); data: the bytes
//! RELEASE       data: free frames' addresses (u64s), which the host may
//!               take back (they read as their old data or zero after)
//! EXIT          handle: the program's exit code, or EXIT_PANIC if the
//!               kernel panicked (after logging why); the VM is done
//! NET_SOCKET    handle: the type (SOCK_STREAM or SOCK_DGRAM), data: the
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
//! Sockets are the VMM's host sockets.
//!
//! Boot information: a `Boot`, then argc + envc + 1 NUL-terminated
//! strings: the command, its environment, and its working directory.

#![no_std]

pub const PAGE_SIZE: u64 = 4096;
/// The host's large pages, which back RAM above `small_pages`.
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
/// Where the kernel's heap starts, after the kernel and the boot block.
pub const HEAP_START: u64 = 2 << 20;
/// The kernel's frame lists' bytes for each frame of RAM: a free frame's
/// address (u64) and a frame's count (u16). The heap's first allocations.
pub const FRAME_LIST_BYTES: u64 = 10;

/// The host backs RAM above this with 2 MiB pages, below it with 4 KiB
/// ones: the kernel, its frame lists, and the heap's next 2 MiB touch
/// little of theirs.
pub const fn small_pages(ram: u64) -> u64 {
    let frame_lists = (ram / PAGE_SIZE * FRAME_LIST_BYTES).next_multiple_of(HUGE_PAGE_SIZE);
    HEAP_START + frame_lists + HUGE_PAGE_SIZE
}

pub const PAGE_TABLES: u64 = 0x1000;
/// The kernel's link address (see crates/kernel/build.rs).
pub const KERNEL_ADDR: u64 = 0x10_0000;
/// Below 2 MiB with the kernel, so that a run touches few of the host's
/// 2 MiB pages, each of which the host zeroes on first touch.
pub const BOOT: u64 = 0x18_0000;
/// The boot information's fixed part, at BOOT, written by the VMM.
#[repr(C, packed)]
pub struct Boot {
    pub image_len: u64,
    /// The wall clock at boot, in ns since 1970.
    pub wall_ns: u64,
    pub argc: u32,
    pub envc: u32,
    /// Whether fd 0 reads stdin (READ); otherwise it is /dev/null.
    pub stdin: bool,
    /// Whether the kernel sends its log (LOG): only when someone reads it.
    pub log: bool,
    /// RAM, in bytes.
    pub memory: u64,
}
/// Data goes through memory: a VM exit per write or read, not per 8 bytes.
pub const IO_BUF: u64 = 0x1c_0000;
pub const IO_BUF_SIZE: usize = 64 << 10;

/// The register and the image sit far above RAM (256 and 384 GiB),
/// within the kernel's 512 GiB direct map, so RAM can grow.
pub const CALL: u64 = 0x40_0000_0000;

pub const NET_SOCKET: u32 = 1;
pub const NET_CONNECT: u32 = 2;
pub const NET_SEND: u32 = 3;
pub const NET_RECV: u32 = 4;
pub const NET_SHUTDOWN: u32 = 5;
pub const NET_CLOSE: u32 = 6;
pub const NET_WAIT: u32 = 7;
// After the NET ops, which kept their numbers: journals record their
// requests as they were.
pub const WRITE: u32 = 8;
pub const READ: u32 = 9;
pub const RELEASE: u32 = 10;
pub const EXIT: u32 = 11;
/// WRITE's streams: the program's fds 1 and 2, and kernel messages.
pub const STDOUT: u32 = 1;
pub const STDERR: u32 = 2;
pub const LOG: u32 = 3;
pub const EXIT_PANIC: u32 = 256;
/// A request's op and handle, before the op's data.
pub const REQUEST_HEAD: usize = 8;
/// An answer's result and the host's time, before the op's data.
pub const ANSWER_HEAD: usize = 16;

/// A request's op, handle, and data; None if it is shorter than its head.
pub fn request_head(request: &[u8]) -> Option<(u32, u32, &[u8])> {
    let (op, rest) = request.split_first_chunk()?;
    let (handle, data) = rest.split_first_chunk()?;
    Some((u32::from_le_bytes(*op), u32::from_le_bytes(*handle), data))
}

/// Start a request in `buf`: its data follows, at REQUEST_HEAD.
pub fn set_request_head(buf: &mut [u8], op: u32, handle: u32) {
    buf[..4].copy_from_slice(&op.to_le_bytes());
    buf[4..REQUEST_HEAD].copy_from_slice(&handle.to_le_bytes());
}

/// An answer's result, the host's time, and data; None if it is shorter
/// than its head.
pub fn answer_head(answer: &[u8]) -> Option<(i64, u64, &[u8])> {
    let (result, rest) = answer.split_first_chunk()?;
    let (time, data) = rest.split_first_chunk()?;
    Some((i64::from_le_bytes(*result), u64::from_le_bytes(*time), data))
}

/// Start an answer in `buf`: its data follows, at ANSWER_HEAD.
pub fn set_answer_head(buf: &mut [u8], result: i64, time: u64) {
    buf[..8].copy_from_slice(&result.to_le_bytes());
    buf[8..ANSWER_HEAD].copy_from_slice(&time.to_le_bytes());
}
/// Room for a sockaddr_in6, the largest internet address.
pub const NET_ADDR_SIZE: usize = 28;

pub const IMAGE: u64 = 0x60_0000_0000;

/// The kernel's code and data segment selectors, Linux's: the VMM starts
/// the vCPU in them, and the kernel's GDT has them.
pub const KERNEL_CS: u64 = 0x10;
pub const KERNEL_DS: u64 = 0x18;

/// The MSRs that syscall uses, which the kernel sets.
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_SFMASK: u32 = 0xc000_0084;
/// The MSRs the kernel sets that a copy of the vCPU must keep (EFER and
/// the FS base are in KVM's special registers).
pub const KERNEL_MSRS: [u32; 3] = [MSR_STAR, MSR_LSTAR, MSR_SFMASK];

pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
