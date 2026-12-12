//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! Guest physical memory map:
//!
//! ```text
//! 0x00_0000_0000  RAM, Boot::memory bytes
//!   0x0000_1000    the boot page tables, written by the VMM
//!   0x0010_0000    kernel, a flat binary; its stack grows down from here
//!   0x0018_0000    BOOT: boot information, written by the VMM (up to HYPERCALL_BUF)
//!   0x001c_0000    HYPERCALL_BUF: what crosses the boundary, HYPERCALL_BUF_SIZE bytes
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
//! The guest and the host exchange bytes on numbered channels, by five
//! calls (docs/vmm.md). A call is a request in HYPERCALL_BUF, a `Request`
//! head (the op, a channel, its flags) and the op's data; only RECV
//! answers, in HYPERCALL_BUF, so a journal records its answers alone. All
//! little-endian (`read_head` and `write_head` read and write the heads):
//!
//! ```text
//! DIAL    channel: a free one, >= FIRST_DIALED, the guest's choice;
//!         flags: STREAM (TCP) or DATAGRAM (UDP); data: an `Addr`, the
//!         peer (a datagram channel's: only its family counts). How it
//!         went comes by RECV (CONNECTED, REFUSED: EAFNOSUPPORT for
//!         another family)
//! SEND    channel: STDOUT, STDERR, LOG, or a dialed one; data: a
//!         datagram channel's destination `Addr`, then the bytes. The host
//!         takes all of them: a stream's, the guest sends no more than
//!         SEND_WINDOW beyond what SENT messages gave back
//! HANGUP  channel; flags: Linux's SHUT_RD (0), SHUT_WR (1), or SHUT_RDWR
//!         (2); with SHUT_RDWR, the channel is gone (its queued bytes
//!         sent first)
//! EXIT    channel: the program's exit code, or EXIT_PANIC if the kernel
//!         panicked (after logging why); the VM is done
//! RECV    data: a timeout (u64 ns: 0 to look, FOREVER for none), the
//!         number of credits (u32) and the credits (`Credit`s: a channel
//!         and how many bytes the guest can take on it), then freed frames
//!         (u64s), which the host may take back (they read as their old
//!         data or zero after). Waits until a channel listed has a
//!         message, or the timeout passes. Answer: a `Received`, then its
//!         messages, each a `Message` head and its bytes, padded to
//!         MESSAGE_ALIGN; none: the timeout passed. A RECV listing STDIN
//!         lists it alone, with FOREVER: the VM waits for input (a live
//!         environment pauses there); one listing nothing gives frames
//!         back, and returns at once with nothing
//! ```
//!
//! Messages: DATA (bytes, no more than the channel's credit; a datagram
//! channel's start with the sender's `Addr`; STDIN's are stdin's),
//! CONNECTED, REFUSED (an errno, u32: the connect failed), RESET (an
//! errno: the connection failed after connecting; a channel the host
//! doesn't know, a branch's copy's or a replay's, is ECONNRESET), CLOSED
//! (the peer's end, or stdin's), and SENT (u32: how many of a stream's
//! bytes reached the host's socket: room for as many more). errnos are
//! Linux's.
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
/// (u32), and a free frame's address (u64).
pub const FRAME_LIST_BYTES: u64 = 12;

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
    /// Whether fd 0 reads stdin (channel STDIN); otherwise it is /dev/null.
    pub stdin: bool,
    /// Whether the kernel sends its log (channel LOG): only when someone
    /// reads it.
    pub log: bool,
    /// Whether the log has a line per syscall (`nook run --log=trace`).
    pub trace: bool,
    /// RAM, in bytes.
    pub memory: u64,
}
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
pub const HANGUP: u32 = 4;
pub const EXIT: u32 = 5;
pub const EXIT_PANIC: u32 = 256;

/// The channels there from boot; dialed ones are numbered from
/// FIRST_DIALED.
pub const STDIN: u32 = 0;
pub const STDOUT: u32 = 1;
pub const STDERR: u32 = 2;
pub const LOG: u32 = 3;
pub const FIRST_DIALED: u32 = 4;

/// DIAL's flags: what to dial.
pub const STREAM: u32 = 1;
pub const DATAGRAM: u32 = 2;

/// RECV's timeout for none: until something comes.
pub const FOREVER: u64 = u64::MAX;
/// How many of a stream's bytes the guest may have sent that the host's
/// socket hasn't taken yet: what the host queues, at most.
pub const SEND_WINDOW: usize = 1 << 20;

/// A request's head; the op's data follows.
#[repr(C)]
pub struct Request {
    pub op: u32,
    pub channel: u32,
    pub flags: u32,
}

/// RECV's credit for a channel: how many bytes the guest can take on it.
#[repr(C)]
pub struct Credit {
    pub channel: u32,
    pub bytes: u32,
}

/// RECV's answer's head: how long the host waited (ns: the timeout, if
/// nothing came), the host's time when it answered (ns since 1970, or 0:
/// the guest's wall clock catches up to it; the one place real time comes
/// in), and how many messages follow.
#[repr(C)]
pub struct Received {
    pub waited: u64,
    pub now: u64,
    pub count: u32,
    pub _pad: u32,
}

/// A message's head; its `len` bytes follow, then padding to
/// MESSAGE_ALIGN.
#[repr(C)]
pub struct Message {
    pub channel: u32,
    pub kind: u16,
    pub len: u16,
}

