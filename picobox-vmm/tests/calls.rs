//! The calls as a live responder responds to them (`Live`'s `Responder::respond`): stdin,
//! and the dialed channels as host sockets (`Net`). A POLL waits, for time
//! or a channel (CONTROL too); a read of stdin is responded to by `Stdio::stdin` (here
//! at once, -EAGAIN for none yet); only responses that bring something from
//! outside carry the host's time.

use picobox_abi::*;
use picobox_vmm::live::{self, Live, Stdio};
use picobox_vmm::{Exit, Memory, Mmap, Ran, Responder, Then, hypercall};
use std::io::{self, Read, Write};
use std::mem::offset_of;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsRawFd;

mod fuzz;

/// Stdin a chunk at a time (as much of it as a read has room for), its
/// reads counted, at time 7.
struct Input(Vec<&'static [u8]>, usize);

impl Stdio for Input {
    fn output(&mut self, _: Channel, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<live::Input> {
        let chunk = self.0.remove(0);
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        self.1 += 1;
        Ok(live::Input::Read(n))
    }
    fn now(&mut self) -> io::Result<u64> {
        Ok(7)
    }
}

type Responded = (i64, u64, Vec<u8>);

/// `call`, as `host` responds to it: its response's result, time, and data.
fn call<S: Stdio>(host: &mut Live<S>, call: Hypercall) -> Responded {
    let mut data = vec![0u8; MAX_RECV + SOCKADDR_IN6_SIZE];
    let (head, n, Then::Run) = host.respond(call, &mut data, &mut || {}).unwrap() else { panic!() };
    (head.result, head.time, data[..n].to_vec())
}

/// Dialed channel `n`.
fn ch(n: u32) -> Channel {
    Channel::new(n).unwrap()
}

/// A POLL's pair: `events` on `channel`.
fn pair(channel: u32, events: i16) -> [[u8; 8]; 1] {
    [(u64::from(events as u16) << 32 | u64::from(channel)).to_le_bytes()]
}

/// A POLL for `events` on `channel`, for good (its pair kept for good too,
/// so a test's calls share one lifetime).
fn wait(channel: u32, events: i16) -> Hypercall<'static> {
    let channels = Box::leak(Box::new(pair(channel, events)));
    Hypercall::Poll { channels, timeout: FOREVER }
}

fn addr(at: &str) -> SocketAddr {
    at.parse().unwrap()
}

/// A read of stdin reads it, at most `most`, with the host's time: each
/// read one of the host's, the end 0, and the next reads again.
#[test]
fn a_read_reads_stdin() {
    let mut host = Live::new(Input(vec![b"abc", b"", b"de"], 0));
    let control = Channel::CONTROL;
    let mut recv = |most| call(&mut host, Hypercall::Recv { channel: control, most, peek: false });
    assert_eq!(recv(MAX_RECV), (3, 7, b"abc".to_vec()));
    assert_eq!(recv(MAX_RECV), (0, 7, vec![]));
    assert_eq!(recv(1), (1, 7, b"d".to_vec()));
    assert_eq!(host.source.1, 3);
}

/// Stdin a pipe's read end, read without waiting.
struct Piped(i32);

impl Stdio for Piped {
    fn output(&mut self, _: Channel, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<live::Input> {
        let n = unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(live::Input::Read(n as usize));
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::WouldBlock { Ok(live::Input::NoneYet) } else { Err(e) }
    }
    fn stdin_fd(&self) -> Option<i32> {
        Some(self.0)
    }
}

/// A read of stdin with nothing yet is -EAGAIN at once, with no time; a
/// POLL for CONTROL waits until something comes, then says it is
/// readable, and the read takes it.
#[test]
fn stdin_is_waited_for() {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
    let mut host = Live::new(Piped(fds[0]));
    let recv = Hypercall::Recv { channel: Channel::CONTROL, most: MAX_RECV, peek: false };
    assert_eq!(call(&mut host, recv), (-libc::EAGAIN as i64, 0, vec![]));
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(unsafe { libc::write(fds[1], b"hi".as_ptr().cast(), 2) }, 2);
    });
    // Answered once the bytes came (no events, had it answered before).
    let (_, _, events) = call(&mut host, wait(CONTROL, libc::POLLIN));
    assert_eq!(events, (libc::POLLIN as u32).to_le_bytes());
    assert_eq!(call(&mut host, recv).2, b"hi");
    writer.join().unwrap();
}

