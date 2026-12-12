//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! Guest physical memory map:
//!
//! ```text
//! 0x00_0000_0000  RAM, Boot::ram bytes
//!   0x0000_1000    the boot page tables, written by the VMM
//!   0x0010_0000    kernel, a flat binary; its stack grows down from here
//!   0x0018_0000    BOOT: boot information, written by the VMM (up to HYPERCALL_BUF)
//!   0x001c_0000    HYPERCALL_BUF: what crosses the boundary, HYPERCALL_BUF_SIZE bytes
//!   0x0020_0000    FRAME_LISTS: the kernel's frame lists, its inode table,
//!                  then its heap and the rest, the kernel's to lay out
//!                  (docs/memory.md)
//! Boot::ram       the image: its layers (kernook-image), then its metadata,
//!                 one after another; the VM's own copy, its frames files'
//!                 pages, written in place (docs/memory.md)
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_ADDR, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.
//!
//! Boot information: a `Boot`, then argc + envc + 1 NUL-terminated
//! strings: the command, its environment, and its working directory.
//!
//! The guest and the host exchange bytes on numbered channels, by seven
//! calls (docs/vmm.md), each synchronous: a request in HYPERCALL_BUF, a
//! `Request` head (the op, a channel, an argument, flags) and the op's data;
//! the answer in HYPERCALL_BUF, an `Answer` head (a result: a count, or
//! -errno; the host's time) and the op's data; only WAIT waits for time
//! to pass, and only a RECV of STDIN waits, for input. All
//! little-endian (`read_head` and `write_head` read and write the heads):
//!
//! ```text
//! DIAL     channel: a free one, >= FIRST_DIALED, the guest's choice;
//!          flags: DIAL_STREAM (TCP) or DIAL_DATAGRAM (UDP); data: a
//!          sockaddr, the peer (a datagram channel's: only its family
//!          counts). Result: 0 (a stream's connect goes on in the
//!          background), or -errno (no channel then). With flags
//!          DIAL_AGAIN, on a stream dialed: how its connect goes, as
//!          Linux's repeated connect answers it (-EALREADY going on, 0 or
//!          -EISCONN done, or its error)
//! SEND     channel: STDOUT, STDERR, LOG, or a dialed one; arg: the
//!          destination sockaddr's length (a datagram channel's; 0 for
//!          none); data: that sockaddr, then the bytes. Result: how many
//!          the host took, or -errno (-EAGAIN: none fit)
//! RECV     channel: a dialed one, or STDIN; arg: the most to take;
//!          flags: Linux's MSG_PEEK or 0. A dialed channel's never waits;
//!          STDIN's is the guest asking for its next input: the host
//!          reads it then, the VM waiting as long as that takes (its
//!          monotonic clock doesn't move), and a host pauses the VM there
//!          (for a branch or a snapshot). Result: how many came (0: the
//!          end), or -errno (a dialed channel's -EAGAIN: none yet).
//!          Data: a datagram channel's sender, a sockaddr in
//!          SOCKADDR_IN6_SIZE bytes, then the bytes
//! WAIT     data: a timeout (u64 ns, FOREVER for none), then dialed
//!          channels and the events awaited (POLL*, and EDGE; u32 pairs, each channel
//!          once); waits until one has one. Result: the ns that passed;
//!          data: each one's events (u32s; one with an error or hung up,
//!          or that the host doesn't know, a branch's copy's or a
//!          replay's, all it awaits, at once, EDGE and POLLHUP included
//!          for one the host doesn't know: for its reader or writer to
//!          find)
//! HANGUP   channel; flags: Linux's SHUT_RD, SHUT_WR, or SHUT_RDWR, or
//!          HANGUP_CLOSE, after which the channel is gone. Result: 0 or
//!          -errno
//! RELEASE  data: free frames' addresses (u64s), which the host may take
//!          back (they read as their old data or zero after)
//! EXIT     flags: the program's exit code, or EXIT_PANIC if the kernel
//!          panicked (after logging why); the VM is done
//! ```
//!
//! A call on a channel the host doesn't know is -ECONNRESET (but a
//! HANGUP_CLOSE, 0). Output and RELEASE answer how many bytes they took. Only answers
//! that bring something from outside carry the host's time: a WAIT's, and
//! a RECV's that isn't -errno; the rest, 0. errnos are
//! Linux's, and so are sockaddrs (sockaddr_in and sockaddr_in6, which
//! `parse_sockaddr` reads for both sides).
//!
//! Last, the CPU state both sides set up: the kernel's segment selectors,
//! rflags' reserved bit, the extended state (XCR0), and the MSRs syscall
//! uses.

