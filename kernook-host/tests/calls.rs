//! The calls as a live host responds to them (`Live`'s `Host::respond`): stdin,
//! and the dialed channels as host sockets (`Net`). A WAIT waits, for time
//! or a channel (STDIN too); a RECV of stdin is responded to by `Source::stdin` (here
//! at once, -EAGAIN for none yet); only responses that bring something from
//! outside carry the host's time.

use host::{Host, Live, Source, Then, parse};
use kernook_abi::*;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsRawFd;

use host::respond;
mod fuzz;

/// Stdin a chunk at a time (as much of it as a read has room for), its
/// reads counted, at time 7.
struct Input(Vec<&'static [u8]>, usize);

impl Source for Input {
    fn output(&mut self, _: u32, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let chunk = self.0.remove(0);
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        self.1 += 1;
        Ok(Some(n))
    }
    fn now(&mut self) -> io::Result<u64> {
        Ok(7)
    }
}

type Responded = (i64, u64, Vec<u8>);

/// A call, `arg` a RECV's most or a datagram SEND's sockaddr's length: its
/// response's result, time, and data.
fn call(
    host: &mut Live<Input>,
    op: u32,
    channel: u32,
    arg: u32,
    flags: u32,
    data: &[u8],
) -> Responded {
    let mut request = [&[0; REQUEST_HEAD][..], data].concat();
    write_head(&mut request, Request { op, channel, arg, flags });
    let mut response = vec![0u8; HYPERCALL_BUF_SIZE];
    let (n, Then::Run) = host.respond(parse(&request).unwrap(), &mut response).unwrap() else {
        panic!()
    };
    let Response { result, time, .. } = read_head(&response);
    (result, time, response[RESPONSE_HEAD..n].to_vec())
}

/// A WAIT's data: for `events` on `channel`, for good.
fn wait(channel: u32, events: i16) -> Vec<u8> {
    let entry = [channel, events as u32].map(u32::to_le_bytes).concat();
    [&FOREVER.to_le_bytes()[..], &entry].concat()
}

/// An internet address's sockaddr_in or sockaddr_in6, as a program
/// gives it.
fn sockaddr_of(at: &str) -> Vec<u8> {
    let at: SocketAddr = at.parse().unwrap();
    let port = at.port().to_be_bytes();
    match at {
        SocketAddr::V4(at) => {
            let family = (libc::AF_INET as u16).to_le_bytes();
            [&family[..], &port, &at.ip().octets(), &[0; 8]].concat()
        }
        SocketAddr::V6(at) => {
            let family = (libc::AF_INET6 as u16).to_le_bytes();
            [&family[..], &port, &[0; 4], &at.ip().octets(), &[0; 4]].concat()
        }
    }
}

/// A host listener's address as the guest reaches it: at the gateway.
fn at_gateway(listener: &TcpListener) -> Vec<u8> {
    sockaddr_of(&format!("172.17.0.1:{}", listener.local_addr().unwrap().port()))
}

const MOST: u32 = MAX_RECV as u32;

/// A RECV of stdin reads it, at most `arg`, with the host's time: each
/// RECV a read of the host's, the end 0, and the next RECV reads again.
#[test]
fn a_recv_reads_stdin() {
    let mut host = Live::new(Input(vec![b"abc", b"", b"de"], 0));
    let mut recv = |most| call(&mut host, RECV, STDIN, most, 0, &[]);
    assert_eq!(recv(MOST), (3, 7, b"abc".to_vec()));
    assert_eq!(recv(MOST), (0, 7, vec![]));
    assert_eq!(recv(1), (1, 7, b"d".to_vec()));
    assert_eq!(host.source.1, 3);
}

/// Stdin a pipe's read end, read without waiting.
struct Piped(i32);

impl Source for Piped {
    fn output(&mut self, _: u32, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let n = unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 { Err(io::Error::last_os_error()) } else { Ok(Some(n as usize)) }
    }
    fn stdin_fd(&self) -> i32 {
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
    let mut host = Live::new(Piped(fds[0]));
    let mut request = |op, data: &[u8]| {
        let mut request = [&[0; REQUEST_HEAD][..], data].concat();
        write_head(&mut request, Request { op, channel: STDIN, arg: MOST, flags: 0 });
        let mut response = vec![0u8; HYPERCALL_BUF_SIZE];
        let call = parse(&request).unwrap();
        let (n, Then::Run) = host.respond(call, &mut response).unwrap() else { panic!() };
        let Response { result, time, .. } = read_head(&response);
        (result, time, response[RESPONSE_HEAD..n].to_vec())
    };
    assert_eq!(request(RECV, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(unsafe { libc::write(fds[1], b"hi".as_ptr().cast(), 2) }, 2);
    });
    // Answered once the bytes came (no events, had it answered before).
    let (_, _, events) = request(WAIT, &wait(STDIN, libc::POLLIN));
    assert_eq!(events, (libc::POLLIN as u32).to_le_bytes());
    assert_eq!(request(RECV, &[]).2, b"hi");
    writer.join().unwrap();
}

/// A WAIT for STDIN up to `timeout`, telling the host `freed` frames
/// went free: its result, and the pair's events.
fn wait_freed(host: &mut Live<Piped>, timeout: u64, freed: u32) -> (i64, Vec<u8>) {
    let entry = [STDIN, libc::POLLIN as u32].map(u32::to_le_bytes).concat();
    let mut request = [&[0; REQUEST_HEAD][..], &timeout.to_le_bytes(), &entry].concat();
    write_head(&mut request, Request { op: WAIT, channel: 0, arg: freed, flags: 0 });
    let mut response = vec![0u8; HYPERCALL_BUF_SIZE];
    let call = parse(&request).unwrap();
    let (n, Then::Run) = host.respond(call, &mut response).unwrap() else { panic!() };
    (read_head::<Response>(&response).result, response[RESPONSE_HEAD..n].to_vec())
}

/// When the guest gives memory back is the host's call: a WAIT
/// longer than its policy's idle time, with `KEEP` frames freed, is cut
/// short to it: nothing come by then, it answers before its timeout, for
/// the guest to give back. A shorter WAIT, fewer frames, or a policy of
/// never waits as any does.
#[test]
fn the_host_asks_for_memory_back() {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
    let mut host = Live::new(Piped(fds[0]));
    let ms = 1_000_000;
    host.give_back = Some(std::time::Duration::from_millis(50));
    assert_eq!(wait_freed(&mut host, FOREVER, respond::KEEP), (50 * ms as i64, vec![0; 4]));
    assert_eq!(wait_freed(&mut host, 20 * ms, respond::KEEP), (20 * ms as i64, vec![0; 4]));
    // Then a byte comes, 100 ms on, for each of the rest.
    let pollin = (libc::POLLIN as u32).to_le_bytes().to_vec();
    let came = |host: &mut Live<Piped>, freed| {
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert_eq!(unsafe { libc::write(fds[1], b"x".as_ptr().cast(), 1) }, 1);
        });
        let (_, events) = wait_freed(host, FOREVER, freed);
        writer.join().unwrap();
        assert_eq!(unsafe { libc::read(fds[0], [0u8; 1].as_mut_ptr().cast(), 1) }, 1);
        events
    };
    // Answered once the byte came (cut short at 50 ms, it would have none).
    assert_eq!(came(&mut host, respond::KEEP - 1), pollin);
    host.give_back = None;
    assert_eq!(came(&mut host, respond::KEEP), pollin);
}

