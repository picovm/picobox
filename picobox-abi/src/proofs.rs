//! Kani's proofs (`cargo kani -p picobox-abi -Z stubbing`): what
//! fuzz/decode.rs samples, proved for every request up to a length. Run by
//! hand, so setup.sh leaves Kani out: `cargo install --locked
//! kani-verifier && cargo kani setup`, here, as its setup needs a toolchain.

use super::*;
use Hypercall::*;
use core::net::{IpAddr, SocketAddr};

/// A request as the VMM lets one through (a head at least), of any
/// length up to N, of any bytes.
fn any_request<const N: usize>(bytes: &[u8; N]) -> &[u8] {
    let len: usize = kani::any_where(|&len| (REQUEST_HEAD..=N).contains(&len));
    &bytes[..len]
}

/// The refusal's message stubbed out: formatting it (core::fmt, all
/// of it symbolic) is most of a proof's cost, an N = 32 proof from
/// 109 s to over 18 min, and it formats four integers.
fn no_message(_: core::fmt::Arguments) -> alloc::string::String {
    alloc::string::String::new()
}

/// Every slice a decoded call holds lies within its request.
#[kani::proof]
#[kani::unwind(65)]
#[kani::stub(alloc::fmt::format, no_message)]
fn decoded_slices_within_request() {
    let bytes: [u8; 64] = kani::any();
    let request = any_request(&bytes);
    let Ok(call) = Hypercall::decode(request) else { return };
    let slice = match call {
        Send { bytes, .. } => bytes,
        Poll { channels, .. } => channels.as_flattened(),
        _ => return,
    };
    let within = request.as_ptr_range();
    let at = slice.as_ptr_range();
    assert!(within.start <= at.start && at.end <= within.end);
}

/// What a fixed channel takes, whatever the request: output on any (a
/// SEND with no address), and CONTROL read (no peek) and awaited; every
/// other call is on a dialed channel. So a taken-over kernel can't make the
/// host treat its output or commands as a socket.
#[kani::proof]
#[kani::unwind(65)]
#[kani::stub(alloc::fmt::format, no_message)]
fn fixed_channels_take_only_their_calls() {
    let bytes: [u8; 64] = kani::any();
    let Ok(call) = Hypercall::decode(any_request(&bytes)) else { return };
    let awaitable =
        |number| number == CONTROL || Channel::new(number).is_some_and(Channel::is_dialed);
    // The fixed channels' calls are reached, so the assertion isn't vacuous for them.
    kani::cover!(matches!(call, Recv { channel: Channel::CONTROL, .. }));
    kani::cover!(matches!(call, Send { channel: Channel::STDOUT, .. }));
    kani::cover!(matches!(call, Poll { channels, .. } if unpair(&channels[0]).0 == CONTROL));
    let allowed = match call {
        Dial { channel, .. } | Listen { channel, .. } | Hangup { channel, .. } => {
            channel.is_dialed()
        }
        Accept { listener, into } => listener.is_dialed() && into.is_dialed(),
        Recv { channel, peek, .. } => channel.is_dialed() || (channel == Channel::CONTROL && !peek),
        Send { channel, to, .. } => channel.is_dialed() || to.is_none(),
        Poll { channels, .. } => channels.iter().all(|pair| awaitable(unpair(pair).0)),
    };
    assert!(allowed);
}

/// Any channel `Channel::new` makes, any dialed one, and any internet
/// address.
fn any_channel() -> Channel {
    let channel = Channel::new(kani::any());
    kani::assume(channel.is_some());
    channel.unwrap()
}
fn any_dialed() -> Channel {
    let channel = any_channel();
    kani::assume(channel.is_dialed());
    channel
}
fn any_address() -> SocketAddr {
    let ip = if kani::any() {
        IpAddr::from(kani::any::<[u8; 4]>())
    } else {
        IpAddr::from(kani::any::<[u8; 16]>())
    };
    SocketAddr::new(ip, kani::any())
}

