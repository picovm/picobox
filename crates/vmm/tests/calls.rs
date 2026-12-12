//! The calls as the host answers them (`Host::call`): stdin, and the
//! dialed channels as host sockets (`Net`). Only a WAIT waits, and only
//! answers that bring something from outside carry its time.

use kernook_abi::*;
use kernook_vmm::{Host, Net};
use std::io::{self, Read, Write};
use std::net::TcpListener;

/// Stdin a chunk at a time, its reads counted, at time 7.
struct Input(Vec<&'static [u8]>, usize);

impl Host for Input {
    fn stdout(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn log(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let chunk = self.0.remove(0);
        buf[..chunk.len()].copy_from_slice(chunk);
        self.1 += 1;
        Ok(chunk.len())
    }
    fn now(&mut self) -> io::Result<u64> {
        Ok(7)
    }
}

type Answered = (i64, u64, Vec<u8>);

/// A call, `len` a RECV's most or a datagram SEND's sockaddr's length: its
/// answer's result, time, and data.
fn call(
    host: &mut Input,
    net: &mut Net,
    op: u32,
    channel: u32,
    len: u32,
    flags: u32,
    data: &[u8],
) -> Answered {
    let mut request = [&[0; REQUEST_HEAD][..], data].concat();
    write_head(&mut request, Request { op, channel, len, flags });
    let mut answer = vec![0u8; HYPERCALL_BUF_SIZE];
    let n = host.call(net, &request, &mut answer).unwrap();
    let Answer { result, time } = read_head(&answer);
    (result, time, answer[ANSWER_HEAD..n].to_vec())
}

/// A WAIT's data: for `events` on `channel`, for good.
fn wait(channel: u32, events: i16) -> Vec<u8> {
    let entry = [channel, events as u32].map(u32::to_le_bytes).concat();
    [&FOREVER.to_le_bytes()[..], &entry].concat()
}

fn sockaddr_of(at: &str) -> Vec<u8> {
    let (sa, len) = sockaddr(at.parse().unwrap());
    sa[..len].to_vec()
}

const MOST: u32 = MAX_RECV as u32;

/// A RECV of stdin never waits (-EAGAIN with nothing read, the host not
/// asked); a WAIT on it reads, with the host's time, and the RECV after
/// brings all it read; the end, 0, once, and then the next WAIT reads
/// again.
#[test]
fn only_a_wait_reads_stdin() {
    let (mut host, mut net) = (Input(vec![b"abc", b"", b"d"], 0), Net::default());
    let mut stdin = |op, data: &[u8]| call(&mut host, &mut net, op, STDIN, MOST, 0, data);
    let ready = (0, 7, (libc::POLLIN as u32).to_le_bytes().to_vec());
    assert_eq!(stdin(RECV, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    assert_eq!(stdin(WAIT, &wait(STDIN, libc::POLLIN)), ready);
    assert_eq!(stdin(RECV, &[]), (3, 0, b"abc".to_vec()));
    assert_eq!(stdin(RECV, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    assert_eq!(stdin(WAIT, &wait(STDIN, libc::POLLIN)), ready);
    assert_eq!(stdin(RECV, &[]), (0, 0, vec![]));
    assert_eq!(stdin(WAIT, &wait(STDIN, libc::POLLIN)), ready);
    assert_eq!(stdin(RECV, &[]), (1, 0, b"d".to_vec()));
    assert_eq!(host.1, 3);
}

/// A channel `Net` doesn't know (a copy's, whose `Net` is a fresh one, or
/// one a replay dialed, the host never did, once the run goes on live) is
/// reset: a call on it is ECONNRESET, and a wait for it returns at once,
/// ready for what it awaits, so the program finds out.
#[test]
fn a_channel_unknown_is_reset() {
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut call = |op, data: &[u8]| call(&mut host, &mut net, op, 4, 16, 0, data);
    assert_eq!(call(RECV, &[]).0, -libc::ECONNRESET as i64);
    let (_, _, events) = call(WAIT, &wait(4, libc::POLLIN));
    assert_eq!(events, (libc::POLLIN as u32).to_le_bytes());
}

/// A stream: connected (a DIAL again says so), its bytes both ways, a
/// peek, its writing shut, then the peer's end, and closed, gone; a
/// refused one says so at that DIAL. The host's time comes on a WAIT's
/// answer and a RECV's of bytes or the end; a DIAL's, a SEND's, a
/// HANGUP's, and a RECV's of none yet carry 0.
#[test]
fn a_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = sockaddr_of(&listener.local_addr().unwrap().to_string());
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut call = |op, ch, flags, data: &[u8]| {
        let len = if op == RECV { 16 } else { 0 };
        call(&mut host, &mut net, op, ch, len, flags, data)
    };
    assert_eq!(call(DIAL, 4, STREAM, &at), (0, 0, vec![]));
    let (mut peer, _) = listener.accept().unwrap();
    assert_ne!(call(WAIT, 4, 0, &wait(4, libc::POLLOUT)).1, 0);
    assert_eq!(call(DIAL, 4, AGAIN, &at).0, 0);
    assert_eq!(call(DIAL, 4, AGAIN, &at).0, -libc::EISCONN as i64);
    assert_eq!(call(RECV, 4, 0, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    assert_eq!(call(SEND, 4, 0, b"hi"), (2, 0, vec![]));
    assert_eq!(call(HANGUP, 4, libc::SHUT_WR as u32, &[]), (0, 0, vec![]));
    let mut hi = Vec::new();
    peer.read_to_end(&mut hi).unwrap(); // or the close would reset it
    assert_eq!(hi, b"hi");
    peer.write_all(b"yo").unwrap();
    drop(peer);
    call(WAIT, 4, 0, &wait(4, libc::POLLIN));
    let (n, time, yo) = call(RECV, 4, libc::MSG_PEEK as u32, &[]);
    assert_eq!((n, yo), (2, b"yo".to_vec()));
    assert_ne!(time, 0);
    let (n, time, yo) = call(RECV, 4, 0, &[]);
    assert_eq!((n, yo), (2, b"yo".to_vec()));
    assert_ne!(time, 0);
    let (end, time, _) = call(RECV, 4, 0, &[]);
    assert_eq!(end, 0);
    assert_ne!(time, 0);
    assert_eq!(call(HANGUP, 4, CLOSE, &[]), (0, 0, vec![]));
    assert_eq!(call(RECV, 4, 0, &[]).0, -libc::ECONNRESET as i64);
    drop(listener);
    assert_eq!(call(DIAL, 5, STREAM, &at).0, 0);
    call(WAIT, 5, 0, &wait(5, libc::POLLOUT));
    assert_eq!(call(DIAL, 5, AGAIN, &at).0, -libc::ECONNREFUSED as i64);
}

/// A connect the host can't make at once (here, nowhere to route it)
/// fails at DIAL, which makes no channel.
#[test]
fn a_failed_dial_makes_no_channel() {
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut call = |op, flags, data: &[u8]| call(&mut host, &mut net, op, 4, 16, flags, data);
    assert!(call(DIAL, STREAM, &sockaddr_of("255.255.255.255:9")).0 < 0);
    assert_eq!(call(RECV, 0, &[]).0, -libc::ECONNRESET as i64);
}

/// The VMM is the boundary: a DIAL of anything but an internet address,
/// whatever the guest asks, fails (EAFNOSUPPORT), and so does a datagram
/// to one.
#[test]
fn only_internet_addresses() {
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut call = |op, flags, data: &[u8]| call(&mut host, &mut net, op, 4, 16, flags, data);
    let none = [0; 16];
    assert_eq!(call(DIAL, STREAM, &none).0, -libc::EAFNOSUPPORT as i64);
    assert_eq!(call(DIAL, DATAGRAM, &sockaddr_of("0.0.0.0:0")).0, 0);
    let to = [&none[..], b"x"].concat();
    assert_eq!(call(SEND, 0, &to).0, -libc::EAFNOSUPPORT as i64);
}
