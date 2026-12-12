//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! The guest and the host exchange bytes on numbered channels, by nine
//! calls (docs/vmm.md), each synchronous: the guest's request in
//! `Shared::request`, a `Request` head (op, channel, arg, flags: four u32s)
//! then the op's data; the response in `Shared::response`, which the VMM
//! writes, a `Response` head (the request's op and channel; the result, an
//! i64 count or -errno; the host's time, a u64, only on a response that
//! brings input) then the op's data. A request is a `Hypercall`: the kernel
//! writes one only by `encode`, and the VMM reads one only by `decode`,
//! which refuses any the kernel never makes, so every `Hypercall` is valid.
//! All little-endian (`Request::read` and `write`, and `Response`'s, read
//! and write the heads a field at a time). What each call's fields and
//! data mean, and its response, is docs/vmm.md's table of the calls, the
//! one reference for them.
//!
//! Guest physical memory map: the first 2 MiB are the layout table below,
//! (start, end) pairs in order; then
//!
//! ```text
//! FRAME_LISTS     the kernel's frame lists, its inode table, then its
//!                 heap and the rest, the kernel's to lay out (docs/memory.md)
//! Boot::ram       the image: its layers (kernook-image), then its metadata,
//!                 each from a HUGE_PAGE_SIZE boundary (the gaps between
//!                 never used), mapped read-only (a guest write ends
//!                 the run); a file's first change copies it into RAM
//!                 (docs/memory.md)
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_SLOT's start, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.
//!
//! Boot information: a `Boot`, then argc + envc + 2 NUL-terminated
//! strings: the command, its environment, its working directory, and the
//! path of the program to run, which the host found on PATH
//! (`boot_block` writes it, `read_boot` reads it), at HYPERCALL_AREA's
//! start, which the kernel reads before its first call.
//!
//! Last, the CPU state both sides set up: the kernel's segment selectors,
//! rflags' bits, the extended state (XCR0), and the MSRs the guest may
//! touch.

#![no_std]
// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

extern crate alloc;

use alloc::vec::Vec;
use core::mem::offset_of;
use core::net::{IpAddr, SocketAddr};

// ## The calls

/// The hypercall: an I/O port. Writing the length (u32, `out`) of a
/// request in `Shared::request` makes the call; when the write completes,
/// its response is in `Shared::response`. A port, not MMIO: KVM hands a
/// port write over without decoding the instruction, a fifth of a call less
/// (the measurements).
pub const HYPERCALL_PORT: u16 = 0x10;

/// The calls' numbers, a constant an operation (docs/vmm.md's table), and
/// `OP_NAMES`, their names by number (0 none of them) for people reading
/// them (the journal's reader has only a response's number): one list, so
/// a number and its name can't part.
macro_rules! operations {
    ($($name:ident = $number:literal,)*) => {
        $(pub const $name: u32 = $number;)*
        pub const OP_NAMES: &[&str] = &["?", $(stringify!($name)),*];
        // Numbered in order from 1, so that OP_NAMES[op] is op's name.
        const _: () = { let mut n = 0; $(n += 1; assert!($number == n);)* };
    };
}

operations! {
    DIAL = 1,
    LISTEN = 2,
    ACCEPT = 3,
    READ = 4,
    WRITE = 5,
    HANGUP = 6,
    POLL = 7,
    RELEASE = 8,
    EXIT = 9,
}

/// EXIT's code for a kernel panic (its log says why): past any program's,
/// a byte.
const KERNEL_PANIC: u32 = 256;

/// POLL's timeout for none: until a channel has an event.
pub const FOREVER: u64 = u64::MAX;
/// POLL's event past the POLL* ones: something came on the channel (bytes,
/// a datagram, room to write, an error) since a POLL's response last had EDGE for
/// it, even on a channel ready already: an edge for EPOLLET
/// (docs/network.md).
pub const EDGE: u32 = 1 << 16;
/// What a POLL may await of a channel: Linux's POLLIN and POLLOUT, and EDGE.
pub const AWAITABLE: u32 = POLLIN | POLLOUT | EDGE;
const POLLIN: u32 = 0x1;
const POLLOUT: u32 = 0x4;

/// The most one WRITE carries, and one READ brings (past a datagram's
/// sender: a sockaddr_in6's size).
pub const MAX_WRITE: usize = 64 << 10;
pub const MAX_READ: usize = RESPONSE_AREA - RESPONSE_HEAD - SOCKADDR_IN6_SIZE;
pub const SOCKADDR_IN6_SIZE: usize = 28;
const RESPONSE_AREA: usize = 64 << 10;