/// decode(encode(call)) is the call, for every operation with its
/// fields anywhere in their ranges, its bytes up to 8, and one POLL pair
/// (a second pair took it to 7.6 GiB of its 8 GiB cap; 16 bytes and an
/// unwind of 65 passed 5 GB; an unwind of 25 leaves a memcmp unwound).
#[kani::proof]
#[kani::unwind(33)]
#[kani::stub(alloc::fmt::format, no_message)]
fn hypercalls_round_trip() {
    let data: [u8; 8] = kani::any();
    let bytes = &data[..kani::any_where(|&len: &usize| len <= data.len())];
    let pairs: [[u8; 8]; 1] = kani::any();
    let channels = &pairs[..];
    for pair in channels {
        let (number, events) = pair.split_at(size_of::<u32>());
        let number = u32::from_le_bytes(number.try_into().unwrap());
        let events = u32::from_le_bytes(events.try_into().unwrap());
        kani::assume(number == CONTROL || Channel::new(number).is_some_and(Channel::is_dialed));
        kani::assume(events & !AWAITABLE == 0);
    }
    let channel = any_dialed();
    let most = kani::any_where(|&most: &usize| most <= MAX_RECV);
    let call = match kani::any::<u8>() {
        0 => Dial { channel, kind: DialKind::Tcp { to: any_address() } },
        1 => {
            let to = if kani::any() { Some(any_address()) } else { None };
            Dial { channel, kind: DialKind::Udp { v6: kani::any(), to } }
        }
        2 => Dial { channel, kind: DialKind::Icmp { v6: kani::any() } },
        3 => Listen { channel, port: kani::any() },
        4 => Accept { listener: channel, into: any_dialed() },
        5 => Recv { channel: Channel::CONTROL, most, peek: false },
        6 => Recv { channel, most, peek: kani::any() },
        7 => {
            let to = if kani::any() { Some(any_address()) } else { None };
            Send { channel, to, bytes }
        }
        8 => Send { channel: any_channel(), to: None, bytes },
        9 => {
            let how = [How::Read, How::Write, How::Both, How::All];
            Hangup { channel, how: how[kani::any_where(|&i: &usize| i < 4)] }
        }
        _ => Poll { channels, timeout: kani::any() },
    };
    let mut buf = [0u8; REQUEST_HEAD + SOCKADDR_IN6_SIZE + 8];
    let len = call.encode(&mut buf);
    assert!(Hypercall::decode(&buf[..len]) == Ok(call));
}

/// `decode` never panics for a request with this op, whatever its
/// other bytes and length: a harness an op, as CBMC's symex walks
/// every arm of decode's match for a symbolic op (unpruned by
/// assumptions), the cost of all ops in one proof.
fn decode_op_never_panics<const N: usize>(op: u32) {
    let mut bytes: [u8; N] = kani::any();
    bytes[..size_of::<u32>()].copy_from_slice(&op.to_le_bytes());
    let _ = Hypercall::decode(any_request(&bytes));
}

/// A harness per op for requests up to $n bytes, and one for any op
/// that is none of them.
macro_rules! per_op {
    ($n:literal, $unwind:literal) => {
        use super::*;
        per_op!(@ $n, $unwind, dial = DIAL, listen = LISTEN, accept = ACCEPT,
            recv = RECV, send = SEND, hangup = HANGUP, poll = POLL,
            unknown = kani::any_where(|&op: &u32| op == 0 || op > POLL));
    };
    (@ $n:literal, $unwind:literal, $($name:ident = $op:expr),*) => {$(
        #[kani::proof]
        #[kani::unwind($unwind)]
        #[kani::stub(alloc::fmt::format, no_message)]
        fn $name() {
            decode_op_never_panics::<$n>($op);
        }
    )*};
}
mod n32 {
    per_op!(32, 33);
}
mod n64 {
    per_op!(64, 65);
}
