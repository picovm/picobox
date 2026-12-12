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
//! 0x60_0000_0000  DISK: the image's layers (kernook-image), then its
//!                 index, one after another, then
//!                 room for files' new pages, DISK_SIZE bytes in all; the
//!                 VM's own copy, written in place (docs/memory.md)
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
//! little-endian (the heads are `Request` and `Answer`, which `read_head`
//! and `write_head` read and write):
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
//! NET_CONNECT   data: whether not to wait (u32: 1 for a non-blocking
//!               socket's, which may be EINPROGRESS; asked again, EALREADY,
//!               EISCONN, or how it failed), then a sockaddr
//! NET_SEND      data: a sockaddr's length (u32: 0 for none, to send to the
//!               peer) and the sockaddr, then the bytes; result: how many sent
//! NET_RECV      data: the most to receive (u32) and flags (u32: MSG_PEEK,
//!               to leave the bytes, or 0); result: how many; data: the
//!               sender's sockaddr's length (u32) and the sockaddr (in
//!               NET_ADDR_SIZE bytes: NET_RECV_HEAD in all), then the bytes
//! NET_SHUTDOWN  data: how (u32)
//! NET_CLOSE
//! NET_WAIT      data: a timeout (u64 ns, u64::MAX for none), then sockets and
//!               the POLL* events awaited (u32 pairs); result: the ns that
//!               passed; data: each socket's events that came (u32s)
//! ```
//!
//! Sockets are the VMM's host sockets; addresses are Linux's sockaddr_in
//! and sockaddr_in6, which `socket_addr` reads for both sides.
//!
//! Boot information: a `Boot`, then argc + envc + 1 NUL-terminated
//! strings: the command, its environment, and its working directory.

#![no_std]

use core::net::{IpAddr, SocketAddr};

pub const PAGE_SIZE: u64 = 4096;
/// The host's large pages, which back RAM above `small_pages`.
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
/// Where the kernel's frame counts start, then its free list and its
/// heap's frames, after the kernel and the boot block.
pub const HEAP_START: u64 = 2 << 20;
/// The kernel's frame lists' bytes for each frame of RAM: a frame's count
/// (u16), and a free frame's address (u64).
pub const FRAME_LIST_BYTES: u64 = 10;

/// The host backs RAM above this with 2 MiB pages, below it with 4 KiB
/// ones: the kernel, its frame lists, and the heap's next 2 MiB touch
/// little of theirs.
pub const fn small_pages(ram: u64) -> u64 {
    let frame_lists = (ram / PAGE_SIZE * FRAME_LIST_BYTES).next_multiple_of(HUGE_PAGE_SIZE);
    HEAP_START + frame_lists + HUGE_PAGE_SIZE
}