/// A read of stdin takes no buffer of `MAX_RECV` from the stack, which
/// each read would zero: it runs in a thread with less stack than that.
#[test]
fn a_read_of_stdin_takes_no_buffer_from_the_stack() {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
    assert_eq!(unsafe { libc::write(fds[1], b"abc".as_ptr().cast(), 3) }, 3);
    let mut host = Live::new(Piped(fds[0]));
    let recv = Hypercall::Recv { channel: Channel::CONTROL, most: MAX_RECV, peek: false };
    let small = std::thread::Builder::new().stack_size(MAX_RECV / 2);
    let read = small.spawn(move || call(&mut host, recv).2).unwrap();
    assert_eq!(read.join().unwrap(), b"abc");
}

/// A POLL for CONTROL up to `timeout`: its result, and the pair's events.
fn wait_up_to(host: &mut Live<Piped>, timeout: u64) -> (i64, Vec<u8>) {
    let channels = &pair(CONTROL, libc::POLLIN);
    let (result, _, events) = call(host, Hypercall::Poll { channels, timeout });
    (result, events)
}

/// A signal to the host mid-POLL (SIGWINCH, its handler a no-op, so the
/// poll is interrupted) is no answer: the POLL waits out its time, as the
/// guest reads one with nothing ready as its timeout passed.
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
    let start = std::time::Instant::now();
    assert_eq!(wait_up_to(&mut host, 100 * ms), (0, vec![0; 4]));
    assert!(start.elapsed().as_millis() >= 100, "answered at {:?}", start.elapsed());
    signal.join().unwrap();
}

/// A request's bytes, `data` after its head, as a guest may write one.
fn request(op: u32, channel: u32, arg: u32, flags: u32, data: &[u8]) -> Vec<u8> {
    let mut request = [&[0; REQUEST_HEAD][..], data].concat();
    Request { op, channel, arg, flags }.write(&mut request);
    request
}

/// A POLL of MAX_CHANNELS pairs, the most our kernel lists, every one the
/// same channel the host doesn't know (each answered ready at once), is
/// answered within the response area: a word a pair (with the soft fd
/// limit at the hard one, as `pbox` raises it). Under a soft limit below
/// its pollfds (two a pair) the host's poll fails, its -errno a response
/// `check_response` refuses, so the host's error ends the VM, not a
/// response of stale events. One pair more, or as many as a request holds,
/// is a request the kernel never makes, refused before the host allocates
/// for it. Our kernel lists each channel once: only a hostile guest's POLL
/// comes to this.
#[test]
fn the_largest_poll() {
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    let private = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let ram = 2 << 20;
    let map = Mmap::new(RAM_START as usize + ram, rw, private | libc::MAP_NORESERVE, -1).unwrap();
    // No image: a page reserved where it would be.
    let no_image = Mmap::new(PAGE_SIZE as usize, libc::PROT_NONE, private, -1).unwrap();
    let mut memory = Memory::from_map(map, ram as u64, no_image);
    let area = HYPERCALL_AREA.0 as usize;
    let mut host = Live::new(Input(vec![], 0));
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
    // A POLL of `n` pairs with the soft limit at `soft`, the limit as it
    // was after.
    let mut poll_under = |n, soft| {
        let pairs = pair(5, libc::POLLIN).repeat(n);
        let timeout = &FOREVER.to_le_bytes()[..];
        let wait = request(POLL, 0, 0, 0, &[timeout, pairs.as_flattened()].concat());
        let port = (wait.len() as u32).to_le_bytes();
        let set = libc::rlimit { rlim_cur: soft, ..limit };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &set) }, 0);
        memory.guest_bytes_mut()[area..][..wait.len()].copy_from_slice(&wait);
        let ran = hypercall(&mut memory, &mut host, &port).map_err(|e| e.to_string());
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let response =
            Response::read(&memory.guest_bytes()[area + offset_of!(CallArea, response)..]);
        (ran, response)
    };
    let (ran, response) = poll_under(MAX_CHANNELS, limit.rlim_max);
    assert!(matches!(ran, Ok(None)), "{ran:?}");
    assert!(response.op == POLL && response.result >= 0, "{response:?}");
    let (ran, _) = poll_under(MAX_CHANNELS, 1024); // systemd's
    assert!(ran.as_ref().is_err_and(|e| e.contains("result: -22")), "{ran:?}");
    let most = (MAX_SEND - size_of::<u64>()) / size_of::<[u8; 8]>();
    for n in [MAX_CHANNELS + 1, most] {
        let (ran, _) = poll_under(n, 1024);
        let Ok(Some(Ran::Exited(Exit::Violation(why)))) = ran else { panic!("{n} pairs answered") };
        assert!(why.contains("never makes"), "{n} pairs: {why:.100}");
    }
}

