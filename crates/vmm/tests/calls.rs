//! The calls as the host answers them (`Host::call`): stdin, and the
//! dialed channels as host sockets (`Net`). A WAIT waits, for time or a
//! channel (STDIN too); a RECV of stdin is answered by `Host::read` (here
//! at once, -EAGAIN for none yet); only answers that bring something from
//! outside carry the host's time.

use kernook_abi::*;
use kernook_vmm::{Host, Net};
use std::io::{self, Read, Write};
use std::net::{SocketAddrV4, TcpListener, UdpSocket};
use std::os::fd::AsRawFd;

/// Stdin a chunk at a time (as much of it as a read has room for), its
/// reads counted, at time 7.
struct Input(Vec<&'static [u8]>, usize);

impl Host for Input {
    fn out(&mut self, _: u32, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let chunk = self.0.remove(0);
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        self.1 += 1;
        Ok(n)
    }
    fn now(&mut self) -> io::Result<u64> {
        Ok(7)
    }
}

type Answered = (i64, u64, Vec<u8>);

/// A call, `arg` a RECV's most or a datagram SEND's sockaddr's length: its
/// answer's result, time, and data.
fn call(
    host: &mut Input,
    net: &mut Net,
    op: u32,
    channel: u32,
    arg: u32,
    flags: u32,
    data: &[u8],
) -> Answered {
    let mut request = [&[0; REQUEST_HEAD][..], data].concat();
    write_head(&mut request, Request { op, channel, arg, flags });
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

/// An IPv4 address's sockaddr_in, as a program gives it.
fn sockaddr_of(at: &str) -> Vec<u8> {
    let at: SocketAddrV4 = at.parse().unwrap();
    let family = (libc::AF_INET as u16).to_le_bytes();
    [&family[..], &at.port().to_be_bytes(), &at.ip().octets(), &[0; 8]].concat()
}

const MOST: u32 = MAX_RECV as u32;

/// A RECV of stdin reads it, at most `arg`, with the host's time: each
/// RECV a read of the host's, the end 0, and the next RECV reads again.
#[test]
fn a_recv_reads_stdin() {
    let (mut host, mut net) = (Input(vec![b"abc", b"", b"de"], 0), Net::default());
    let mut recv = |most| call(&mut host, &mut net, RECV, STDIN, most, 0, &[]);
    assert_eq!(recv(MOST), (3, 7, b"abc".to_vec()));
    assert_eq!(recv(MOST), (0, 7, vec![]));
    assert_eq!(recv(1), (1, 7, b"d".to_vec()));
    assert_eq!(host.1, 3);
}

/// Stdin a pipe's read end, read without waiting.
struct Piped(i32);

impl Host for Piped {
    fn out(&mut self, _: u32, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
    }
    fn input(&self) -> i32 {
        self.0
    }
}

/// A RECV of stdin with nothing yet is -EAGAIN at once, with no time; a
/// WAIT for STDIN waits until something comes, then says it is
/// readable, and the RECV takes it.
#[test]
fn stdin_is_waited_for() {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
    let (mut host, mut net) = (Piped(fds[0]), Net::default());
    let mut request = |op, data: &[u8]| {
        let mut request = [&[0; REQUEST_HEAD][..], data].concat();
        write_head(&mut request, Request { op, channel: STDIN, arg: MOST, flags: 0 });
        let mut answer = vec![0u8; HYPERCALL_BUF_SIZE];
        let n = host.call(&mut net, &request, &mut answer).unwrap();
        let Answer { result, time } = read_head(&answer);
        (result, time, answer[ANSWER_HEAD..n].to_vec())
    };
    assert_eq!(request(RECV, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(unsafe { libc::write(fds[1], b"hi".as_ptr().cast(), 2) }, 2);
    });
    let (waited, _, events) = request(WAIT, &wait(STDIN, libc::POLLIN));
    assert!(waited >= 40_000_000, "{waited} ns");
    assert_eq!(events, (libc::POLLIN as u32).to_le_bytes());
    assert_eq!(request(RECV, &[]).2, b"hi");
    writer.join().unwrap();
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
    assert_eq!(events, ((libc::POLLIN | libc::POLLNVAL) as u32).to_le_bytes());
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
        let arg = if op == RECV { 16 } else { 0 };
        call(&mut host, &mut net, op, ch, arg, flags, data)
    };
    assert_eq!(call(DIAL, 4, DIAL_STREAM, &at), (0, 0, vec![]));
    let (mut peer, _) = listener.accept().unwrap();
    assert_ne!(call(WAIT, 4, 0, &wait(4, libc::POLLOUT)).1, 0);
    assert_eq!(call(DIAL, 4, DIAL_AGAIN, &at).0, 0);
    assert_eq!(call(DIAL, 4, DIAL_AGAIN, &at).0, -libc::EISCONN as i64);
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
    assert_eq!(call(HANGUP, 4, HANGUP_CLOSE, &[]), (0, 0, vec![]));
    assert_eq!(call(RECV, 4, 0, &[]).0, -libc::ECONNRESET as i64);
    drop(listener);
    assert_eq!(call(DIAL, 5, DIAL_STREAM, &at).0, 0);
    call(WAIT, 5, 0, &wait(5, libc::POLLOUT));
    assert_eq!(call(DIAL, 5, DIAL_AGAIN, &at).0, -libc::ECONNREFUSED as i64);
}

/// A connect the host can't make at once (here, nowhere to route it)
/// fails at DIAL, which makes no channel.
#[test]
fn a_failed_dial_makes_no_channel() {
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut call = |op, flags, data: &[u8]| call(&mut host, &mut net, op, 4, 16, flags, data);
    assert!(call(DIAL, DIAL_STREAM, &sockaddr_of("255.255.255.255:9")).0 < 0);
    assert_eq!(call(RECV, 0, &[]).0, -libc::ECONNRESET as i64);
}

/// The VMM is the boundary: it makes only internet sockets. A datagram
/// to a Unix socket's path fails as the host's sendto answers it
/// (EAFNOSUPPORT); a DIAL of one, which the kernel never sends, ends the
/// VM.
#[test]
fn only_internet_addresses() {
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut call = |op, flags, data: &[u8]| call(&mut host, &mut net, op, 4, 16, flags, data);
    // A sockaddr_un of /run/x, in the 16 bytes `call` gives SEND's sockaddr.
    let mut unix = [0; 16];
    unix[..8].copy_from_slice(&[&(libc::AF_UNIX as u16).to_le_bytes()[..], b"/run/x"].concat());
    assert_eq!(call(DIAL, DIAL_DATAGRAM, &sockaddr_of("0.0.0.0:0")).0, 0);
    assert_eq!(call(SEND, 0, &[&unix[..], b"x"].concat()).0, -libc::EAFNOSUPPORT as i64);
    let dial = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        call(DIAL, DIAL_STREAM, &unix);
    }));
    assert!(dial.is_err());
}