/// The channels there from boot; dialed ones are numbered from
/// FIRST_DIALED, at most POLL_ROOM of them with STDIN (as many as one POLL
/// lists, after its timeout).
pub const STDIN: u32 = 0;
pub const STDOUT: u32 = 1;
pub const STDERR: u32 = 2;
pub const LOG: u32 = 3;
pub const FIRST_DIALED: u32 = 4;
pub const POLL_ROOM: usize = (MAX_WRITE - size_of::<u64>()) / PAIR_SIZE;
/// A POLL's pair: a channel and its events, u32s.
const PAIR_SIZE: usize = 2 * size_of::<u32>();

/// The call area at HYPERCALL_AREA: the guest writes `request`, the VMM
/// `response`. A request's data is 64 KiB, so a program's power-of-two
/// write goes out in whole WRITEs.
#[repr(C)]
pub struct Shared {
    pub request: [u8; REQUEST_HEAD + MAX_WRITE],
    pub response: [u8; RESPONSE_AREA],
}

/// A dialed channel's number (FIRST_DIALED to FIRST_DIALED + POLL_ROOM),
/// made only by `new`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Channel(u32);

impl Channel {
    pub fn new(number: u32) -> Option<Channel> {
        let dialed = FIRST_DIALED..FIRST_DIALED + POLL_ROOM as u32;
        dialed.contains(&number).then_some(Channel(number))
    }
    pub fn number(self) -> u32 {
        self.0
    }
}

/// What a DIAL dials: a TCP stream to `to` (of its family); a UDP socket
/// of the family `v6` says, connected to `to` if there is one; or the
/// family's ICMP datagram socket (Linux's ping socket), never connected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Tcp { to: SocketAddr },
    Udp { v6: bool, to: Option<SocketAddr> },
    Icmp { v6: bool },
}

/// A DIAL's flags: its kind, one of these, and IPV6 for a datagram
/// socket's family (a stream's is its address's).
const TCP: u32 = 0;
const UDP: u32 = 1;
const ICMP: u32 = 2;
const IPV6: u32 = 1 << 8;

/// The channels output goes out on, by number.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stream {
    Stdout = STDOUT as isize,
    Stderr = STDERR as isize,
    Log = LOG as isize,
}

/// What a HANGUP ends: a direction, Linux's SHUT_RD, SHUT_WR, and SHUT_RDWR
/// (the channel stays); or `All`, the channel, as close(2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum How {
    Read,
    Write,
    Both,
    All,
}

/// A WRITE's flags: TO, its data starting with where to (a sockaddr).
const TO: u32 = 1;

/// A request's data's fixed part, before its bytes: none, an address (a
/// sockaddr_in's or sockaddr_in6's bytes), or a POLL's timeout.
enum Fixed {
    None,
    Address(SocketAddr),
    Timeout(u64),
}