/// The VMM is the boundary: a POLL the kernel never makes, of no pairs or
/// with one cut short, is no `Hypercall`, and ends the VM.
#[test]
fn a_wait_of_whole_pairs_only() {
    let [pair] = pair(CONTROL, libc::POLLIN);
    for listed in [&[][..], &pair[..4], &[&pair[..], &pair[..4]].concat()] {
        let wait = request(POLL, 0, 0, 0, &[&FOREVER.to_le_bytes()[..], listed].concat());
        assert!(Hypercall::decode(&wait).is_err_and(|e| e.contains("never makes")), "{listed:?}");
    }
}

/// A channel `Net` doesn't know (a copy's, whose `Net` is a fresh one, or
/// one a replay dialed, the host never did, once the run goes on live) is
/// reset: a call on it is ECONNRESET, and a wait for it returns at once,
/// ready for what it awaits, so the program finds out; a hangup of
/// all of it is 0, and a DIAL dials it anew (the host can't tell it from a
/// first).
#[test]
fn a_channel_unknown_is_reset() {
    let mut host = Live::new(Input(vec![], 0));
    let recv = Hypercall::Recv { channel: ch(5), most: 16, peek: false };
    assert_eq!(call(&mut host, recv).0, -libc::ECONNRESET as i64);
    let (_, _, events) = call(&mut host, wait(5, libc::POLLIN));
    assert_eq!(events, ((libc::POLLIN | libc::POLLNVAL) as u32).to_le_bytes());
    let all = Hypercall::Hangup { channel: ch(5), how: How::All };
    assert_eq!(call(&mut host, all).0, 0);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = listener.local_addr().unwrap();
    assert_eq!(
        call(&mut host, Hypercall::Dial { channel: ch(5), kind: DialKind::Tcp { to } }).0,
        0
    );
    listener.accept().unwrap();
}