/// A signal to the host mid-WAIT (SIGWINCH, its handler a no-op, so the
/// poll is interrupted) is no answer: the WAIT waits out its time, as an
/// early one with nothing ready would have the guest give back.
#[test]
fn a_signal_mid_wait_is_no_answer() {
    extern "C" fn nothing(_: i32) {}
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = nothing as extern "C" fn(i32) as usize;
    assert_eq!(unsafe { libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut()) }, 0);
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
    let mut host = Live::new(Piped(fds[0]));
    let me = unsafe { libc::pthread_self() } as usize;
    let signal = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(unsafe { libc::pthread_kill(me as libc::pthread_t, libc::SIGWINCH) }, 0);
    });
    let ms = 1_000_000;
    assert_eq!(wait_freed(&mut host, 100 * ms, 0), (100 * ms as i64, vec![0; 4]));
    signal.join().unwrap();
}

/// The VMM is the boundary: a WAIT the kernel never makes, of no pairs or
/// with one cut short, ends the VM, with an error.
#[test]
fn a_wait_of_whole_pairs_only() {
    let pair = [STDIN, libc::POLLIN as u32].map(u32::to_le_bytes).concat();
    for listed in [&[][..], &pair[..4], &[&pair[..], &pair[..4]].concat()] {
        let mut request = [&[0; REQUEST_HEAD][..], &FOREVER.to_le_bytes(), listed].concat();
        write_head(&mut request, Request { op: WAIT, channel: 0, arg: 0, flags: 0 });
        assert!(parse(&request).is_err_and(|e| e.contains("never makes")), "{listed:?}");
    }
}