/// The boot page tables, which the VMM writes and the kernel extends: the
/// format of their entries is shared too.
pub const PAGE_TABLES: u64 = 0x1000;
/// A page-table entry's bits, and the entries in a table.
pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
/// Kept in the TLB across CR3 switches (with CR4.PGE): the kernel's half,
/// the same in every address space.
pub const GLOBAL: u64 = 1 << 8;
pub const TABLE_ENTRIES: usize = 512;
/// The kernel's link address (see crates/kernel/build.rs).
pub const KERNEL_ADDR: u64 = 0x10_0000;
/// Below 2 MiB with the kernel, so that a run touches few of the host's
/// 2 MiB pages, each of which the host zeroes on first touch.
pub const BOOT: u64 = 0x18_0000;
/// The boot information's fixed part, at BOOT, written by the VMM.
#[repr(C, packed)]
pub struct Boot {
    /// Where on the disk the image's index is: after its layers, oldest
    /// first, one after another from DISK, each from a page boundary. The
    /// disk's free frames start after the index.
    pub index: u64,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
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

/// The one register, an I/O port. Writing the length (u32, `out`) of a
/// request in IO_BUF asks the VMM for it; when the write completes, the
/// answer is in IO_BUF. A port, not MMIO: KVM hands a port write over
/// without decoding the instruction, a fifth of a call less (the measurements).
pub const CALL: u16 = 0x10;

pub const NET_SOCKET: u32 = 1;
pub const NET_CONNECT: u32 = 2;
pub const NET_SEND: u32 = 3;
pub const NET_RECV: u32 = 4;
pub const NET_SHUTDOWN: u32 = 5;
pub const NET_CLOSE: u32 = 6;
pub const NET_WAIT: u32 = 7;
pub const WRITE: u32 = 8;
pub const READ: u32 = 9;
pub const RELEASE: u32 = 10;
pub const EXIT: u32 = 11;
/// WRITE's streams: the program's fds 1 and 2, and kernel messages.
pub const STDOUT: u32 = 1;
pub const STDERR: u32 = 2;
pub const LOG: u32 = 3;
pub const EXIT_PANIC: u32 = 256;
/// A request's head: what it asks (op) and of what (handle); the op's
/// data follows.
#[repr(C)]
pub struct Request {
    pub op: u32,
    pub handle: u32,
}

/// An answer's head: the result (or -errno) and the host's time; the op's
/// data follows.
#[repr(C)]
pub struct Answer {
    pub result: i64,
    pub time: u64,
}

pub const REQUEST_HEAD: usize = size_of::<Request>();
pub const ANSWER_HEAD: usize = size_of::<Answer>();

/// The head at the start of `buf`.
pub fn read_head<T>(buf: &[u8]) -> T {
    unsafe { buf[..size_of::<T>()].as_ptr().cast::<T>().read_unaligned() }
}

/// Put `head` at the start of `buf`; its data follows.
pub fn write_head<T>(buf: &mut [u8], head: T) {
    unsafe { buf[..size_of::<T>()].as_mut_ptr().cast::<T>().write_unaligned(head) }
}

/// Room for a sockaddr_in6, the largest internet address.
pub const NET_ADDR_SIZE: usize = 28;

/// NET_RECV's answer before its bytes: the sender's sockaddr's length (u32)
/// and the sockaddr.
pub const NET_RECV_HEAD: usize = 4 + NET_ADDR_SIZE;

/// Linux's internet sockaddrs, as programs give them and the NET ops carry
/// them: the family (u16), the port (big-endian) at the same place in
/// both, and the address at its place in each.
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
pub const SIN_PORT: usize = 2;
pub const SIN_ADDR: usize = 4;
pub const SIN6_ADDR: usize = 8;
/// Linux takes no shorter sockaddr_in (and a sockaddr_in6 through its
/// address, without its scope id).
const SOCKADDR_IN_SIZE: usize = 16;

/// What a sockaddr_in or sockaddr_in6 says, or None (another family, or
/// shorter than Linux takes): for the kernel's loopback, the VMM's host
/// sockets, and the host's traces alike.
pub fn socket_addr(sa: &[u8]) -> Option<SocketAddr> {
    let port = u16::from_be_bytes(*sa.get(SIN_PORT..)?.first_chunk()?);
    let ip = match u16::from_le_bytes(*sa.first_chunk()?) {
        AF_INET if sa.len() >= SOCKADDR_IN_SIZE => {
            IpAddr::from(*sa.get(SIN_ADDR..)?.first_chunk::<4>()?)
        }
        AF_INET6 => IpAddr::from(*sa.get(SIN6_ADDR..)?.first_chunk::<16>()?),
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// Far above RAM (384 GiB), within the kernel's 512 GiB direct map, so
/// RAM can grow.
pub const DISK: u64 = 0x60_0000_0000;
/// To the end of the 512 GiB the kernel's direct map covers.
pub const DISK_SIZE: u64 = 128 << 30;

/// The kernel's code and data segment selectors, Linux's: the VMM starts
/// the vCPU in them, and the kernel's GDT has them.
pub const KERNEL_CS: u64 = 0x10;
pub const KERNEL_DS: u64 = 0x18;
/// rflags' bit 1, always set: the VMM starts the vCPU with it, the kernel
/// a program.
pub const RFLAGS_RESERVED: u64 = 1 << 1;

/// The extended state the kernel enables (XCR0: x87, SSE, and AVX), all
/// the guest's CPU has (the VMM's CPUID), and the size of its xsave area:
/// the legacy area and header, 576 bytes, and AVX's 256.
pub const XCR0: u64 = 0b111;
pub const XSAVE_SIZE: usize = 832;

/// The MSRs that syscall uses, which the kernel sets.
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_SFMASK: u32 = 0xc000_0084;
/// The MSRs the kernel sets that a copy of the vCPU must keep (EFER and
/// the FS base are in KVM's special registers).
pub const KERNEL_MSRS: [u32; 3] = [MSR_STAR, MSR_LSTAR, MSR_SFMASK];

pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