/// A stream: connected (a DIAL again says so), its bytes both ways, a
/// peek, its writing shut, then the peer's end, and closed, gone; a
/// refused one says so at the DIAL again. The host's time comes on a POLL's
/// response and a RECV's of bytes or the end; a DIAL's, a SEND's, a
/// HANGUP's, and a RECV's of none yet carry 0.
#[test]
fn a_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = listener.local_addr().unwrap();
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |c| call(&mut host, c);
    let recv = |peek| Hypercall::Recv { channel: ch(5), most: 16, peek };
    assert_eq!(
        call(Hypercall::Dial { channel: ch(5), kind: DialKind::Tcp { to } }),
        (0, 0, vec![])
    );
    let (mut peer, _) = listener.accept().unwrap();
    assert_ne!(call(wait(5, libc::POLLOUT)).1, 0);
    let status = |n| Hypercall::Dial { channel: ch(n), kind: DialKind::Tcp { to } };
    assert_eq!(call(status(5)).0, 0);
    assert_eq!(call(status(5)).0, -libc::EISCONN as i64);
    assert_eq!(call(recv(false)), (-libc::EAGAIN as i64, 0, vec![]));
    assert_eq!(call(Hypercall::Send { channel: ch(5), to: None, bytes: b"hi" }), (2, 0, vec![]));
    let shut = Hypercall::Hangup { channel: ch(5), how: How::Write };
    assert_eq!(call(shut), (0, 0, vec![]));
    let mut hi = Vec::new();
    peer.read_to_end(&mut hi).unwrap(); // or the close would reset it
    assert_eq!(hi, b"hi");
    peer.write_all(b"yo").unwrap();
    drop(peer);
    call(wait(5, libc::POLLIN));
    let (n, time, yo) = call(recv(true));
    assert_eq!((n, yo), (2, b"yo".to_vec()));
    assert_ne!(time, 0);
    let (n, time, yo) = call(recv(false));
    assert_eq!((n, yo), (2, b"yo".to_vec()));
    assert_ne!(time, 0);
    let (end, time, _) = call(recv(false));
    assert_eq!(end, 0);
    assert_ne!(time, 0);
    assert_eq!(call(Hypercall::Hangup { channel: ch(5), how: How::All }), (0, 0, vec![]));
    assert_eq!(call(recv(false)).0, -libc::ECONNRESET as i64);
    drop(listener);
    assert_eq!(call(Hypercall::Dial { channel: ch(6), kind: DialKind::Tcp { to } }).0, 0);
    call(wait(6, libc::POLLOUT));
    assert_eq!(call(status(6)).0, -libc::ECONNREFUSED as i64);
}

/// A connect the host can't make at once (here, nowhere to route it)
/// fails at its DIAL, which makes no channel.
#[test]
fn a_failed_dial_makes_no_channel() {
    let mut host = Live::new(Input(vec![], 0));
    let to = addr("255.255.255.255:9");
    assert!(call(&mut host, Hypercall::Dial { channel: ch(5), kind: DialKind::Tcp { to } }).0 < 0);
    let recv = Hypercall::Recv { channel: ch(5), most: 16, peek: false };
    assert_eq!(call(&mut host, recv).0, -libc::ECONNRESET as i64);
}

/// The VMM is the boundary: it makes only internet sockets. A DIAL or
/// SEND to a Unix socket's path, which the kernel never sends, is
/// no `Hypercall`, and ends the VM (a program's sendto of one fails in the
/// kernel, as the host's Linux would answer it).
#[test]
fn only_internet_addresses() {
    // A sockaddr_un of /run/x.
    let mut unix = [0; 16];
    unix[..8].copy_from_slice(&[&(libc::AF_UNIX as u16).to_le_bytes()[..], b"/run/x"].concat());
    let connect = request(DIAL, FIRST_DIALED, 0, 0, &unix);
    assert!(Hypercall::decode(&connect).is_err_and(|e| e.contains("never makes")));
    let write_to = request(SEND, FIRST_DIALED, 0, 1, &[&unix[..], b"x"].concat());
    assert!(Hypercall::decode(&write_to).is_err_and(|e| e.contains("never makes")));
}