/// A channel `Net` doesn't know (a copy's, whose `Net` is a fresh one, or
/// one a replay dialed, the host never did, once the run goes on live) is
/// reset: a call on it is ECONNRESET, and a wait for it returns at once,
/// ready for what it awaits, so the program finds out.
#[test]
fn a_channel_unknown_is_reset() {
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |op, data: &[u8]| call(&mut host, op, 4, 16, 0, data);
    assert_eq!(call(RECV, &[]).0, -libc::ECONNRESET as i64);
    let (_, _, events) = call(WAIT, &wait(4, libc::POLLIN));
    assert_eq!(events, ((libc::POLLIN | libc::POLLNVAL) as u32).to_le_bytes());
}

/// A stream: connected (a DIAL again says so), its bytes both ways, a
/// peek, its writing shut, then the peer's end, and closed, gone; a
/// refused one says so at that DIAL. The host's time comes on a WAIT's
/// response and a RECV's of bytes or the end; a DIAL's, a SEND's, a
/// HANGUP's, and a RECV's of none yet carry 0.
#[test]
fn a_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = at_gateway(&listener);
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |op, ch, flags, data: &[u8]| {
        let arg = if op == RECV { 16 } else { 0 };
        call(&mut host, op, ch, arg, flags, data)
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
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |op, flags, data: &[u8]| call(&mut host, op, 4, 16, flags, data);
    assert!(call(DIAL, DIAL_STREAM, &sockaddr_of("255.255.255.255:9")).0 < 0);
    assert_eq!(call(RECV, 0, &[]).0, -libc::ECONNRESET as i64);
}

/// The VMM is the boundary: it makes only internet sockets. A datagram
/// to a Unix socket's path fails as the host's sendto answers it
/// (EAFNOSUPPORT); a DIAL of one, which the kernel never sends, ends the
/// VM, with an error.
#[test]
fn only_internet_addresses() {
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |op, flags, data: &[u8]| call(&mut host, op, 4, 16, flags, data);
    // A sockaddr_un of /run/x, in the 16 bytes `call` gives SEND's sockaddr.
    let mut unix = [0; 16];
    unix[..8].copy_from_slice(&[&(libc::AF_UNIX as u16).to_le_bytes()[..], b"/run/x"].concat());
    assert_eq!(call(DIAL, DIAL_DATAGRAM, &(libc::AF_INET as u16).to_le_bytes()).0, 0);
    assert_eq!(call(SEND, 0, &[&unix[..], b"x"].concat()).0, -libc::EAFNOSUPPORT as i64);
    let mut request = [&[0; REQUEST_HEAD][..], &unix].concat();
    write_head(&mut request, Request { op: DIAL, channel: 4, arg: 0, flags: DIAL_STREAM });
    assert!(parse(&request).is_err_and(|e| e.contains("never makes")));
}

/// A ping socket (DIAL_PING) is the host's ICMP datagram socket of the
/// family, never a raw one: its echo to the gateway brings a reply, after
/// the sender's sockaddr. A DIAL_PING of no internet family (a Unix one,
/// or a family cut short) ends the VM, with an error.
#[test]
fn a_ping_socket_is_icmp_only() {
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |op, flags, data: &[u8]| call(&mut host, op, 4, 16, flags, data);
    assert_eq!(call(DIAL, DIAL_PING, &(libc::AF_INET as u16).to_le_bytes()).0, 0);
    let echo = [8, 0, 0, 0, 0, 0, 0, 1];
    assert_eq!(call(SEND, 0, &[&sockaddr_of("172.17.0.1:0")[..], &echo].concat()).0, 8);
    call(WAIT, 0, &wait(4, libc::POLLIN));
    let (n, _, reply) = call(RECV, 0, &[]);
    assert_eq!((n, reply.get(SOCKADDR_IN6_SIZE)), (8, Some(&0)), "an echo reply");
    let unix = (libc::AF_UNIX as u16).to_le_bytes();
    for family in [&unix[..], &unix[..1]] {
        let mut request = [&[0; REQUEST_HEAD][..], family].concat();
        write_head(&mut request, Request { op: DIAL, channel: 5, arg: 0, flags: DIAL_PING });
        assert!(parse(&request).is_err_and(|e| e.contains("never makes")));
    }
}