/// A connection the peer accepted, wrote to, and reset before the guest
/// asked again how its connect went is connected: its bytes are read,
/// then the reset. A connect() again had answered ECONNRESET and
/// disconnected the socket, dropping them (tests/features/network.rs's
/// after_bytes, exit 1 and no output under load: the reset came before
/// the ask).
#[test]
fn a_reset_before_the_connect_is_asked_again_keeps_the_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = sockaddr_of(&listener.local_addr().unwrap().to_string());
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut call = |op, arg, flags, data: &[u8]| call(&mut host, &mut net, op, 4, arg, flags, data);
    let first = call(DIAL, 0, DIAL_STREAM, &at).0;
    assert!(first == 0 || first == -libc::EINPROGRESS as i64, "{first}");
    let (mut conn, _) = listener.accept().unwrap();
    conn.write_all(b"bytes").unwrap();
    // Closed lingering 0: a reset, not a FIN.
    let linger = libc::linger { l_onoff: 1, l_linger: 0 };
    let size = size_of::<libc::linger>() as libc::socklen_t;
    let (level, name) = (libc::SOL_SOCKET, libc::SO_LINGER);
    let set = unsafe {
        libc::setsockopt(conn.as_raw_fd(), level, name, (&raw const linger).cast(), size)
    };
    assert_eq!(set, 0);
    drop(conn);
    // The reset in: a WAIT for a hangup alone, which the bytes don't end.
    call(WAIT, 0, 0, &wait(4, libc::POLLRDHUP));
    assert_eq!(call(DIAL, 0, DIAL_AGAIN, &at).0, 0, "connected");
    let (n, _, bytes) = call(RECV, 64, 0, &[]);
    assert_eq!((n, bytes), (5, b"bytes".to_vec()));
    assert_eq!(call(RECV, 64, 0, &[]).0, -libc::ECONNRESET as i64);
}