/// A ping socket (a DIAL of the ICMP `DialKind`) is the host's ICMP datagram socket of
/// the family, never a raw one: its echo to the host brings a reply,
/// after the sender's sockaddr.
#[test]
fn a_ping_socket_is_icmp_only() {
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |c| call(&mut host, c);
    let dial = Hypercall::Dial { channel: ch(5), kind: DialKind::Icmp { v6: false } };
    assert_eq!(call(dial).0, 0);
    let echo = [8, 0, 0, 0, 0, 0, 0, 1];
    let to = addr("127.0.0.1:0");
    assert_eq!(call(Hypercall::Send { channel: ch(5), to: Some(to), bytes: &echo }).0, 8);
    call(wait(5, libc::POLLIN));
    let (n, _, reply) = call(Hypercall::Recv { channel: ch(5), most: 16, peek: false });
    assert_eq!((n, reply.get(SOCKADDR_IN6_SIZE)), (8, Some(&0)), "an echo reply");
    // A DIAL again naming no peer: nothing to connect.
    assert_eq!(call(dial).0, -libc::EISCONN as i64);
}

/// A UDP DIAL with an address connects the host's socket, so a port with
/// nothing there is ECONNREFUSED at the next receive, as on Linux; a DIAL
/// again connects it elsewhere, whose replies it then takes.
#[test]
fn a_connected_udp_socket_is_connected_on_the_host() {
    let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let echo = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |c| call(&mut host, c);
    let dial = |to| Hypercall::Dial { channel: ch(5), kind: DialKind::Udp { v6: false, to } };
    assert_eq!(call(dial(Some(closed))).0, 0);
    assert_eq!(call(Hypercall::Send { channel: ch(5), to: None, bytes: b"x" }).0, 1);
    call(wait(5, libc::POLLIN));
    let recv = Hypercall::Recv { channel: ch(5), most: 16, peek: false };
    assert_eq!(call(recv).0, -libc::ECONNREFUSED as i64);
    assert_eq!(call(dial(Some(echo.local_addr().unwrap()))).0, 0);
    assert_eq!(call(Hypercall::Send { channel: ch(5), to: None, bytes: b"y" }).0, 1);
    let (_, from) = echo.recv_from(&mut [0; 1]).unwrap();
    echo.send_to(b"z", from).unwrap();
    call(wait(5, libc::POLLIN));
    assert_eq!(call(recv).0, 1);
}

/// A listener: with no address (`--no-publish`) LISTEN is EACCES;
/// with one, it binds the port there; an ACCEPT on it takes a connection
/// onto the channel it names, responding with that channel and the peer
/// (-EAGAIN with none waiting, and the host's time only with one), the
/// connection then a stream's channel; its HANGUP frees the port.
#[test]
fn a_listener_accepts_onto_a_new_channel() {
    let mut host = Live::new(Input(vec![], 0));
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let listen = Hypercall::Listen { channel: ch(5), port };
    // No address (`--no-publish`): the guest's listeners are its own.
    assert_eq!(call(&mut host, listen).0, -libc::EACCES as i64);
    let address = std::net::Ipv4Addr::new(127, 0, 9, 10);
    host.net.listen_at = Some(address);
    assert_eq!(call(&mut host, listen), (0, 0, vec![]));
    let accept = Hypercall::Accept { listener: ch(5), into: ch(6) };
    assert_eq!(call(&mut host, accept), (-libc::EAGAIN as i64, 0, vec![]));
    let mut client = std::net::TcpStream::connect((address, port)).unwrap();
    let (result, time, peer) = call(&mut host, accept);
    let local = client.local_addr().unwrap();
    assert_eq!((result, &peer[..16]), (6, &sockaddr(local).0[..16]));
    assert!(time > 0);
    assert_eq!(call(&mut host, Hypercall::Send { channel: ch(6), to: None, bytes: b"hi" }).0, 2);
    let mut hi = [0; 2];
    client.read_exact(&mut hi).unwrap();
    assert_eq!(&hi, b"hi");
    assert_eq!(call(&mut host, Hypercall::Hangup { channel: ch(5), how: How::All }).0, 0);
    TcpListener::bind((address, port)).expect("the port freed");
}

