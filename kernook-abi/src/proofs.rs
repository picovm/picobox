//! Kani's proofs (`cargo kani -p kernook-abi`): what
//! fuzz/decode.rs samples, proved for every request up to a length.

use super::*;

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
#[kani::unwind(33)]
#[kani::stub(alloc::fmt::format, no_message)]
fn decoded_slices_within_request() {
    let bytes: [u8; 32] = kani::any();
    let request = any_request(&bytes);
    let Ok(call) = Hypercall::decode(request) else { return };
    let slice = match call {
        Send { bytes, .. } | SendTo { bytes, .. } | WriteOutput { bytes, .. } => bytes,
        Wait { interests, .. } => interests.as_flattened(),
        Release { pages } => pages.as_flattened(),
        _ => return,
    };
    let within = request.as_ptr_range();
    let at = slice.as_ptr_range();
    assert!(within.start <= at.start && at.end <= within.end);
}

/// Any channel `Channel::new` makes, and any internet address.
fn any_channel() -> Channel {
    let channel = Channel::new(kani::any());
    kani::assume(channel.is_some());
    channel.unwrap()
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
/// fields anywhere in their ranges, its bytes up to 8, its WAIT pairs
/// and RELEASE pages up to two (16 bytes and an unwind of 65 passed
/// 5 GB).
#[kani::proof]
#[kani::unwind(33)]
#[kani::stub(alloc::fmt::format, no_message)]
fn hypercalls_round_trip() {
    let data: [u8; 8] = kani::any();
    let bytes = &data[..kani::any_where(|&len: &usize| len <= data.len())];
    let pairs: [[u8; 8]; 2] = kani::any();
    let interests = &pairs[..kani::any_where(|&n: &usize| 1 <= n && n <= 2)];
    for pair in interests {
        let (number, events) = pair.split_at(size_of::<u32>());
        let number = u32::from_le_bytes(number.try_into().unwrap());
        let events = u32::from_le_bytes(events.try_into().unwrap());
        let pollin_pollout_edge = 0x1 | 0x4 | EDGE;
        kani::assume(number == STDIN || Channel::new(number).is_some());
        kani::assume(events & !pollin_pollout_edge == 0);
    }
    let addresses = kani::any::<[u64; 2]>().map(u64::to_le_bytes);
    let pages = &addresses[..kani::any_where(|&n: &usize| n <= 2)];
    for page in pages {
        kani::assume(u64::from_le_bytes(*page).is_multiple_of(HUGE_PAGE_SIZE));
    }
    let channel = any_channel();
    let most = kani::any_where(|&most: &usize| most <= MAX_RECV);
    let call = match kani::any::<u8>() {
        0 => Connect { channel, to: any_address() },
        1 => ConnectStatus { channel, to: any_address() },
        2 => Datagram {
            channel,
            v6: kani::any(),
            protocol: if kani::any() { Protocol::Udp } else { Protocol::Icmp },
        },
        3 => Listen { channel, port: kani::any() },
        4 => Accept { listener: channel, into: any_channel() },
        5 => ReadStdin { most },
        6 => Recv { channel, most, peek: kani::any() },
        7 => Send { channel, bytes },
        8 => SendTo { channel, to: any_address(), bytes },
        9 => {
            let stream = [Stream::Stdout, Stream::Stderr, Stream::Log];
            WriteOutput { stream: stream[kani::any_where(|&i: &usize| i < 3)], bytes }
        }
        10 => {
            let how = [How::Read, How::Write, How::Both];
            Shutdown { channel, how: how[kani::any_where(|&i: &usize| i < 3)] }
        }
        11 => Close { channel },
        12 => Wait { timeout: kani::any(), freed: kani::any(), interests },
        13 => Release { pages },
        14 => Exit { code: kani::any() },
        _ => Panic,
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
        per_op!(@ $n, $unwind, connect = CONNECT, connect_status = CONNECT_STATUS,
            datagram = DATAGRAM, listen = LISTEN, accept = ACCEPT,
            read_stdin = READ_STDIN, recv = RECV, send = SEND, send_to = SEND_TO,
            write_output = WRITE_OUTPUT, shutdown = SHUTDOWN, close = CLOSE,
            wait = WAIT, release = RELEASE, exit = EXIT, panic = PANIC,
            unknown = kani::any_where(|&op: &u32| op == 0 || op > PANIC));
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
mod n128 {
    per_op!(128, 129);
}