/// A request, as `decode` reads it: each operation, its fields in range.
/// `Dial` dials a channel of its `Kind` (a stream's connect going on in the
/// background); on a channel dialed already it is the host's connect
/// again (a stream's says how its connect goes, as the repeated
/// connect(2)); `Listen` makes a listener at
/// `port` on the host, at the environment's own loopback address (`--addr`;
/// EACCES without one: the CLI's `respond.rs`), whose `Accept`s take each
/// connection on a channel of the guest's choice; a `Write` goes to its
/// channel's peer, or `to` (a datagram's), as write(2) and sendto(2); a
/// `Hangup` ends a direction or the channel; a `Poll` lists (channel,
/// events) pairs, u32s, each channel once, and the `free_frames` since the
/// last give-back (the host's policy's); `Release` gives back 2 MiB pages,
/// by address. A READ or WRITE on a channel from boot has that channel's
/// rules: `ReadStdin` reads STDIN (no peek), and `WriteOutput` writes a
/// `Stream` (no address). `Panic` is an EXIT whose code is `KERNEL_PANIC`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hypercall<'a> {
    Dial { channel: Channel, kind: Kind },
    Listen { channel: Channel, port: u16 },
    Accept { listener: Channel, into: Channel },
    ReadStdin { most: usize },
    Read { channel: Channel, most: usize, peek: bool },
    WriteOutput { stream: Stream, bytes: &'a [u8] },
    Write { channel: Channel, to: Option<SocketAddr>, bytes: &'a [u8] },
    Hangup { channel: Channel, how: How },
    Poll { timeout: u64, free_frames: u32, interests: &'a [[u8; PAIR_SIZE]] },
    Release { pages: &'a [[u8; 8]] },
    Exit { code: u8 },
    Panic,
}

use Hypercall::*;

impl Hypercall<'_> {
    /// Its request in `buf`: the head, then its data; returns its length.
    #[inline]
    pub fn encode(&self, buf: &mut [u8]) -> usize {
        let (request, fixed, bytes) = self.parts();
        request.write(buf);
        let data = &mut buf[REQUEST_HEAD..];
        let n = match fixed {
            Fixed::None => 0,
            Fixed::Timeout(ns) => {
                data[..size_of::<u64>()].copy_from_slice(&ns.to_le_bytes());
                size_of::<u64>()
            }
            Fixed::Address(at) => {
                let at = sockaddr(at);
                data[..at.len()].copy_from_slice(&at);
                at.len()
            }
        };
        data[n..][..bytes.len()].copy_from_slice(bytes);
        REQUEST_HEAD + n + bytes.len()
    }

    /// Its request's head, the data's fixed part, and the bytes after it.
    #[inline]
    fn parts(&self) -> (Request, Fixed, &[u8]) {
        let none: &[u8] = &[];
        let (op, channel, arg, flags, fixed, bytes) = match *self {
            Dial { channel, kind } => {
                let family = |v6| if v6 { IPV6 } else { 0 };
                let (flags, to) = match kind {
                    Kind::Tcp { to } => (TCP, Some(to)),
                    Kind::Udp { v6, to } => (UDP | family(v6), to),
                    Kind::Icmp { v6 } => (ICMP | family(v6), None),
                };
                (DIAL, channel.0, 0, flags, to.map_or(Fixed::None, Fixed::Address), none)
            }
            Listen { channel, port } => (LISTEN, channel.0, port.into(), 0, Fixed::None, none),
            Accept { listener, into } => (ACCEPT, listener.0, into.0, 0, Fixed::None, none),
            ReadStdin { most } => (READ, STDIN, most as u32, 0, Fixed::None, none),
            Read { channel, most, peek } => {
                (READ, channel.0, most as u32, peek as u32, Fixed::None, none)
            }
            WriteOutput { stream, bytes } => (WRITE, stream as u32, 0, 0, Fixed::None, bytes),
            Write { channel, to, bytes } => {
                let flags = if to.is_some() { TO } else { 0 };
                (WRITE, channel.0, 0, flags, to.map_or(Fixed::None, Fixed::Address), bytes)
            }
            Hangup { channel, how } => (HANGUP, channel.0, 0, how as u32, Fixed::None, none),
            Poll { timeout, free_frames, interests } => {
                (POLL, 0, free_frames, 0, Fixed::Timeout(timeout), interests.as_flattened())
            }
            Release { pages } => (RELEASE, 0, 0, 0, Fixed::None, pages.as_flattened()),
            Exit { code } => (EXIT, 0, code.into(), 0, Fixed::None, none),
            Panic => (EXIT, 0, KERNEL_PANIC, 0, Fixed::None, none),
        };
        (Request { op, channel, arg, flags }, fixed, bytes)
    }

    /// The request in `request` (a head at least), or why it is one the
    /// kernel never makes (a field out of its range, a channel not dialed,
    /// an address not an internet one, data cut short; fields and bytes an
    /// operation doesn't read are ignored, as nothing past here reads
    /// them, so they can't reach the host): the guest's kernel is ours, but
    /// a program may have taken it over, so this is the boundary's check,
    /// and the only way to a `Hypercall`.
    pub fn decode(request: &[u8]) -> Result<Hypercall<'_>, alloc::string::String> {
        let Request { op, channel: number, arg, flags } = Request::read(request);
        let data = &request[REQUEST_HEAD..];
        let channel = Channel::new(number);
        let most = (arg as usize <= MAX_READ).then_some(arg as usize);
        let call = || {
            Some(match op {
                DIAL => {
                    let v6 = flags & IPV6 != 0;
                    let kind = match (flags & !IPV6, data) {
                        (TCP, to) if !v6 => Kind::Tcp { to: inet_addr_exactly(to)? },
                        (UDP, []) => Kind::Udp { v6, to: None },
                        (UDP, to) => Kind::Udp { v6, to: Some(inet_addr_exactly(to)?) },
                        (ICMP, _) => Kind::Icmp { v6 },
                        _ => return None,
                    };
                    Dial { channel: channel?, kind }
                }
                LISTEN => Listen { channel: channel?, port: arg.try_into().ok()? },
                ACCEPT => Accept { listener: channel?, into: Channel::new(arg)? },
                // Stdin's reads: no peek.
                READ if number == STDIN && flags == 0 => ReadStdin { most: most? },
                READ if flags <= 1 => Read { channel: channel?, most: most?, peek: flags == 1 },
                // Output's writes: no address.
                WRITE => match (number, flags) {
                    (STDOUT, 0) => WriteOutput { stream: Stream::Stdout, bytes: data },
                    (STDERR, 0) => WriteOutput { stream: Stream::Stderr, bytes: data },
                    (LOG, 0) => WriteOutput { stream: Stream::Log, bytes: data },
                    (_, 0) => Write { channel: channel?, to: None, bytes: data },
                    (_, TO) => {
                        let to = inet_addr(data)?;
                        let bytes = data.strip_prefix(&sockaddr(to)[..])?;
                        Write { channel: channel?, to: Some(to), bytes }
                    }
                    _ => return None,
                },
                HANGUP => {
                    let hows = [How::Read, How::Write, How::Both, How::All];
                    Hangup { channel: channel?, how: *hows.get(flags as usize)? }
                }
                POLL => {
                    let (timeout, pairs) = data.split_first_chunk()?;
                    let (interests, []) = pairs.as_chunks() else { return None };
                    let awaitable = |pair: &[u8; PAIR_SIZE]| {
                        let (number, events) = interest(pair);
                        let known = number == STDIN || Channel::new(number).is_some();
                        known && events & !AWAITABLE == 0
                    };
                    if interests.is_empty() || !interests.iter().all(awaitable) {
                        return None;
                    }
                    let timeout = u64::from_le_bytes(*timeout);
                    Poll { timeout, free_frames: arg, interests }
                }
                RELEASE => {
                    let (pages, []) = data.as_chunks() else { return None };
                    let aligned =
                        |page: &[u8; 8]| u64::from_le_bytes(*page).is_multiple_of(HUGE_PAGE_SIZE);
                    if !pages.iter().all(aligned) {
                        return None;
                    }
                    Release { pages }
                }
                EXIT if arg == KERNEL_PANIC => Panic,
                EXIT => Exit { code: arg.try_into().ok()? },
                _ => return None,
            })
        };
        call().ok_or_else(|| {
            let len = data.len();
            alloc::format!(
                "a request the kernel never makes: op {op}, channel {number}, arg {arg}, flags {flags}, {len} bytes"
            )
        })
    }

    /// The time rule, its one place: whether its response may bring input
    /// from outside (stdin, the network), the only responses that may
    /// carry the host's time, -errno or not (a live host gives an -errno
    /// none: respond.rs). `Response::to` keeps a time by it, and `check_response`
    /// tests one.
    pub fn brings_input(&self) -> bool {
        matches!(self, ReadStdin { .. } | Read { .. } | Accept { .. } | Poll { .. })
    }
}

// ## The request and response heads

/// A request's head; the op's data follows. Each field is one kind of
/// thing, an op's own (`Hypercall::encode`), 0 where it has none: `channel`
/// the channel; `arg` a number (a count, a port, a channel, an exit code);
/// `flags` an enum or bits (a dial's kind, a read's peek, a write's TO, a
/// hangup's how).
pub struct Request {
    pub op: u32,
    pub channel: u32,
    pub arg: u32,
    pub flags: u32,
}

impl Request {
    /// The head at `buf`'s start, its fields little-endian in order.
    pub fn read(buf: &[u8]) -> Request {
        // Byte by byte: Kani's decode proofs then see a request's op as the
        // constant it is; read through a chunk of the slice (`first_chunk`)
        // they lost it, walked every op, and took 30 times as long.
        let word = |i: usize| {
            let at = i * size_of::<u32>();
            u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
        };
        Request { op: word(0), channel: word(1), arg: word(2), flags: word(3) }
    }

    /// It at `buf`'s start, as `read` reads it.
    pub fn write(&self, buf: &mut [u8]) {
        let words = [self.op, self.channel, self.arg, self.flags].map(u32::to_le_bytes);
        buf[..REQUEST_HEAD].copy_from_slice(words.as_flattened());
    }
}

/// A response's head: the call it responds to (its request's op and channel,
/// so a journal of responses reads alone), the result (a count, or -errno),
/// and the host's time (ns since 1970, or 0: the guest's wall clock catches
/// up to it; the one place real time comes in); the op's data follows.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct Response {
    pub op: u32,
    pub channel: u32,
    pub result: i64,
    pub time: u64,
}