/// A number from xorshift64, below `n`: random, and the same each run.
fn random(seed: &mut u64, n: u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed % n
}

/// A random length below 64, below twice the hypercall buffer's size (to
/// either side of its bounds), or below `most`, each as often.
fn length(seed: &mut u64, most: u64) -> u64 {
    let band = random(seed, 3) as usize;
    random(seed, [64, most.min(2 * HYPERCALL_BUF_SIZE as u64), most][band])
}

/// The VMM is the boundary: whatever the guest asks (here, 500 network
/// calls of random heads, lengths, and bytes, on stdin, two streams and a
/// datagram channel with bytes to take, and ones not dialed), the call
/// is answered, a count, a time, or -errno, a RECV's data as long as it
/// says, or the VMM panics (on a slice past its end, or a DIAL of no
/// internet address), which ends the VM.
/// (RELEASE, which `Vm::run` answers itself, is lib.rs's unit test's.)
/// The bytes start with zeros, so a WAIT doesn't wait (its timeout is 0)
/// and a sockaddr isn't an internet one (nothing dials out).
#[test]
fn random_requests() {
    const ZEROS: usize = size_of::<u64>();
    const MAX_UDP: usize = 65_507; // over IPv4
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = sockaddr_of(&listener.local_addr().unwrap().to_string());
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = sockaddr_of(&udp.local_addr().unwrap().to_string());
    let (mut host, mut net) = (Input(vec![b""; 500], 0), Net::default());
    let mut call = |op, channel, arg, flags, data: &[u8]| {
        call(&mut host, &mut net, op, channel, arg, flags, data).0
    };
    // Bytes for RECVs to take, on each channel more than the answer holds
    // (4, 5) or less than asked for (6, 5).
    let mut stream = |channel, bytes: usize| {
        assert_eq!(call(DIAL, channel, 0, DIAL_STREAM, &at), 0);
        listener.accept().unwrap().0.write_all(&vec![7; bytes]).unwrap();
    };
    stream(4, 100_000);
    stream(6, 10);
    assert_eq!(call(DIAL, 5, 0, DIAL_DATAGRAM, &to), 0);
    assert_eq!(call(SEND, 5, to.len() as u32, 0, &[&to[..], b"x"].concat()), 1);
    let (_, five) = udp.recv_from(&mut [0]).unwrap();
    for size in [MAX_UDP, 1].repeat(30) {
        udp.send_to(&vec![7; size], five).unwrap();
    }
    let (mut seed, mut answered) = (1, 0);
    for _ in 0..500 {
        let op = random(&mut seed, 8) as u32;
        let channel = [STDIN, 4, 5, 6, random(&mut seed, 8) as u32][random(&mut seed, 5) as usize];
        let (arg, flags) = (length(&mut seed, 1 << 32) as u32, random(&mut seed, 1 << 32) as u32);
        let mut request = vec![0; REQUEST_HEAD + ZEROS];
        let most = (HYPERCALL_BUF_SIZE - request.len()) as u64;
        request.extend((0..length(&mut seed, most)).map(|_| random(&mut seed, 256) as u8));
        write_head(&mut request, Request { op, channel, arg, flags });
        let mut answer = vec![0; HYPERCALL_BUF_SIZE];
        let answered_len = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host.call(&mut net, &request, &mut answer).unwrap()
        }));
        let Ok(n) = answered_len else { continue }; // the VM's end
        let Answer { result, .. } = read_head(&answer);
        assert!(result >= -4095, "{op} {channel} {arg} {flags}: {result}");
        if op == RECV && result >= 0 {
            let sender = if channel == 5 { SOCKADDR_IN6_SIZE } else { 0 };
            assert_eq!(n, ANSWER_HEAD + sender + result as usize);
            assert!(result <= arg as i64);
        }
        answered += 1;
    }
    assert!(answered > 100, "{answered}");
}