/// An IPv4 peer's address in an ACCEPT's or a datagram RECV's response
/// is its sockaddr_in and zeros to SOCKADDR_IN6_SIZE, whatever the
/// response area held before (guest RAM, a call's before): the same call
/// gives the same bytes, so two runs alike record journals alike.
#[test]
fn an_ipv4_peer_is_answered_the_same_over_any_bytes() {
    let mut host = Live::new(Input(vec![], 0));
    let address = std::net::Ipv4Addr::new(127, 0, 9, 12);
    host.net.listen_at = Some(address);
    // `call`, its response's data over a response area of `stale` bytes.
    let mut over = |call: Hypercall, stale: u8| {
        let mut data = vec![stale; MAX_RECV + SOCKADDR_IN6_SIZE];
        let (head, n, _) = host.respond(call, &mut data, &mut || {}).unwrap();
        assert!(head.result >= 0, "{head:?}");
        data[..n].to_vec()
    };
    let port = TcpListener::bind((address, 0)).unwrap().local_addr().unwrap().port();
    assert_eq!(over(Hypercall::Listen { channel: ch(5), port }, 0), b"");
    let mut peers = Vec::new();
    for (into, stale) in [(6, 0), (7, 0xff)] {
        let _client = std::net::TcpStream::connect((address, port)).unwrap();
        peers.push(over(Hypercall::Accept { listener: ch(5), into: ch(into) }, stale));
    }
    let datagrams = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = datagrams.local_addr().unwrap();
    let dial = Hypercall::Dial { channel: ch(8), kind: DialKind::Udp { v6: false, to: Some(to) } };
    over(dial, 0);
    over(Hypercall::Send { channel: ch(8), to: None, bytes: b"x" }, 0);
    let (_, from) = datagrams.recv_from(&mut [0; 1]).unwrap();
    for stale in [0, 0xff] {
        datagrams.send_to(b"y", from).unwrap();
        over(wait(8, libc::POLLIN), 0);
        peers.push(over(Hypercall::Recv { channel: ch(8), most: 1, peek: false }, stale));
    }
    for peer in &peers {
        assert_eq!(peer[16..SOCKADDR_IN6_SIZE], [0; 12], "{peers:?}");
    }
}

/// A VM holds at most 64 host listeners: the next LISTEN is -EMFILE, its
/// port not taken, and one closed makes room.
#[test]
fn at_most_64_listeners() {
    let mut host = Live::new(Input(vec![], 0));
    let address = std::net::Ipv4Addr::new(127, 0, 9, 11);
    host.net.listen_at = Some(address);
    let mut listen = |n| call(&mut host, Hypercall::Listen { channel: ch(n), port: 0 }).0;
    let past = FIRST_DIALED + live::MAX_LISTENERS as u32;
    assert!((FIRST_DIALED..past).all(|channel| listen(channel) == 0));
    assert_eq!(listen(past), -libc::EMFILE as i64);
    assert_eq!(
        call(&mut host, Hypercall::Hangup { channel: ch(FIRST_DIALED), how: How::All }).0,
        0
    );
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
    let to = listener.local_addr().unwrap();
    let mut host = Live::new(Input(vec![], 0));
    let mut call = |c| call(&mut host, c);
    let first = call(Hypercall::Dial { channel: ch(5), kind: DialKind::Tcp { to } }).0;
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
    // The reset in: a POLL for a hangup alone, which the bytes don't end.
    call(wait(5, libc::POLLRDHUP));
    assert_eq!(
        call(Hypercall::Dial { channel: ch(5), kind: DialKind::Tcp { to } }).0,
        0,
        "connected"
    );
    let recv = Hypercall::Recv { channel: ch(5), most: 64, peek: false };
    let (n, _, bytes) = call(recv);
    assert_eq!((n, bytes), (5, b"bytes".to_vec()));
    assert_eq!(call(recv).0, -libc::ECONNRESET as i64);
}

/// What fuzzing found (picobox-vmm/fuzz's `calls` target), kept in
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