impl Response {
    /// The response to `call`, its time by the time rule (`brings_input`).
    pub fn to(call: &Hypercall, result: i64, time: u64) -> Response {
        let (Request { op, channel, .. }, ..) = call.parts();
        Response { op, channel, result, time: if call.brings_input() { time } else { 0 } }
    }

    /// The head at `buf`'s start, its fields little-endian in order.
    pub fn read(buf: &[u8]) -> Response {
        let u32_at = |at| u32::from_le_bytes(*buf[at..].first_chunk().unwrap());
        let u64_at = |at| u64::from_le_bytes(*buf[at..].first_chunk().unwrap());
        Response {
            op: u32_at(offset_of!(Response, op)),
            channel: u32_at(offset_of!(Response, channel)),
            result: u64_at(offset_of!(Response, result)) as i64,
            time: u64_at(offset_of!(Response, time)),
        }
    }

    /// It at `buf`'s start, as `read` reads it.
    pub fn write(&self, buf: &mut [u8]) {
        let mut put = |at: usize, field: &[u8]| buf[at..][..field.len()].copy_from_slice(field);
        put(offset_of!(Response, op), &self.op.to_le_bytes());
        put(offset_of!(Response, channel), &self.channel.to_le_bytes());
        put(offset_of!(Response, result), &self.result.to_le_bytes());
        put(offset_of!(Response, time), &self.time.to_le_bytes());
    }
}