#![no_std]

use core::net::{IpAddr, SocketAddr};

// ## The memory map

pub const PAGE_SIZE: u64 = 4096;
/// The host's large pages, which back RAM above `small_pages_end`.
const HUGE_PAGE_SIZE: u64 = 2 << 20;
/// Where the kernel's frame counts start, then its free list, its table
/// of the image's inodes, and its heap's frames, after the kernel and the
/// boot block.
pub const FRAME_LISTS: u64 = 2 << 20;
/// The kernel's frame lists' bytes for each frame of RAM and the image: a
/// frame's count (u32), and a free frame's address (u64).
pub const FRAME_LIST_BYTES: u64 = 12;
/// The inode table's bytes for each of the image metadata's inodes: a
/// pointer to the kernel's inode made of it, if one is.
pub const INODE_SLOT_BYTES: u64 = 8;

/// The host backs RAM above this with 2 MiB pages, below it with 4 KiB
/// ones: the kernel, its frame lists, its table of the metadata's `inodes`,
/// and the heap's next 2 MiB touch little of theirs.
pub const fn small_pages_end(ram_and_image: u64, inodes: u64) -> u64 {
    let tables = ram_and_image / PAGE_SIZE * FRAME_LIST_BYTES + inodes * INODE_SLOT_BYTES;
    FRAME_LISTS + tables.next_multiple_of(HUGE_PAGE_SIZE) + HUGE_PAGE_SIZE
}

/// The boot page tables, which the VMM writes and the kernel extends: the
/// format of their entries is shared too.
pub const BOOT_PAGE_TABLES: u64 = 0x1000;
/// A page-table entry's bits, and the entries in a table.
pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
/// Kept in the TLB across CR3 switches (with CR4.PGE): the kernel's half,
/// the same in every address space.
pub const GLOBAL: u64 = 1 << 8;
pub const TABLE_ENTRIES: usize = 512;
/// The kernel's link address (see crates/kernel/build.rs).
pub const KERNEL_ADDR: u64 = 0x10_0000;

/// RAM and the image together: the 512 GiB the kernel's direct map covers.
pub const MEMORY_MAX: u64 = 512 << 30;
pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;

// ## The boot block

/// Below 2 MiB with the kernel, so that a run touches few of the host's
/// 2 MiB pages, each of which the host zeroes on first touch.
pub const BOOT: u64 = 0x18_0000;
/// The boot information's fixed part, at BOOT, written by the VMM.
#[repr(C, packed)]
pub struct Boot {
    /// Where in the image its metadata is: after its layers, oldest first,
    /// one after another from the end of RAM, each from a page boundary.
    pub meta: u64,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    pub argc: u32,
    pub envc: u32,
    /// What the kernel sends on channel LOG.
    pub log: Log,
    /// RAM, in bytes.
    pub ram: u64,
}

/// What the kernel logs: nothing, its messages, or those and a line per
/// syscall (`nook run --log`, `--log=trace`). Only someone reading it
/// asks, so a run nobody watches spends nothing on it.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Log {
    #[default]
    Off,
    On,
    Trace,
}

// ## The calls

/// Data goes through memory: a VM exit per write or read, not per 8 bytes.
pub const HYPERCALL_BUF: u64 = 0x1c_0000;
pub const HYPERCALL_BUF_SIZE: usize = 64 << 10;

/// The hypercall: an I/O port. Writing the length (u32, `out`) of a
/// request in HYPERCALL_BUF makes the call; when the write completes, any answer
/// is in HYPERCALL_BUF. A port, not MMIO: KVM hands a port write over
/// without decoding the instruction, a fifth of a call less (the measurements).
pub const HYPERCALL: u16 = 0x10;

/// The calls.
pub const DIAL: u32 = 1;
pub const SEND: u32 = 2;
pub const RECV: u32 = 3;
pub const WAIT: u32 = 4;
pub const HANGUP: u32 = 5;
pub const RELEASE: u32 = 6;
pub const EXIT: u32 = 7;
pub const EXIT_PANIC: u32 = 256;

/// The channels there from boot; dialed ones are numbered from
/// FIRST_DIALED.
pub const STDIN: u32 = 0;
pub const STDOUT: u32 = 1;
pub const STDERR: u32 = 2;
pub const LOG: u32 = 3;
pub const FIRST_DIALED: u32 = 4;

