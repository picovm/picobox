//! The calls as a live host responds to them (`Live`'s `Host::respond`): stdin,
//! and the dialed channels as host sockets (`Net`). A WAIT waits, for time
//! or a channel (STDIN too); a read of stdin is responded to by `Source::stdin` (here
//! at once, -EAGAIN for none yet); only responses that bring something from
//! outside carry the host's time.

use cli::{Host, Live, Source, Then};
use kernook_abi::*;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsRawFd;

use cli::respond;
mod fuzz;

/// Stdin a chunk at a time (as much of it as a read has room for), its
/// reads counted, at time 7.
struct Input(Vec<&'static [u8]>, usize);

impl Source for Input {
    fn output(&mut self, _: Stream, _: &[u8]) -> io::Result<()> {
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

/// `call`, as `host` responds to it: its response's result, time, and data.
fn call<S: Source>(host: &mut Live<S>, call: Hypercall) -> Responded {
    let mut data = vec![0u8; MAX_RECV + SOCKADDR_IN6_SIZE];
    let (head, n, Then::Run) = host.respond(call, &mut data).unwrap() else { panic!() };
    (head.result, head.time, data[..n].to_vec())
}

/// Dialed channel `n`.
fn ch(n: u32) -> Channel {
    Channel::new(n).unwrap()
}

/// A WAIT's pair: `events` on `channel`.
fn pair(channel: u32, events: i16) -> [[u8; 8]; 1] {
    [(u64::from(events as u16) << 32 | u64::from(channel)).to_le_bytes()]
}

/// A host listener's address as the guest reaches it: at the gateway.
fn at_gateway(listener: &TcpListener) -> SocketAddr {
    addr(&format!("172.17.0.1:{}", listener.local_addr().unwrap().port()))
}

/// A WAIT for `events` on `channel`, for good (its pair kept for good too,
/// so a test's calls share one lifetime).
fn wait(channel: u32, events: i16) -> Hypercall<'static> {
    let interests = Box::leak(Box::new(pair(channel, events)));
    Hypercall::Wait { timeout: FOREVER, freed: 0, interests }
}

fn addr(at: &str) -> SocketAddr {
    at.parse().unwrap()
}

/// A read of stdin reads it, at most `most`, with the host's time: each
/// read one of the host's, the end 0, and the next reads again.
#[test]
fn a_read_reads_stdin() {
    let mut host = Live::new(Input(vec![b"abc", b"", b"de"], 0));
    let mut read = |most| call(&mut host, Hypercall::ReadStdin { most });
    assert_eq!(read(MAX_RECV), (3, 7, b"abc".to_vec()));
    assert_eq!(read(MAX_RECV), (0, 7, vec![]));
    assert_eq!(read(1), (1, 7, b"d".to_vec()));
    assert_eq!(host.source.1, 3);
}

/// Stdin a pipe's read end, read without waiting.
struct Piped(i32);

impl Source for Piped {
    fn output(&mut self, _: Stream, _: &[u8]) -> io::Result<()> {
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

/// A read of stdin with nothing yet is -EAGAIN at once, with no time; a
/// WAIT for STDIN waits until something comes, then says it is
/// readable, and the read takes it.
#[test]
fn stdin_is_waited_for() {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
    let mut host = Live::new(Piped(fds[0]));
    let read = Hypercall::ReadStdin { most: MAX_RECV };
    assert_eq!(call(&mut host, read), (-libc::EAGAIN as i64, 0, vec![]));
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(unsafe { libc::write(fds[1], b"hi".as_ptr().cast(), 2) }, 2);
    });
    // Answered once the bytes came (no events, had it answered before).
    let (_, _, events) = call(&mut host, wait(STDIN, libc::POLLIN));
    assert_eq!(events, (libc::POLLIN as u32).to_le_bytes());
    assert_eq!(call(&mut host, read).2, b"hi");
    writer.join().unwrap();
}

/// A WAIT for STDIN up to `timeout`, telling the host `freed` frames
/// went free: its result, and the pair's events.
fn wait_freed(host: &mut Live<Piped>, timeout: u64, freed: u32) -> (i64, Vec<u8>) {
    let interests = &pair(STDIN, libc::POLLIN);
    let (result, _, events) = call(host, Hypercall::Wait { timeout, freed, interests });
    (result, events)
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
    host.give_back = std::time::Duration::from_millis(50);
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
    host.give_back = std::time::Duration::MAX;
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

/// A request's bytes, `data` after its head, as a guest may write one.
fn request(op: u32, channel: u32, arg: u32, flags: u32, data: &[u8]) -> Vec<u8> {
    let mut request = [&[0; REQUEST_HEAD][..], data].concat();
    // SAFETY: a Request is integers alone.
    unsafe { write_head(&mut request, Request { op, channel, arg, flags }) };
    request
}

/// The VMM is the boundary: a WAIT the kernel never makes, of no pairs or
/// with one cut short, is no `Hypercall`, and ends the VM.
#[test]
fn a_wait_of_whole_pairs_only() {
    let [pair] = pair(STDIN, libc::POLLIN);
    for listed in [&[][..], &pair[..4], &[&pair[..], &pair[..4]].concat()] {
        let wait = request(WAIT, 0, 0, 0, &[&FOREVER.to_le_bytes()[..], listed].concat());
        assert!(Hypercall::decode(&wait).is_err_and(|e| e.contains("never makes")), "{listed:?}");
    }
}

/// A channel `Net` doesn't know (a copy's, whose `Net` is a fresh one, or
/// one a replay dialed, the host never did, once the run goes on live) is
/// reset: a call on it is ECONNRESET, and a wait for it returns at once,
/// ready for what it awaits, so the program finds out.
#[test]
fn a_channel_unknown_is_reset() {
    let mut host = Live::new(Input(vec![], 0));
    let recv = Hypercall::Recv { channel: ch(4), most: 16, peek: false };
    assert_eq!(call(&mut host, recv).0, -libc::ECONNRESET as i64);
    let (_, _, events) = call(&mut host, wait(4, libc::POLLIN));
    assert_eq!(events, ((libc::POLLIN | libc::POLLNVAL) as u32).to_le_bytes());
}

/// A stream: connected (CONNECT_STATUS says so), its bytes both ways, a
/// peek, its writing shut, then the peer's end, and closed, gone; a
/// refused one says so at CONNECT_STATUS. The host's time comes on a WAIT's
/// response and a RECV's of bytes or the end; a CONNECT's, a SEND's, a
/// SHUTDOWN's, and a RECV's of none yet carry 0.
#[test]
fn a_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = at_gateway(&listener);
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |c| call(&mut host, c);
    let recv = |peek| Hypercall::Recv { channel: ch(4), most: 16, peek };
    assert_eq!(call(Hypercall::Connect { channel: ch(4), to }), (0, 0, vec![]));
    let (mut peer, _) = listener.accept().unwrap();
    assert_ne!(call(wait(4, libc::POLLOUT)).1, 0);
    let status = |n| Hypercall::ConnectStatus { channel: ch(n), to };
    assert_eq!(call(status(4)).0, 0);
    assert_eq!(call(status(4)).0, -libc::EISCONN as i64);
    assert_eq!(call(recv(false)), (-libc::EAGAIN as i64, 0, vec![]));
    assert_eq!(call(Hypercall::Send { channel: ch(4), bytes: b"hi" }), (2, 0, vec![]));
    let shut = Hypercall::Shutdown { channel: ch(4), how: How::Write };
    assert_eq!(call(shut), (0, 0, vec![]));
    let mut hi = Vec::new();
    peer.read_to_end(&mut hi).unwrap(); // or the close would reset it
    assert_eq!(hi, b"hi");
    peer.write_all(b"yo").unwrap();
    drop(peer);
    call(wait(4, libc::POLLIN));
    let (n, time, yo) = call(recv(true));
    assert_eq!((n, yo), (2, b"yo".to_vec()));
    assert_ne!(time, 0);
    let (n, time, yo) = call(recv(false));
    assert_eq!((n, yo), (2, b"yo".to_vec()));
    assert_ne!(time, 0);
    let (end, time, _) = call(recv(false));
    assert_eq!(end, 0);
    assert_ne!(time, 0);
    assert_eq!(call(Hypercall::Close { channel: ch(4) }), (0, 0, vec![]));
    assert_eq!(call(recv(false)).0, -libc::ECONNRESET as i64);
    drop(listener);
    assert_eq!(call(Hypercall::Connect { channel: ch(5), to }).0, 0);
    call(wait(5, libc::POLLOUT));
    assert_eq!(call(status(5)).0, -libc::ECONNREFUSED as i64);
}

/// A connect the host can't make at once (here, nowhere to route it)
/// fails at CONNECT, which makes no channel.
#[test]
fn a_failed_dial_makes_no_channel() {
    let mut host = Live::new(Input(vec![], 0));
    let to = addr("255.255.255.255:9");
    assert!(call(&mut host, Hypercall::Connect { channel: ch(4), to }).0 < 0);
    let recv = Hypercall::Recv { channel: ch(4), most: 16, peek: false };
    assert_eq!(call(&mut host, recv).0, -libc::ECONNRESET as i64);
}

/// The VMM is the boundary: it makes only internet sockets. A CONNECT or
/// SEND_TO naming a Unix socket's path, which the kernel never sends, is
/// no `Hypercall`, and ends the VM (a program's sendto of one fails in the
/// kernel, as the host's Linux would answer it).
#[test]
fn only_internet_addresses() {
    // A sockaddr_un of /run/x.
    let mut unix = [0; 16];
    unix[..8].copy_from_slice(&[&(libc::AF_UNIX as u16).to_le_bytes()[..], b"/run/x"].concat());
    let connect = request(CONNECT, FIRST_DIALED, 0, 0, &unix);
    assert!(Hypercall::decode(&connect).is_err_and(|e| e.contains("never makes")));
    let send_to = request(SEND_TO, FIRST_DIALED, 16, 0, &[&unix[..], b"x"].concat());
    assert!(Hypercall::decode(&send_to).is_err_and(|e| e.contains("never makes")));
}

/// A ping socket (DATAGRAM, ICMP) is the host's ICMP datagram socket of
/// the family, never a raw one: its echo to the gateway brings a reply,
/// after the sender's sockaddr.
#[test]
fn a_ping_socket_is_icmp_only() {
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |c| call(&mut host, c);
    let dial = Hypercall::Datagram { channel: ch(4), v6: false, protocol: Protocol::Icmp };
    assert_eq!(call(dial).0, 0);
    let echo = [8, 0, 0, 0, 0, 0, 0, 1];
    let to = addr("172.17.0.1:0");
    assert_eq!(call(Hypercall::SendTo { channel: ch(4), to, bytes: &echo }).0, 8);
    call(wait(4, libc::POLLIN));
    let (n, _, reply) = call(Hypercall::Recv { channel: ch(4), most: 16, peek: false });
    assert_eq!((n, reply.get(SOCKADDR_IN6_SIZE)), (8, Some(&0)), "an echo reply");
}

/// A listener: with no address (no `--addr`) LISTEN is EACCES;
/// with one, it binds the port there; an ACCEPT on it takes a connection
/// onto the channel it names, responding with that channel and the peer
/// (-EAGAIN with none waiting, and the host's time only with one), the
/// connection then a stream's channel; its CLOSE frees the port.
#[test]
fn a_listener_accepts_onto_a_new_channel() {
    let mut host = Live::new(Input(vec![], 0));
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let listen = Hypercall::Listen { channel: ch(4), port };
    // No address (no `--addr`): the guest's listeners are its own.
    assert_eq!(call(&mut host, listen).0, -libc::EACCES as i64);
    let address = std::net::Ipv4Addr::new(127, 0, 9, 10);
    host.net.listen_at = Some(address);
    assert_eq!(call(&mut host, listen), (0, 0, vec![]));
    let accept = Hypercall::Accept { listener: ch(4), into: ch(5) };
    assert_eq!(call(&mut host, accept), (-libc::EAGAIN as i64, 0, vec![]));
    let mut client = std::net::TcpStream::connect((address, port)).unwrap();
    let (result, time, peer) = call(&mut host, accept);
    let local = client.local_addr().unwrap();
    assert_eq!((result, &peer[..16]), (5, &sockaddr(local)[..]));
    assert!(time > 0);
    assert_eq!(call(&mut host, Hypercall::Send { channel: ch(5), bytes: b"hi" }).0, 2);
    let mut hi = [0; 2];
    client.read_exact(&mut hi).unwrap();
    assert_eq!(&hi, b"hi");
    assert_eq!(call(&mut host, Hypercall::Close { channel: ch(4) }).0, 0);
    TcpListener::bind((address, port)).expect("the port freed");
}

/// A VM holds at most 64 host listeners: the next LISTEN is -EMFILE, its
/// port not taken, and one closed makes room.
#[test]
fn at_most_64_listeners() {
    let mut host = Live::new(Input(vec![], 0));
    host.net.listen_at = Some(std::net::Ipv4Addr::new(127, 0, 9, 11));
    let mut listen = |n| call(&mut host, Hypercall::Listen { channel: ch(n), port: 0 }).0;
    let past = FIRST_DIALED + respond::MAX_LISTENERS as u32;
    assert!((FIRST_DIALED..past).all(|channel| listen(channel) == 0));
    assert_eq!(listen(past), -libc::EMFILE as i64);
    assert_eq!(call(&mut host, Hypercall::Close { channel: ch(FIRST_DIALED) }).0, 0);
    assert_eq!(call(&mut host, Hypercall::Listen { channel: ch(past), port: 0 }).0, 0);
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
    let to = at_gateway(&listener);
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |c| call(&mut host, c);
    let first = call(Hypercall::Connect { channel: ch(4), to }).0;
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
    call(wait(4, libc::POLLRDHUP));
    assert_eq!(call(Hypercall::ConnectStatus { channel: ch(4), to }).0, 0, "connected");
    let recv = Hypercall::Recv { channel: ch(4), most: 64, peek: false };
    let (n, _, bytes) = call(recv);
    assert_eq!((n, bytes), (5, b"bytes".to_vec()));
    assert_eq!(call(recv).0, -libc::ECONNRESET as i64);
}

/// The host is reached only at the gateway, 172.17.0.1 (IPv4 or
/// v4-mapped), its 127.0.0.1: a CONNECT, a CONNECT_STATUS, or a SEND_TO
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
    let mut call = |c| call(&mut host, c);
    let datagram = |n, v6| Hypercall::Datagram { channel: ch(n), v6, protocol: Protocol::Udp };
    assert_eq!(call(datagram(4, false)).0, 0);
    assert_eq!(call(datagram(5, true)).0, 0);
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
        let to = addr(&format!("{ip}:{tcp_port}"));
        assert_eq!(call(Hypercall::Connect { channel: ch(6), to }).0, eperm, "CONNECT {ip}");
        let to = addr(&format!("{ip}:{udp_port}"));
        let channel = ch(if to.is_ipv4() { 4 } else { 5 });
        let send = Hypercall::SendTo { channel, to, bytes: b"x" };
        assert_eq!(call(send).0, eperm, "SEND_TO {ip}");
    }
    // An address beyond the host goes as it is (TEST-NET-1, going on).
    let beyond = Hypercall::Connect { channel: ch(6), to: addr("192.0.2.1:9") };
    let going_on = [0, -libc::EINPROGRESS as i64];
    assert!(going_on.contains(&call(beyond).0), "CONNECT beyond");
    assert_eq!(call(Hypercall::Close { channel: ch(6) }).0, 0);
    // The gateway, IPv4 and v4-mapped, reaches the host's 127.0.0.1.
    for (n, ip) in [(6, "172.17.0.1"), (7, "[::ffff:172.17.0.1]")] {
        let to = addr(&format!("{ip}:{tcp_port}"));
        assert_eq!(call(Hypercall::Connect { channel: ch(n), to }).0, 0, "CONNECT {ip}");
        call(wait(n, libc::POLLOUT));
        for refused in ["127.0.9.9", "169.254.169.254", "[::1]"] {
            let again = addr(&format!("{refused}:{tcp_port}"));
            let status = Hypercall::ConnectStatus { channel: ch(n), to: again };
            assert_eq!(call(status).0, eperm, "again {refused}");
        }
        assert_eq!(call(Hypercall::ConnectStatus { channel: ch(n), to }).0, 0, "again {ip}");
        drop(listener.accept().unwrap());
        let to = addr(&format!("{ip}:{udp_port}"));
        let channel = ch(if to.is_ipv4() { 4 } else { 5 });
        assert_eq!(call(Hypercall::SendTo { channel, to, bytes: b"x" }).0, 1, "SEND_TO {ip}");
        assert_eq!(udp.recv(&mut [0; 2]).unwrap(), 1);
    }
}

/// What fuzzing found (kernook-vmm/fuzz's `calls` target), kept in
/// tests/fuzz/found: the inputs that panicked the VMM before `decode` (rewritten
/// in its format), and a corpus that covers what the target reached, as
/// a guest's steps (tests/fuzz), each responded to or the VM refused,
/// never a panic or an error of the host's.
#[test]
fn found_by_fuzzing() {
    let found =
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fuzz/found")).unwrap();
    for input in found {
        fuzz::steps(&std::fs::read(input.unwrap().path()).unwrap());
    }
}