pub const REQUEST_HEAD: usize = size_of::<Request>();
pub const RESPONSE_HEAD: usize = size_of::<Response>();

/// A POLL pair's channel and events.
pub fn interest(pair: &[u8; PAIR_SIZE]) -> (u32, u32) {
    let (channel, events) = pair.split_first_chunk().unwrap();
    (u32::from_le_bytes(*channel), u32::from_le_bytes(events.try_into().unwrap()))
}

/// The head at the start of `buf`.
///
/// # Safety
/// T is integers alone: no padding, bool, or references.
pub unsafe fn read_head<T>(buf: &[u8]) -> T {
    // SAFETY: the slice is `T`'s size (or the index panics), read
    // unaligned; any bytes are a `T` (the caller's).
    unsafe { buf[..size_of::<T>()].as_ptr().cast::<T>().read_unaligned() }
}

/// Put `head` at the start of `buf`; its data follows.
///
/// # Safety
/// T is integers alone: no padding, bool, or references.
pub unsafe fn write_head<T>(buf: &mut [u8], head: T) {
    // SAFETY: the slice is `T`'s size (or the index panics), written
    // unaligned; with no padding, every byte is set (the caller's).
    unsafe { buf[..size_of::<T>()].as_mut_ptr().cast::<T>().write_unaligned(head) }
}

// ## Internet addresses, as sockaddrs

/// A sockaddr's family (its first two bytes), and where an internet one's
/// port (big-endian, the same in both) and address are.
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
const SIN_PORT: usize = 2;
const SIN_ADDR: usize = 4;
const SIN6_ADDR: usize = 8;
const SOCKADDR_IN_SIZE: usize = 16;

