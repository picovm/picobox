//! The hypercall: its calls, and the request and response heads.

use core::mem::offset_of;
use core::net::SocketAddr;

use crate::{HUGE_PAGE_SIZE, inet_addr, inet_addr_exactly, sockaddr};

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
    RECV = 4,
    SEND = 5,
    HANGUP = 6,
    POLL = 7,
    RELEASE = 8,
    EXIT = 9,
}

/// EXIT's code for a kernel panic (its console says why): past any program's,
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

/// The most one SEND carries, and one RECV brings (past a datagram's
/// sender: a sockaddr_in6's size).
pub const MAX_SEND: usize = 256 << 10;
pub const MAX_RECV: usize = RESPONSE_AREA - RESPONSE_HEAD - SOCKADDR_IN6_SIZE;
pub const SOCKADDR_IN6_SIZE: usize = 28;
/// The call area, request and response, is 2 MAX_SEND: as much as
/// HYPERCALL_AREA holds (memory.rs's assert).
const RESPONSE_AREA: usize = MAX_SEND - REQUEST_HEAD;

/// The fixed channels, there from boot; dialed ones are numbered from
/// FIRST_DIALED, at most POLL_ROOM of them with CONTROL (as many as one POLL
/// lists, after its timeout). CONTROL: our init's fd 0, both ways: the
/// exec protocol's messages, the host's in and init's out (a command's
/// exit), out of band, as no other process can reach it (picobox-init's).
pub const CONTROL: u32 = 0;
pub const STDOUT: u32 = 1;
pub const STDERR: u32 = 2;
pub const CONSOLE: u32 = 3;
pub const FIRST_DIALED: u32 = 4;
/// A number of its own, not what a request holds: a guest's channels
/// (net.rs's `PAST_DIALED`) and the syscalls tier's count of refusals
/// (`manychannels`) follow from it, not from MAX_SEND.
pub const POLL_ROOM: usize = 8191;
const _: () = assert!(size_of::<u64>() + POLL_ROOM * PAIR_SIZE <= MAX_SEND);
/// A POLL's pair: a channel and its events, u32s.
const PAIR_SIZE: usize = 2 * size_of::<u32>();

/// The call area at HYPERCALL_AREA: the guest writes `request`, the VMM
/// `response`. A request's data is 256 KiB, so a program's power-of-two
/// write goes out in whole SENDs.
#[repr(C)]
pub struct Shared {
    pub request: [u8; REQUEST_HEAD + MAX_SEND],
    pub response: [u8; RESPONSE_AREA],
}

/// A channel's number, a fixed one or a dialed one (FIRST_DIALED to
/// FIRST_DIALED + POLL_ROOM), made only by `new`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Channel(u32);

impl Channel {
    pub fn new(number: u32) -> Option<Channel> {
        (number < FIRST_DIALED + POLL_ROOM as u32).then_some(Channel(number))
    }
    pub fn number(self) -> u32 {
        self.0
    }
    /// The fixed channels, by name.
    pub const CONTROL: Channel = Channel(CONTROL);
    pub const STDOUT: Channel = Channel(STDOUT);
    pub const STDERR: Channel = Channel(STDERR);
    pub const CONSOLE: Channel = Channel(CONSOLE);
    /// Whether the guest dialed it, rather than a fixed one.
    pub fn dialed(self) -> bool {
        self.0 >= FIRST_DIALED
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

/// What a HANGUP ends: a direction, Linux's SHUT_RD, SHUT_WR, and SHUT_RDWR
/// (the channel stays); or `All`, the channel, as close(2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum How {
    Read,
    Write,
    Both,
    All,
}

/// A SEND's flags: TO, its data starting with where to (a sockaddr).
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
/// `port` on the host, at the environment's own loopback address (a free one or `--publish`'s;
/// EACCES with `--no-publish`: the CLI's `respond.rs`), whose `Accept`s take each
/// connection on a channel of the guest's choice; a `Send` goes to its
/// channel's peer, or `to` (a datagram's), as write(2) and sendto(2); a
/// `Hangup` ends a direction or the channel; a `Poll` lists its channels,
/// (channel, events) pairs, u32s, each channel once, after its timeout; `Release`
/// gives back 2 MiB pages, by address. A RECV and a SEND take a fixed
/// channel as a dialed one, by `decode`'s rule of which takes which;
/// every other call, a dialed one alone. `Panic` is an EXIT whose code
/// is `KERNEL_PANIC`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hypercall<'a> {
    Dial { channel: Channel, kind: Kind },
    Listen { channel: Channel, port: u16 },
    Accept { listener: Channel, into: Channel },
    Recv { channel: Channel, most: usize, peek: bool },
    Send { channel: Channel, to: Option<SocketAddr>, bytes: &'a [u8] },
    Hangup { channel: Channel, how: How },
    Poll { channels: &'a [[u8; PAIR_SIZE]], timeout: u64 },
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
            Recv { channel, most, peek } => {
                (RECV, channel.0, most as u32, peek as u32, Fixed::None, none)
            }
            Send { channel, to, bytes } => {
                let flags = if to.is_some() { TO } else { 0 };
                (SEND, channel.0, 0, flags, to.map_or(Fixed::None, Fixed::Address), bytes)
            }
            Hangup { channel, how } => (HANGUP, channel.0, 0, how as u32, Fixed::None, none),
            Poll { channels, timeout } => {
                (POLL, 0, 0, 0, Fixed::Timeout(timeout), channels.as_flattened())
            }
            Release { pages } => (RELEASE, 0, 0, 0, Fixed::None, pages.as_flattened()),
            Exit { code } => (EXIT, 0, code.into(), 0, Fixed::None, none),
            Panic => (EXIT, 0, KERNEL_PANIC, 0, Fixed::None, none),
        };
        (Request { op, channel, arg, flags }, fixed, bytes)
    }