/// DIAL's flags: what to dial, or, on a stream dialed, how its connect
/// goes. Each op's flags are its own: DIAL_AGAIN and HANGUP_CLOSE share a
/// value.
pub const DIAL_STREAM: u32 = 1;
pub const DIAL_DATAGRAM: u32 = 2;
pub const DIAL_AGAIN: u32 = 3;
/// HANGUP's flags past Linux's SHUT_RD, SHUT_WR, and SHUT_RDWR (0 to 2):
/// the channel is gone.
pub const HANGUP_CLOSE: u32 = 3;

/// WAIT's timeout for none: until a channel has an event.
pub const FOREVER: u64 = u64::MAX;
/// WAIT's event past the POLL* ones: something came on the channel (bytes,
/// a datagram, room to send, an error) since a WAIT last answered EDGE for
/// it, even on a channel ready already: an edge for EPOLLET
/// (docs/network.md).
pub const EDGE: u32 = 1 << 16;

/// A request's head; the op's data follows. `arg` and `flags` are each
/// op's own (the calls above), 0 where it has none.
#[repr(C)]
pub struct Request {
    pub op: u32,
    pub channel: u32,
    /// SEND's destination sockaddr's length; RECV's most to take.
    pub arg: u32,
    /// DIAL's DIAL_*; RECV's MSG_PEEK; HANGUP's SHUT_* or HANGUP_CLOSE;
    /// and EXIT's exit code, or EXIT_PANIC.
    pub flags: u32,
}

/// An answer's head: the result (a count, or -errno) and the host's time
/// (ns since 1970, or 0: the guest's wall clock catches up to it; the one
/// place real time comes in; see the calls above); the op's data follows.
#[repr(C)]
pub struct Answer {
    pub result: i64,
    pub time: u64,
}

pub const REQUEST_HEAD: usize = size_of::<Request>();
pub const ANSWER_HEAD: usize = size_of::<Answer>();
/// The most one RECV brings, past a datagram's sender.
pub const MAX_RECV: usize = HYPERCALL_BUF_SIZE - ANSWER_HEAD - SOCKADDR_IN6_SIZE;

/// The head at the start of `buf`.
pub fn read_head<T>(buf: &[u8]) -> T {
    unsafe { buf[..size_of::<T>()].as_ptr().cast::<T>().read_unaligned() }
}

/// Put `head` at the start of `buf`; its data follows.
pub fn write_head<T>(buf: &mut [u8], head: T) {
    unsafe { buf[..size_of::<T>()].as_mut_ptr().cast::<T>().write_unaligned(head) }
}

// ## Internet sockaddrs: code both sides share, not interface

// Linux's internet sockaddrs, as programs give them: the family (u16),
// the port (big-endian) at the same place in both, and the address at its
// place in each.
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
pub const SIN_PORT: usize = 2;
pub const SIN_ADDR: usize = 4;
pub const SIN6_ADDR: usize = 8;
/// Linux takes no shorter sockaddr_in (and a sockaddr_in6 through its
/// address, without its scope id).
pub const SOCKADDR_IN_SIZE: usize = 16;
pub const SOCKADDR_IN6_SIZE: usize = 28;

/// What a sockaddr_in or sockaddr_in6 says, or None (another family, or
/// shorter than Linux takes): for the kernel's sockets and the VMM's.
pub fn parse_sockaddr(sa: &[u8]) -> Option<SocketAddr> {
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

/// `at` as Linux's sockaddr: a sockaddr_in or a sockaddr_in6, and its
/// length.
pub fn to_sockaddr(at: SocketAddr) -> ([u8; SOCKADDR_IN6_SIZE], usize) {
    let mut sa = [0; SOCKADDR_IN6_SIZE];
    sa[SIN_PORT..SIN_PORT + 2].copy_from_slice(&at.port().to_be_bytes());
    let len = match at.ip() {
        IpAddr::V4(v4) => {
            sa[..2].copy_from_slice(&AF_INET.to_le_bytes());
            sa[SIN_ADDR..SIN_ADDR + 4].copy_from_slice(&v4.octets());
            SOCKADDR_IN_SIZE
        }
        IpAddr::V6(v6) => {
            sa[..2].copy_from_slice(&AF_INET6.to_le_bytes());
            sa[SIN6_ADDR..SIN6_ADDR + 16].copy_from_slice(&v6.octets());
            SOCKADDR_IN6_SIZE
        }
    };
    (sa, len)
}

// ## The CPU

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