pub const DATA: u16 = 1;
pub const CONNECTED: u16 = 2;
pub const REFUSED: u16 = 3;
pub const RESET: u16 = 4;
pub const CLOSED: u16 = 5;
pub const SENT: u16 = 6;
pub const MESSAGE_ALIGN: usize = 8;

pub const REQUEST_HEAD: usize = size_of::<Request>();
pub const RECEIVED_HEAD: usize = size_of::<Received>();
pub const MESSAGE_HEAD: usize = size_of::<Message>();

/// The head at the start of `buf`.
pub fn read_head<T>(buf: &[u8]) -> T {
    unsafe { buf[..size_of::<T>()].as_ptr().cast::<T>().read_unaligned() }
}

/// Put `head` at the start of `buf`; its data follows.
pub fn write_head<T>(buf: &mut [u8], head: T) {
    unsafe { buf[..size_of::<T>()].as_mut_ptr().cast::<T>().write_unaligned(head) }
}

/// A RECV's answer as it is written: a `Received`, then the messages.
pub struct Messages<'a> {
    buf: &'a mut [u8],
    len: usize,
    count: u32,
}

impl<'a> Messages<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Messages { buf, len: RECEIVED_HEAD, count: 0 }
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    /// How many bytes the next message can have.
    pub fn room(&self) -> usize {
        (self.buf.len() - self.len).saturating_sub(MESSAGE_HEAD)
    }

    /// Where the next message's bytes go, to write them in place.
    pub fn bytes(&mut self) -> &mut [u8] {
        &mut self.buf[self.len + MESSAGE_HEAD..]
    }

    /// The next message, its `len` bytes written in place.
    pub fn add(&mut self, channel: u32, kind: u16, len: usize) {
        write_head(&mut self.buf[self.len..], Message { channel, kind, len: len as u16 });
        self.len += (MESSAGE_HEAD + len).next_multiple_of(MESSAGE_ALIGN);
        self.count += 1;
    }

    /// The next message, if there is room for it (its head too, though it
    /// has no bytes).
    pub fn put(&mut self, channel: u32, kind: u16, bytes: &[u8]) -> bool {
        if self.len + MESSAGE_HEAD + bytes.len() > self.buf.len() {
            return false;
        }
        self.bytes()[..bytes.len()].copy_from_slice(bytes);
        self.add(channel, kind, bytes.len());
        true
    }

    /// The answer, after the host waited `waited` ns, at `now`: its length.
    pub fn finish(self, waited: u64, now: u64) -> usize {
        write_head(self.buf, Received { waited, now, count: self.count, _pad: 0 });
        self.len
    }
}

/// A RECV's answer's messages: each one's channel, kind, and bytes.
pub fn messages(answer: &[u8]) -> impl Iterator<Item = (u32, u16, &[u8])> {
    let Received { count, .. } = read_head(answer);
    let mut at = RECEIVED_HEAD;
    (0..count).map(move |_| {
        let Message { channel, kind, len } = read_head(&answer[at..]);
        let bytes = &answer[at + MESSAGE_HEAD..][..len as usize];
        at += (MESSAGE_HEAD + len as usize).next_multiple_of(MESSAGE_ALIGN);
        (channel, kind, bytes)
    })
}

/// An internet address as the calls carry it: the family (4 or 6), the
/// port (big-endian), and the IP (an IPv4 one in its first 4 bytes). The
/// kernel turns programs' sockaddrs into these and back, the VMM checks
/// only these.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Addr {
    pub family: u8,
    pub _pad: u8,
    pub port: [u8; 2],
    pub ip: [u8; 16],
}

pub const ADDR_SIZE: usize = size_of::<Addr>();

impl Addr {
    pub fn new(at: SocketAddr) -> Addr {
        let mut ip = [0; 16];
        let family = match at.ip() {
            IpAddr::V4(v4) => {
                ip[..4].copy_from_slice(&v4.octets());
                4
            }
            IpAddr::V6(v6) => {
                ip = v6.octets();
                6
            }
        };
        Addr { family, _pad: 0, port: at.port().to_be_bytes(), ip }
    }

    /// What it says, or None for another family.
    pub fn get(&self) -> Option<SocketAddr> {
        let ip = match self.family {
            4 => IpAddr::from(*self.ip.first_chunk::<4>().unwrap()),
            6 => IpAddr::from(self.ip),
            _ => return None,
        };
        Some(SocketAddr::new(ip, u16::from_be_bytes(self.port)))
    }

    pub fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts((self as *const Addr).cast(), ADDR_SIZE) }
    }
}

/// Linux's internet sockaddrs, as programs give them: the family (u16),
/// the port (big-endian) at the same place in both, and the address at its
/// place in each.
pub const AF_INET: u16 = 2;
pub const AF_INET6: u16 = 10;
pub const SIN_PORT: usize = 2;
pub const SIN_ADDR: usize = 4;
pub const SIN6_ADDR: usize = 8;
/// Linux takes no shorter sockaddr_in (and a sockaddr_in6 through its
/// address, without its scope id).
pub const SOCKADDR_IN_SIZE: usize = 16;
pub const SOCKADDR_IN6_SIZE: usize = 28;

/// What a sockaddr_in or sockaddr_in6 says, or None (another family, or
/// shorter than Linux takes): for the kernel's sockets and the VMM's.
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

/// `at` as Linux's sockaddr: a sockaddr_in or a sockaddr_in6, and its
/// length.
pub fn sockaddr(at: SocketAddr) -> ([u8; SOCKADDR_IN6_SIZE], usize) {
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