    /// The request in `request` (a head at least), or why it is one the
    /// kernel never makes (a field out of its range, a channel not dialed
    /// where only a dialed one goes,
    /// an address not an internet one, data cut short; fields and bytes an
    /// operation doesn't read are ignored, as nothing past here reads
    /// them, so they can't reach the host): the guest's kernel is ours, but
    /// a program may have taken it over, so this is the boundary's check,
    /// and the only way to a `Hypercall`.
    pub fn decode(request: &[u8]) -> Result<Hypercall<'_>, alloc::string::String> {
        let Request { op, channel: number, arg, flags } = Request::read(request);
        let data = &request[REQUEST_HEAD..];
        let channel = Channel::new(number);
        let dialed = |number| Channel::new(number).filter(|channel| channel.dialed());
        let most = (arg as usize <= MAX_RECV).then_some(arg as usize);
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
                    Dial { channel: dialed(number)?, kind }
                }
                LISTEN => Listen { channel: dialed(number)?, port: arg.try_into().ok()? },
                ACCEPT => Accept { listener: dialed(number)?, into: dialed(arg)? },
                // Which fixed channel takes which: CONTROL alone is
                // read, with no peek; any is written, with no address.
                RECV => match (number, flags) {
                    (CONTROL, 0) => Recv { channel: channel?, most: most?, peek: false },
                    (_, 0 | 1) => Recv { channel: dialed(number)?, most: most?, peek: flags == 1 },
                    _ => return None,
                },
                SEND => match flags {
                    0 => Send { channel: channel?, to: None, bytes: data },
                    TO => {
                        let to = inet_addr(data)?;
                        let bytes = data.strip_prefix(&sockaddr(to)[..])?;
                        Send { channel: dialed(number)?, to: Some(to), bytes }
                    }
                    _ => return None,
                },
                HANGUP => {
                    let hows = [How::Read, How::Write, How::Both, How::All];
                    Hangup { channel: dialed(number)?, how: *hows.get(flags as usize)? }
                }
                POLL => {
                    let (timeout, pairs) = data.split_first_chunk()?;
                    let (channels, []) = pairs.as_chunks() else { return None };
                    let awaitable = |pair: &[u8; PAIR_SIZE]| {
                        let (number, events) = unpair(pair);
                        let known = number == CONTROL || dialed(number).is_some();
                        known && events & !AWAITABLE == 0
                    };
                    if channels.is_empty() || !channels.iter().all(awaitable) {
                        return None;
                    }
                    let timeout = u64::from_le_bytes(*timeout);
                    Poll { channels, timeout }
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

    /// The time rule: whether its response may bring input from outside
    /// (stdin, the network), the only responses that may carry the host's
    /// time, -errno or not (a live host gives an -errno none, nor a POLL's
    /// own timeout: respond.rs's `timed_out`). `Response::to` keeps a time
    /// by it, and `check_response` tests one.
    pub fn brings_input(&self) -> bool {
        matches!(self, Recv { .. } | Accept { .. } | Poll { .. })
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

/// A POLL pair of a channel and its events: `unpair` reads it back.
pub fn pair((id, events): (u32, u32)) -> [u8; PAIR_SIZE] {
    let mut pair = [0; 8];
    pair[..4].copy_from_slice(&id.to_le_bytes());
    pair[4..].copy_from_slice(&events.to_le_bytes());
    pair
}

/// A POLL pair's channel and events.
pub fn unpair(pair: &[u8; PAIR_SIZE]) -> (u32, u32) {
    let (channel, events) = pair.split_first_chunk().unwrap();
    (u32::from_le_bytes(*channel), u32::from_le_bytes(events.try_into().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Every operation reads back as written: decode after encode is the
    /// identity, and the bytes decode makes it from encode again.
    #[test]
    fn hypercalls_round_trip() {
        let channel = Channel::new(FIRST_DIALED).unwrap();
        let last = Channel::new(FIRST_DIALED + POLL_ROOM as u32 - 1).unwrap();
        let to: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let v6: SocketAddr = "[::1]:443".parse().unwrap();
        let pairs = [[0, 0, 0, 0, 1, 0, 0, 0], [5, 0, 0, 0, 4, 0, 1, 0]];
        let pages = [(4 * HUGE_PAGE_SIZE).to_le_bytes()];
        let calls = [
            Dial { channel, kind: Kind::Tcp { to } },
            Dial { channel: last, kind: Kind::Tcp { to: v6 } },
            Dial { channel, kind: Kind::Icmp { v6: true } },
            Dial { channel, kind: Kind::Udp { v6: false, to: None } },
            Dial { channel, kind: Kind::Udp { v6: true, to: Some(v6) } },
            Listen { channel, port: 8080 },
            Accept { listener: channel, into: last },
            Recv { channel: Channel::CONTROL, most: MAX_RECV, peek: false },
            Recv { channel, most: 7, peek: true },
            Send { channel, to: None, bytes: b"bytes" },
            Send { channel, to: Some(v6), bytes: b"datagram" },
            Send { channel, to: Some(to), bytes: b"" },
            Send { channel: Channel::CONSOLE, to: None, bytes: b"log" },
            Hangup { channel, how: How::Write },
            Hangup { channel: last, how: How::All },
            Poll { channels: &pairs, timeout: FOREVER },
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
        let recv = Recv { channel, most: 7, peek: false };
        let send = Send { channel, to: None, bytes: b"x" };
        let times = [(recv, 3), (recv, -11), (send, 1)].map(|(call, n)| Response::to(&call, n, 9));
        assert_eq!(times.map(|response| response.time), [9, 9, 0]);
    }

    /// A field out of its range is no `Hypercall`: a channel not dialed, a
    /// RECV past what a response holds, an exit code past a byte, a POLL
    /// with no pairs, an event no POLL awaits, a page not 2 MiB-aligned, a
    /// fixed channel read, written, or dialed against its rules, an
    /// address cut short.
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
        assert!(request(RECV, FIRST_DIALED, MAX_RECV as u32 + 1, 0, &[]));
        assert!(request(EXIT, 0, KERNEL_PANIC + 1, 0, &[]));
        assert!(request(POLL, 0, 0, 0, &forever));
        assert!(request(POLL, 0, 0, 0, &[&forever[..], &[4, 0, 0, 0, 2, 0, 0, 0]].concat()));
        assert!(request(RELEASE, 0, 0, 0, &4096u64.to_le_bytes()));
        assert!(request(DIAL, FIRST_DIALED, 0, TCP, &[1, 0, 0, 0]));
        assert!(request(17, 0, 0, 0, &[]));
        let d = FIRST_DIALED;
        assert!(request(DIAL, d, 0, 3, &[]) && request(DIAL, d, 0, UDP, &[1, 0, 0, 0]));
        assert!(request(HANGUP, d, 0, 4, &[]) && request(RECV, d, 0, 2, &[]));
        assert!(request(LISTEN, d, 1 << 16, 0, &[]) && request(ACCEPT, d, CONTROL, 0, &[]));
        assert!(request(RECV, CONTROL, 0, 1, &[]) && request(RECV, STDOUT, 0, 0, &[]));
        let to = sockaddr("10.0.0.1:53".parse().unwrap());
        assert!(request(SEND, CONTROL, 0, TO, &to) && request(SEND, STDOUT, 0, TO, &to));
        assert!(request(SEND, d, 0, TO, &to[..15]) && request(SEND, d, 0, 2, b"x"));
        assert!(request(SEND, STDERR, 0, TO, &to) && request(SEND, CONSOLE, 0, TO, &to));
        assert!(request(DIAL, d, 0, TCP | IPV6, &to));
        assert!(request(DIAL, CONSOLE, 0, ICMP, &[]) && request(LISTEN, CONTROL, 80, 0, &[]));
        assert!(request(HANGUP, CONTROL, 0, 3, &[]) && request(ACCEPT, CONTROL, d, 0, &[]));
        assert!(request(RECV, CONSOLE, 1, 0, &[]) && request(RECV, STDERR, 1, 0, &[]));
        assert!(request(POLL, 0, 0, 0, &[&forever[..], &pair((STDOUT, 1))].concat()));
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
        let len = Send { channel, to: Some(to), bytes: b"q" }.encode(&mut buf);
        let address = [&[2, 0, 0, 53, 10, 0, 0, 1][..], &[0; 8]].concat();
        let want = [words(&[SEND, FIRST_DIALED, 0, TO]), address, b"q".to_vec()].concat();
        assert_eq!(&buf[..len], &want[..]);
        let pairs = [[0, 0, 0, 0, 1, 0, 0, 0]];
        let len = Poll { channels: &pairs, timeout: 7 }.encode(&mut buf);
        let want = [words(&[POLL, 0, 0, 0, 7, 0, CONTROL, 1])].concat();
        assert_eq!(&buf[..len], &want[..]);
        let stderr = Channel::STDERR;
        let len = Send { channel: stderr, to: None, bytes: b"e" }.encode(&mut buf);
        assert_eq!(&buf[..len], &[words(&[SEND, STDERR, 0, 0]), b"e".to_vec()].concat()[..]);
    }
}