/// A listener: with no address (no `--addr`) DIAL_LISTEN is
/// EACCES; with one, it binds the port there, the kernel's 127.0.0.1
/// replaced; a RECV on it accepts onto the channel its arg names, responding with
/// that channel and the peer (-EAGAIN with none waiting, and the host's
/// time only with one), the connection then a stream's channel; its
/// HANGUP_CLOSE frees the port. A listen beyond 127.0.0.1, which the
/// kernel never sends, ends the VM, with an error.
#[test]
fn a_listener_accepts_onto_a_new_channel() {
    let mut host = Live::new(Input(vec![], 0));
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let at = sockaddr_of(&format!("127.0.0.1:{port}"));
    // No address (no `--addr`): the guest's listeners are its own.
    assert_eq!(call(&mut host, DIAL, 4, 0, DIAL_LISTEN, &at).0, -libc::EACCES as i64);
    let address = std::net::Ipv4Addr::new(127, 0, 9, 10);
    host.net.listen_at = Some(address);
    assert_eq!(call(&mut host, DIAL, 4, 0, DIAL_LISTEN, &at), (0, 0, vec![]));
    assert_eq!(call(&mut host, RECV, 4, 5, 0, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    let mut client = std::net::TcpStream::connect((address, port)).unwrap();
    let (result, time, peer) = call(&mut host, RECV, 4, 5, 0, &[]);
    let local = client.local_addr().unwrap().to_string();
    assert_eq!((result, &peer[..16]), (5, &sockaddr_of(&local)[..]));
    assert!(time > 0);
    assert_eq!(call(&mut host, SEND, 5, 0, 0, b"hi").0, 2);
    let mut hi = [0; 2];
    client.read_exact(&mut hi).unwrap();
    assert_eq!(&hi, b"hi");
    assert_eq!(call(&mut host, HANGUP, 4, 0, HANGUP_CLOSE, &[]).0, 0);
    TcpListener::bind((address, port)).expect("the port freed");
    let mut request = [&[0; REQUEST_HEAD][..], &sockaddr_of(&format!("0.0.0.0:{port}"))].concat();
    write_head(&mut request, Request { op: DIAL, channel: 6, arg: 0, flags: DIAL_LISTEN });
    assert!(parse(&request).is_err_and(|e| e.contains("never makes")));
}

/// A VM holds at most 64 host listeners: the next DIAL_LISTEN is
/// -EMFILE, its port not taken, and one closed makes room.
#[test]
fn at_most_64_listeners() {
    let mut host = Live::new(Input(vec![], 0));
    host.net.listen_at = Some(std::net::Ipv4Addr::new(127, 0, 9, 11));
    let mut listen =
        |channel| call(&mut host, DIAL, channel, 0, DIAL_LISTEN, &sockaddr_of("127.0.0.1:0")).0;
    let past = FIRST_DIALED + respond::MAX_LISTENERS as u32;
    assert!((FIRST_DIALED..past).all(|channel| listen(channel) == 0));
    assert_eq!(listen(past), -libc::EMFILE as i64);
    assert_eq!(call(&mut host, HANGUP, FIRST_DIALED, 0, HANGUP_CLOSE, &[]).0, 0);
    assert_eq!(call(&mut host, DIAL, past, 0, DIAL_LISTEN, &sockaddr_of("127.0.0.1:0")).0, 0);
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
    let at = at_gateway(&listener);
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |op, arg, flags, data: &[u8]| call(&mut host, op, 4, arg, flags, data);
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

/// The host is reached only at the gateway, 172.17.0.1 (IPv4 or
/// v4-mapped), its 127.0.0.1: a DIAL, a DIAL again, or a datagram's SEND
/// to its other loopback addresses, any address, link-local ones (cloud
/// metadata) or the rest of 172.17/16 is EPERM at once, as a cgroup
/// connect hook answers, whatever a taken-over kernel asks (ours refuses
/// a program's connect to loopback itself).
#[test]
fn the_host_only_at_the_gateway() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let (tcp_port, udp_port) =
        (listener.local_addr().unwrap().port(), udp.local_addr().unwrap().port());
    let mut host = Live::new(Input(vec![], 0));
    let mut call =
        |op, channel, arg, flags, data: &[u8]| call(&mut host, op, channel, arg, flags, data);
    let (v4, v6) = ((libc::AF_INET as u16).to_le_bytes(), (libc::AF_INET6 as u16).to_le_bytes());
    assert_eq!(call(DIAL, 4, 0, DIAL_DATAGRAM, &v4).0, 0);
    assert_eq!(call(DIAL, 5, 0, DIAL_DATAGRAM, &v6).0, 0);
    let eperm = -libc::EPERM as i64;
    let refused = [
        "127.0.0.1",
        "127.0.9.9",
        "169.254.169.254",
        "0.0.0.0",
        "172.17.0.2",
        "[::1]",
        "[::]",
        "[fe80::1]",
        "[::ffff:127.0.0.1]",
        "[::ffff:169.254.169.254]",
        "[fd00:ec2::254]",
    ];
    for ip in refused {
        let at = sockaddr_of(&format!("{ip}:{tcp_port}"));
        assert_eq!(call(DIAL, 6, 0, DIAL_STREAM, &at).0, eperm, "DIAL {ip}");
        let to = sockaddr_of(&format!("{ip}:{udp_port}"));
        let datagram = if to.len() == 16 { 4 } else { 5 };
        let send = [&to[..], b"x"].concat();
        assert_eq!(call(SEND, datagram, to.len() as u32, 0, &send).0, eperm, "SEND {ip}");
    }
    // AF_UNSPEC's address, which an IPv4 UDP socket's sendto reads as
    // AF_INET's, is checked as one.
    let mut unspec = sockaddr_of(&format!("127.0.0.1:{udp_port}"));
    unspec[..2].copy_from_slice(&(libc::AF_UNSPEC as u16).to_le_bytes());
    assert_eq!(call(SEND, 4, 16, 0, &[&unspec[..], b"x"].concat()).0, eperm, "SEND AF_UNSPEC");
    // An address beyond the host goes as it is (TEST-NET-1, going on), a
    // sockaddr too short for one too, for the host's call to answer.
    let beyond = sockaddr_of("192.0.2.1:9");
    let going_on = [0, -libc::EINPROGRESS as i64];
    assert!(going_on.contains(&call(DIAL, 6, 0, DIAL_STREAM, &beyond).0), "DIAL beyond");
    assert_eq!(call(HANGUP, 6, 0, HANGUP_CLOSE, &[]).0, 0);
    let short = &sockaddr_of(&format!("127.0.0.1:{udp_port}"))[..6];
    let send = [short, b"x"].concat();
    assert_eq!(call(SEND, 4, 6, 0, &send).0, -libc::EINVAL as i64, "SEND short");
    // The gateway, IPv4 and v4-mapped, reaches the host's 127.0.0.1.
    for (channel, ip) in [(6, "172.17.0.1"), (7, "[::ffff:172.17.0.1]")] {
        let at = sockaddr_of(&format!("{ip}:{tcp_port}"));
        assert_eq!(call(DIAL, channel, 0, DIAL_STREAM, &at).0, 0, "DIAL {ip}");
        call(WAIT, 0, 0, 0, &wait(channel, libc::POLLOUT));
        for refused in ["127.0.9.9", "169.254.169.254", "[::1]"] {
            let again = sockaddr_of(&format!("{refused}:{tcp_port}"));
            assert_eq!(call(DIAL, channel, 0, DIAL_AGAIN, &again).0, eperm, "again {refused}");
        }
        assert_eq!(call(DIAL, channel, 0, DIAL_AGAIN, &at).0, 0, "again {ip}");
        drop(listener.accept().unwrap());
        let to = sockaddr_of(&format!("{ip}:{udp_port}"));
        let datagram = if to.len() == 16 { 4 } else { 5 };
        let send = [&to[..], b"x"].concat();
        assert_eq!(call(SEND, datagram, to.len() as u32, 0, &send).0, 1, "SEND {ip}");
        assert_eq!(udp.recv(&mut [0; 2]).unwrap(), 1);
    }
}

/// What fuzzing found (kernook-vmm/fuzz's cargo-fuzz target), kept in
/// tests/found: the inputs that panicked the VMM before `parse`, and
/// a corpus that covers what the target reached, as a guest's steps
/// (tests/fuzz), each responded to or the VM's end with an error, never a
/// panic.
#[test]
fn found_by_fuzzing() {
    let found = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/found")).unwrap();
    for input in found {
        fuzz::steps(&std::fs::read(input.unwrap().path()).unwrap());
    }
}