/// What a sockaddr_in or sockaddr_in6 says, or None (another family, or
/// shorter than Linux takes: a sockaddr_in6 may leave out its scope id).
pub fn inet_addr(sa: &[u8]) -> Option<SocketAddr> {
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

/// `sa` as `sockaddr` writes it, or None: the only addresses a request holds.
fn inet_addr_exactly(sa: &[u8]) -> Option<SocketAddr> {
    inet_addr(sa).filter(|at| sockaddr(*at) == sa)
}

/// `at` as a sockaddr_in or a sockaddr_in6 (flow and scope 0).
pub fn sockaddr(at: SocketAddr) -> Vec<u8> {
    let head = |family: u16| [family.to_le_bytes(), at.port().to_be_bytes()].concat();
    match at.ip() {
        IpAddr::V4(ip) => [&head(AF_INET)[..], &ip.octets(), &[0; 8]].concat(),
        IpAddr::V6(ip) => [&head(AF_INET6)[..], &[0; 4], &ip.octets(), &[0; 4]].concat(),
    }
}

// ## The memory layout

/// The first 2 MiB, (start, end) of each part in the order they lie, each
/// ending at or before the next begins (asserted below): the boot page
/// tables, which the VMM writes (a PML4 and two PDPTs) and the kernel
/// extends; the kernel's one stack, down from the kernel; the kernel, a
/// flat binary linked at its slot's start (kernook-kernel/build.rs), all
/// of it and its bss within the slot (the host asserts it); and the call
/// area, `Shared`, which holds the boot block at boot.
pub const BOOT_PAGE_TABLES: (u64, u64) = (0x1000, 0x4000);
pub const KERNEL_STACK: (u64, u64) = (KERNEL_SLOT.0 - KERNEL_STACK_SIZE, KERNEL_SLOT.0);
pub const KERNEL_SLOT: (u64, u64) = (0x10_0000, 0x18_0000);
pub const HYPERCALL_AREA: (u64, u64) = (KERNEL_SLOT.1, FRAME_LISTS);
/// All the room below the kernel: the kernel recurses (an inode's parents
/// let go, a path's walk), and 20,000 nested directories once overflowed
/// a smaller one (tests/syscalls' deepdirs.rs).
const KERNEL_STACK_SIZE: u64 = KERNEL_SLOT.0 - BOOT_PAGE_TABLES.1;
const LAYOUT: [(u64, u64); 4] = [BOOT_PAGE_TABLES, KERNEL_STACK, KERNEL_SLOT, HYPERCALL_AREA];
const _: () = {
    let mut i = 1;
    while i < LAYOUT.len() {
        assert!(LAYOUT[i - 1].1 <= LAYOUT[i].0);
        i += 1;
    }
    assert!(HYPERCALL_AREA.0 + size_of::<Shared>() as u64 <= HYPERCALL_AREA.1);
};

pub const PAGE_SIZE: u64 = 4096;
/// The host's large pages, which back RAM above `small_pages_end`, and
/// what RELEASE gives back; RAM is a whole number of them, so each of the
/// image's files starts on one and the host and KVM map its page cache's
/// 2 MiB pieces whole.
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
/// Where the kernel's frame lists start, after the first 2 MiB: each
/// frame's share count, then the free list's entries, then its table of
/// the lower inodes' slots, then its heap's frames.
pub const FRAME_LISTS: u64 = 2 << 20;
/// The frame lists' bytes for each frame of RAM and the image: a frame's
/// share count, and a free frame's address.
pub const SHARE_COUNT_BYTES: u64 = 4;
pub const FREE_ENTRY_BYTES: u64 = 8;
pub const FRAME_LIST_BYTES: u64 = SHARE_COUNT_BYTES + FREE_ENTRY_BYTES;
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

/// A page-table entry's bits, and the entries in a table.
pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
/// Kept in the TLB across CR3 switches (with CR4.PGE): the kernel's half,
/// the same in every address space.
pub const GLOBAL: u64 = 1 << 8;
pub const TABLE_ENTRIES: usize = 512;

/// RAM and the image together: the 512 GiB the kernel's direct map covers.
pub const MEMORY_MAX: u64 = 512 << 30;
pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;

// ## The boot block, and the state the kernel starts in

/// The boot information's fixed part, at HYPERCALL_AREA's start, made by
/// the CLI (`Run::boot_block`) and copied in by the VMM: below 2 MiB with
/// the kernel, so that a run touches few of the host's 2 MiB pages, each of
/// which the host zeroes on first touch.
#[repr(C, packed)]
pub struct Boot {
    /// Where in the image its metadata is: after its layers, which lie
    /// oldest first from the end of RAM, each from a 2 MiB boundary.
    pub meta: u64,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// The random stream's seed (`nook run --seed`); 0, the default,
    /// leaves the kernel's fixed state as it is.
    pub seed: u32,
    pub argc: u32,
    pub envc: u32,
    /// Whether the kernel sends its log on channel LOG (`nook run --log`):
    /// only someone reading it asks, so a run nobody watches spends nothing
    /// on it. 1 or 0: a byte, not a bool, as the host reads a boot block
    /// back from a journal's bytes, where a bool's other values are UB.
    pub log: u8,
    /// RAM, in bytes.
    pub ram: u64,
}

/// The boot block: `head`, then each of `strings` (the command, its
/// environment, its working directory, the program's path) NUL-ended,
/// which no argument or variable can hold.
pub fn boot_block(head: Boot, strings: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Vec<u8> {
    let mut block = alloc::vec![0; size_of::<Boot>()];
    // SAFETY: a Boot is integers alone (packed: no padding; `log` a byte).
    unsafe { write_head(&mut block, head) };
    strings.into_iter().for_each(|s| block.extend(s.as_ref().iter().chain(&[0])));
    block
}

/// A boot block's head, and its strings without their NULs (past the
/// last, the rest of `block`'s bytes as more).
pub fn read_boot(block: &[u8]) -> (Boot, impl Iterator<Item = &[u8]>) {
    // SAFETY: a Boot is integers alone (packed: no padding; `log` a byte).
    let head = unsafe { read_head(block) };
    (head, block[size_of::<Boot>()..].split(|&b| b == 0))
}

/// The kernel's code and data segment selectors, Linux's: the VMM starts
/// the vCPU in them, and the kernel's GDT has them.
pub const KERNEL_CS: u64 = 0x10;
pub const KERNEL_DS: u64 = 0x18;
/// The base of the user selectors `sysret` sets (STAR's, which the VMM
/// sets): the 32-bit code segment, then the kernel's user data and code
/// (its arch.rs).
pub const USER32_CS: u64 = 0x23;
/// rflags' bit 1, always set: the VMM starts the vCPU with it, the kernel
/// a program.
pub const RFLAGS_RESERVED: u64 = 1 << 1;
/// rflags bits: TF single-steps (a trap after each instruction); IF lets
/// interrupts in; DF makes string instructions run backwards; IOPL is a
/// program's I/O privilege; NT a 32-bit task switch's leftover; AC turns
/// on alignment checks. `syscall` clears them all (SFMASK, the VMM's).
pub const RFLAGS_TF: u64 = 1 << 8;
pub const RFLAGS_IF: u64 = 1 << 9;
pub const RFLAGS_DF: u64 = 1 << 10;
pub const RFLAGS_IOPL: u64 = 3 << 12;
pub const RFLAGS_NT: u64 = 1 << 14;
pub const RFLAGS_AC: u64 = 1 << 18;

/// The extended state the VMM enables (XCR0: x87, SSE, and AVX), all
/// the guest's CPU has (the VMM's CPUID), and the size of its xsave area:
/// the legacy area and header, 576 bytes, and AVX's 256.
pub const XCR0: u64 = 0b111;
pub const XSAVE_SIZE: usize = 832;

/// The MSRs that syscall uses: the VMM sets STAR and SFMASK, the kernel
/// LSTAR (where it enters).
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_SFMASK: u32 = 0xc000_0084;
/// The syscall MSRs, which a copy of the vCPU must keep (EFER and the FS
/// and GS bases are in KVM's special registers).
pub const KERNEL_MSRS: [u32; 3] = [MSR_STAR, MSR_LSTAR, MSR_SFMASK];
/// All the MSRs the guest may read or write, those the kernel writes (the
/// VMM's filter refuses any other): LSTAR, and the FS and GS bases.
pub const MSR_FS_BASE: u32 = 0xc000_0100;
pub const MSR_GS_BASE: u32 = 0xc000_0101;
pub const GUEST_MSRS: [u32; 3] = [MSR_LSTAR, MSR_FS_BASE, MSR_GS_BASE];

/// The kernel's release and version as programs see them (uname, and
/// /proc/version, our layer's file: the CLI's `import::ETC`, checked
/// against these): a Linux new enough for what they check.
pub const UTS_RELEASE: &str = "6.8.0";
pub const UTS_VERSION: &str = "#1 SMP";

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot block reads back as written: its head, and each string, an
    /// empty one too, then the empty rest.
    #[test]
    fn boot_block_round_trips() {
        let head = Boot { meta: 1, boot_time_ns: 2, seed: 3, argc: 2, envc: 1, log: 1, ram: 4 };
        let block = boot_block(head, ["sh", "", "A=b", "/"]);
        let (boot, strings) = read_boot(&block);
        let fields =
            (boot.meta, boot.boot_time_ns, boot.seed, boot.argc, boot.envc, boot.log, boot.ram);
        assert_eq!(fields, (1, 2, 3, 2, 1, 1, 4));
        let strings: Vec<&[u8]> = strings.collect();
        assert_eq!(strings, [&b"sh"[..], b"", b"A=b", b"/", b""]);
    }

    /// Every operation reads back as written: decode after encode is the
    /// identity, and the bytes decode makes it from encode again.
    #[test]
    fn hypercalls_round_trip() {
        let channel = Channel::new(FIRST_DIALED).unwrap();
        let last = Channel::new(FIRST_DIALED + POLL_ROOM as u32 - 1).unwrap();
        let to: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let v6: SocketAddr = "[::1]:443".parse().unwrap();
        let pairs = [[0, 0, 0, 0, 1, 0, 0, 0], [4, 0, 0, 0, 4, 0, 1, 0]];
        let pages = [(4 * HUGE_PAGE_SIZE).to_le_bytes()];
        let calls = [
            Dial { channel, kind: Kind::Tcp { to } },
            Dial { channel: last, kind: Kind::Tcp { to: v6 } },
            Dial { channel, kind: Kind::Icmp { v6: true } },
            Dial { channel, kind: Kind::Udp { v6: false, to: None } },
            Dial { channel, kind: Kind::Udp { v6: true, to: Some(v6) } },
            Listen { channel, port: 8080 },
            Accept { listener: channel, into: last },
            ReadStdin { most: MAX_READ },
            Read { channel, most: 7, peek: true },
            Write { channel, to: None, bytes: b"bytes" },
            Write { channel, to: Some(v6), bytes: b"datagram" },
            Write { channel, to: Some(to), bytes: b"" },
            WriteOutput { stream: Stream::Log, bytes: b"log" },
            Hangup { channel, how: How::Write },
            Hangup { channel: last, how: How::All },
            Poll { timeout: FOREVER, free_frames: 9, interests: &pairs },
            Release { pages: &pages },
            Exit { code: 255 },
            Panic,
        ];
        for call in calls {
            let mut buf = alloc::vec![0; 256];
            let len = call.encode(&mut buf);
            assert_eq!(Hypercall::decode(&buf[..len]), Ok(call));
        }
    }

    /// The host's time only on a response to a call that brings input,
    /// -errno or not.
    #[test]
    fn only_input_is_timed() {
        let channel = Channel::new(FIRST_DIALED).unwrap();
        let read = Read { channel, most: 7, peek: false };
        let write = Write { channel, to: None, bytes: b"x" };
        let times = [(read, 3), (read, -11), (write, 1)].map(|(call, n)| Response::to(&call, n, 9));
        assert_eq!(times.map(|response| response.time), [9, 9, 0]);
    }

    /// A field out of its range is no `Hypercall`: a channel not dialed, a
    /// READ past what a response holds, an exit code past a byte, a POLL
    /// with no pairs, an event no POLL awaits, a page not 2 MiB-aligned, a
    /// stdio channel read or written against its rules, an address cut short.
    #[test]
    fn hypercalls_out_of_range_are_refused() {
        let request = |op, channel, arg, flags, data: &[u8]| {
            let mut buf = alloc::vec![0; REQUEST_HEAD];
            Request { op, channel, arg, flags }.write(&mut buf);
            buf.extend(data);
            Hypercall::decode(&buf).is_err()
        };
        let forever = FOREVER.to_le_bytes();
        assert!(request(HANGUP, STDOUT, 0, 3, &[]));
        assert!(request(HANGUP, FIRST_DIALED + POLL_ROOM as u32, 0, 3, &[]));
        assert!(request(READ, FIRST_DIALED, MAX_READ as u32 + 1, 0, &[]));
        assert!(request(EXIT, 0, KERNEL_PANIC + 1, 0, &[]));
        assert!(request(POLL, 0, 0, 0, &forever));
        assert!(request(POLL, 0, 0, 0, &[&forever[..], &[4, 0, 0, 0, 2, 0, 0, 0]].concat()));
        assert!(request(RELEASE, 0, 0, 0, &4096u64.to_le_bytes()));
        assert!(request(DIAL, FIRST_DIALED, 0, TCP, &[1, 0, 0, 0]));
        assert!(request(17, 0, 0, 0, &[]));
        let d = FIRST_DIALED;
        assert!(request(DIAL, d, 0, 3, &[]) && request(DIAL, d, 0, UDP, &[1, 0, 0, 0]));
        assert!(request(HANGUP, d, 0, 4, &[]) && request(READ, d, 0, 2, &[]));
        assert!(request(LISTEN, d, 1 << 16, 0, &[]) && request(ACCEPT, d, STDIN, 0, &[]));
        assert!(request(READ, STDIN, 0, 1, &[]) && request(READ, STDOUT, 0, 0, &[]));
        let to = sockaddr("10.0.0.1:53".parse().unwrap());
        assert!(request(WRITE, STDIN, 0, 0, b"x") && request(WRITE, STDOUT, 0, TO, &to));
        assert!(request(WRITE, d, 0, TO, &to[..15]) && request(WRITE, d, 0, 2, b"x"));
        assert!(request(WRITE, STDERR, 0, TO, &to) && request(WRITE, LOG, 0, TO, &to));
        assert!(request(DIAL, d, 0, TCP | IPV6, &to));
    }

    /// A request's bytes, as the VMM reads them: the head's four words,
    /// then its data (a datagram's address, then its bytes; a POLL's
    /// timeout, then its pairs).
    #[test]
    fn hypercalls_on_the_wire() {
        let words = |words: &[u32]| words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
        let mut buf = [0u8; 64];
        let channel = Channel::new(FIRST_DIALED).unwrap();
        let to: SocketAddr = "10.0.0.1:53".parse().unwrap();
        let len = Write { channel, to: Some(to), bytes: b"q" }.encode(&mut buf);
        let address = [&[2, 0, 0, 53, 10, 0, 0, 1][..], &[0; 8]].concat();
        let want = [words(&[WRITE, FIRST_DIALED, 0, TO]), address, b"q".to_vec()].concat();
        assert_eq!(&buf[..len], &want[..]);
        let pairs = [[0, 0, 0, 0, 1, 0, 0, 0]];
        let len = Poll { timeout: 7, free_frames: 3, interests: &pairs }.encode(&mut buf);
        let want = [words(&[POLL, 0, 3, 0, 7, 0, STDIN, 1])].concat();
        assert_eq!(&buf[..len], &want[..]);
        let len = WriteOutput { stream: Stream::Stderr, bytes: b"e" }.encode(&mut buf);
        assert_eq!(&buf[..len], &[words(&[WRITE, STDERR, 0, 0]), b"e".to_vec()].concat()[..]);
    }
}

#[cfg(kani)]
mod proofs;
