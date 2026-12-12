//! The network through real servers on the host, their answers journaled
//! and replayed; the internet's (DNS upstream, PyPI) in `the_internet`,
//! which ./test.sh leaves out (its header says when to run it).

use picobox_host::Exit;
use picobox_host::journal::Header;
use picobox_tests::{
    Captured, LISTEN_AT, Outcome, free_port, host_address, image, record, reference, replay,
    run_on, vm,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::thread;
use std::time::Duration;

/// The network brings the host's time into a run (a receive's answer
/// carries it, and a wait's that found a socket ready, not a wait's own
/// timeout; the wall clock moves to it), and with it which socket is ready
/// first: two runs of a program that uses it can differ, as Chromium's
/// dump-dom did (it asks Google's servers, and its threads read /proc in
/// another order when the DNS answers came in another). What repeats is a
/// run and its replay, which `vm` compares.
#[test]
fn replay_repeats_the_network() {
    let host = host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let receive = format!(
        "import socket, time
socket.create_connection(('{host}', {})).recv(1)
print(time.time_ns())",
        server.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || server.accept().unwrap().0.write_all(b"x").unwrap());
    vm(image(&reference("python")), &["python3", "-c", &receive]);
    serving.join().unwrap();
}

/// The guest's loopback is its own, as a container's: a host service
/// bound to the host's 127.0.0.1 alone is out of the guest's reach (a
/// connect to 127.0.0.1 is refused in the guest, where nothing listens,
/// and a datagram to any of the guest's own addresses, sent or connected,
/// EPERM, neither reaching the host; at the host's
/// other address nothing listens on that port), and one on the host's
/// other address (`host_address`) is reached there. `vm` replays it the
/// same.
#[test]
fn a_host_service_on_loopback_alone_is_out_of_reach() {
    let host = host_address();
    let loopback = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = loopback.local_addr().unwrap().port();
    // A port of its own: the TCP listener's, taken for UDP too, may be
    // another socket's UDP port already (AddrInUse).
    let datagrams = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let datagram_port = datagrams.local_addr().unwrap().port();
    let server = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import errno, socket
L = {port}
D = {datagram_port}
for at in (('127.0.0.1', L), ('{host}', L)):
    try: socket.create_connection(at, timeout=5)
    except OSError as e: print(errno.errorcode[e.errno])
for family, ip in ((4, '127.0.0.1'), (4, '0.0.0.0'), (4, '172.17.0.2'), (6, '::1'), (6, '::ffff:127.0.0.1')):
    u = socket.socket(socket.AF_INET6 if family == 6 else socket.AF_INET, socket.SOCK_DGRAM)
    try: u.sendto(b'x', (ip, D))
    except OSError as e: print(errno.errorcode[e.errno], end=' ')
    u.connect((ip, D))
    try: u.send(b'x')
    except OSError as e: print(errno.errorcode[e.errno])
print(socket.create_connection(('{host}', {})).recv(2))",
        server.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || server.accept().unwrap().0.write_all(b"hi").unwrap());
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    let want = format!("ECONNREFUSED\nECONNREFUSED\n{}b'hi'\n", "EPERM EPERM\n".repeat(5));
    assert_eq!(got, Outcome { output: want, exit: Exit::Code(0) });
    serving.join().unwrap();
    loopback.set_nonblocking(true).unwrap();
    assert!(loopback.accept().is_err(), "a guest's 127.0.0.1 reached the host's");
    datagrams.set_nonblocking(true).unwrap();
    assert!(datagrams.recv(&mut [0]).is_err(), "a guest's datagram reached the host's 127.0.0.1");
}

/// A program that read a connection dry, and no longer waits on it,
/// doesn't make time pass for real: its sleep is virtual, a jump (the
/// idle wait waits only on what a blocked thread waits for).
#[test]
fn a_sleep_after_a_dry_read_is_virtual() {
    let host = host_address();
    let quiet = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import socket, time
s = socket.create_connection(('{host}', {}))
s.setblocking(False)
try: s.recv(10)
except BlockingIOError: pass
time.sleep(120)
print('slept')",
        quiet.local_addr().unwrap().port()
    );
    let start = std::time::Instant::now();
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    assert_eq!(got, Outcome { output: "slept\n".into(), exit: Exit::Code(0) });
    // Before a real sleep would end, however loaded the host.
    let took = start.elapsed();
    assert!(took < Duration::from_secs(120), "{took:?}");
}

/// A poll, select, or epoll_wait over many host sockets asks the VMM once
/// (one POLL, a VM exit), not once per socket: idle Chromes' network
/// threads retry epoll_waits over ten each, and those exits were nearly
/// all the VM did. And a blocking
/// connect, woken writable, is done with no DIAL again to ask, and a UDP
/// connect makes no call.
#[test]
fn one_wait_per_poll() {
    let host = host_address();
    let quiet = TcpListener::bind((host, 0)).unwrap();
    // Each poller's answers by channel: a new connection, readable, and a
    // dup of it, among the quiet ones (a channel no earlier poll asked).
    let talker = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import os, select, socket
u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.connect(('{host}', 9))
ss = [socket.create_connection(('{host}', {})) for _ in range(16)]
p = select.poll()
ep = select.epoll()
for s in ss: p.register(s, select.POLLIN); ep.register(s, select.EPOLLIN)
for _ in range(100): p.poll(0); ep.poll(0); select.select(ss, [], [], 0)
print(len(p.poll(0)), len(ep.poll(0)), len(select.select(ss, ss, [], 0)[1]))
def talking():
    r = socket.create_connection(('{host}', {})); r.recv(1, socket.MSG_PEEK)
    return [r.fileno(), os.dup(r.fileno())], ss[:8] + [r] + ss[8:]
fds, xs = talking(); p = select.poll()
for s in xs + fds[1:]: p.register(s, select.POLLIN)
print(sorted(fd for fd, _ in p.poll(0)) == fds)
fds, xs = talking(); ep = select.epoll()
for s in xs + fds[1:]: ep.register(s, select.EPOLLIN)
print(sorted(fd for fd, _ in ep.poll(0)) == fds)
fds, xs = talking()
print(select.select(xs + fds[1:], [], [], 0)[0] == [xs[8], fds[1]])",
        quiet.local_addr().unwrap().port(),
        talker.local_addr().unwrap().port()
    );
    let talking = thread::spawn(move || {
        let talked: Vec<TcpStream> = (0..3)
            .map(|_| {
                let (mut conn, _) = talker.accept().unwrap();
                conn.write_all(b"x").unwrap();
                conn
            })
            .collect();
        talked
    });
    use picobox_abi::{Channel, Hypercall, Response};
    /// Counts the POLLs a run makes, and its DIALs.
    struct Waits<'a>(picobox_host::Live<Captured>, &'a mut [usize; 2]);

    impl picobox_host::Responder for Waits<'_> {
        fn output(&mut self, channel: Channel, bytes: &[u8]) -> std::io::Result<()> {
            self.0.output(channel, bytes)
        }
        fn respond(
            &mut self,
            call: Hypercall,
            data: &mut [u8],
            give_back: &mut dyn FnMut(),
        ) -> std::io::Result<(Response, usize, picobox_host::Then)> {
            self.1[0] += matches!(call, Hypercall::Poll { .. }) as usize;
            self.1[1] += matches!(call, Hypercall::Dial { .. }) as usize;
            self.0.respond(call, data, give_back)
        }
    }
    let reference = reference("python");
    let run = picobox_tests::config(&reference).run(vec!["python3".into(), "-c".into(), script]);
    let mut counts = [0; 2];
    let counting = Waits(picobox_host::Live::new(Captured::default()), &mut counts);
    let (got, log) = run_on(image(&reference), &run, true, counting, |host, _| Ok(host.0.source));
    let want = "0 0 16\nTrue\nTrue\nTrue\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) }, "{log}");
    drop(talking.join().unwrap());
    // 306 polls, and the connects' and peeks' waits: 16 a poll would be
    // 4,848.
    let [waits, dials] = counts;
    assert!(waits < 400, "{waits} POLLs");
    // Its 19 connects, a DIAL each, their outcomes read from the POLLs
    // that woke them; the UDP connect none (it only names the peer).
    assert_eq!(dials, 19, "DIALs");
}

/// A poll asking only to read a writable stream asks the host only to
/// read: with nothing come, each of 1,000 selects is a POLL's own
/// timeout, 8 bytes in the journal, not a response saying writable
/// (x11vnc's selects were most of a desktop's journal so), and so is each
/// of 1,000 epoll_waits; a poll of the socket for writing beside an
/// epoll holding it for reading finds it writable (the epoll's look, asked
/// to read alone, once took that away); and a select that blocks awaits
/// only reading, so its wait is one POLL, not one that writable answers
/// at once, again and again.
#[test]
fn a_poll_to_read_asks_the_host_only_to_read() {
    let host = host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import select, socket
s = socket.create_connection(('{host}', {}))
print(any(select.select([s], [], [], 0)[0] for _ in range(1000)))
ep = select.epoll(); ep.register(s, select.EPOLLIN)
print(any(ep.poll(0) for _ in range(1000)))
s.send(b'x')
p = select.poll(); p.register(ep.fileno(), select.POLLIN); p.register(s, select.POLLOUT)
print(p.poll(0) == [(s.fileno(), select.POLLOUT)])
print(select.select([s], [], [], 1)[0] == [s], s.recv(1))",
        server.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || {
        let (mut s, _) = server.accept().unwrap();
        thread::sleep(Duration::from_millis(500));
        s.write_all(b"x").unwrap();
        s
    });
    let reference = reference("python");
    let run = picobox_tests::config(&reference).run(vec!["python3".into(), "-c".into(), script]);
    let header = Header { image: String::new(), run };
    let (got, journal) = record(image(&reference), &header, Captured::default(), true);
    drop(serving.join().unwrap());
    assert_eq!(got, replay(image(&reference), &journal, true), "its replay differs");
    let (got, log) = got;
    let want = "False\nFalse\nTrue\nTrue b'x'\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) }, "{log}");
    let shown = picobox_host::journal::show(&journal, true).unwrap();
    let polls = shown.lines().filter(|line| line.contains("POLL on"));
    let answered = polls.filter(|line| !line.contains("timeout")).count();
    assert!(answered < 50, "{answered} POLLs not their own timeouts");
}

/// A connect whose channel the host doesn't know (a branch's copy's, its
/// socket gone) fails, ECONNRESET: its POLL's POLLOUT comes with POLLNVAL,
/// gone, not established, and asks no DIAL again (one would dial anew).
/// Here a responder that answers every DIAL without dialing it.
#[test]
fn a_connect_whose_channel_is_gone_fails() {
    use picobox_abi::{Channel, Hypercall, Response};
    struct Undialed(picobox_host::Live<Captured>);

    impl picobox_host::Responder for Undialed {
        fn output(&mut self, channel: Channel, bytes: &[u8]) -> std::io::Result<()> {
            self.0.output(channel, bytes)
        }
        fn respond(
            &mut self,
            call: Hypercall,
            data: &mut [u8],
            give_back: &mut dyn FnMut(),
        ) -> std::io::Result<(Response, usize, picobox_host::Then)> {
            match call {
                Hypercall::Dial { .. } => {
                    Ok((Response::to(&call, 0, 0), 0, picobox_host::Then::Run))
                }
                _ => self.0.respond(call, data, give_back),
            }
        }
    }
    let script = format!(
        "import socket
try: socket.create_connection(('{}', 9)); print('connected')
except OSError as e: print(type(e).__name__)",
        host_address()
    );
    let reference = reference("python");
    let run = picobox_tests::config(&reference).run(vec!["python3".into(), "-c".into(), script]);
    let host = Undialed(picobox_host::Live::new(Captured::default()));
    let (got, log) = run_on(image(&reference), &run, true, host, |host, _| Ok(host.0.source));
    let want = "ConnectionResetError\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) }, "{log}");
}

/// A host stream with more than one RECV waiting (1 MiB sent, then the
/// sender pausing, not closing), read under EPOLLET as tokio does: until
/// a short read, taken as drained, then a wait for the next edge. read
/// and recvmsg each take all there is, so a short read means drained; a
/// recvmsg of one RECV left bytes that no edge would announce, and the
/// reader waited for ever (here, its 2 s poll ran out).
#[test]
fn an_edge_triggered_reader_drains_a_stream() {
    let host = host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import os, select, socket, time
def drain(s, take):
    s.setblocking(False)
    ep = select.epoll()
    ep.register(s, select.EPOLLIN | select.EPOLLET)
    got = 0
    while got < 1 << 20 and ep.poll(2):
        while True:
            try: n = take(s)
            except BlockingIOError: break
            got += n
            if n < 1 << 20: break
    return got
a = socket.create_connection(('{host}', {port}))
b = socket.create_connection(('{host}', {port}))
time.sleep(0.5)
read = drain(a, lambda s: len(os.read(s.fileno(), 1 << 20)))
print(read, drain(b, lambda s: len(s.recvmsg(1 << 20)[0])))",
        port = server.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || {
        let sending = |(mut s, _): (TcpStream, _)| {
            thread::spawn(move || {
                s.write_all(&[b'x'; 1 << 20]).unwrap();
                s
            })
        };
        let a = sending(server.accept().unwrap());
        let b = sending(server.accept().unwrap());
        (a.join().unwrap(), b.join().unwrap())
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    assert_eq!(got, Outcome { output: "1048576 1048576\n".into(), exit: Exit::Code(0) });
    drop(serving.join().unwrap());
}

/// A poll of a host socket for neither reading nor writing (events 0: an
/// error or hangup alone, as POLLRDHUP alone asks), while it is ready for
/// both, waits for what comes next, here a reset: it awaited its channel
/// for nothing, so the idle wait found nothing awaited and, with no
/// deadline, ended the run as killed (137).
#[test]
fn a_poll_for_a_hangup_alone_waits_for_it() {
    let host = host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import select, socket
s = socket.create_connection(('{host}', {}))
s.recv(1, socket.MSG_PEEK)
p = select.poll()
p.register(s, 0)
print([events for _, events in p.poll()])",
        server.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || {
        let (mut conn, _) = server.accept().unwrap();
        conn.write_all(b"x").unwrap();
        thread::sleep(Duration::from_millis(500));
        close_with_reset(conn);
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    let hangup = libc::POLLERR | libc::POLLHUP;
    assert_eq!(got, Outcome { output: format!("[{hangup}]\n"), exit: Exit::Code(0) });
    serving.join().unwrap();
}

/// An EPOLLET entry on a socket whose connect was refused, then
/// connected again (a new host channel): the new connection's edge is
/// news, though the new channel has had as many edges as the old one had
/// when the refusal was reported. Counted per channel from 0, it matched
/// the entry's count and was taken for nothing new.
#[test]
fn an_edge_on_a_sockets_next_channel_is_news() {
    let host = host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let quiet = TcpListener::bind((host, 0)).unwrap();
    let (_held, closed) = picobox_tests::refusing_port();
    let script = format!(
        "import select, socket
s = socket.socket(); s.setblocking(False)
ep = select.epoll()
s.connect_ex(('{host}', {closed}))
ep.register(s, select.EPOLLIN | select.EPOLLOUT | select.EPOLLET)
print(bool(ep.poll(5)), s.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR) != 0)
s.connect_ex(('{host}', {}))
q = socket.create_connection(('{host}', {}))
select.select([q], [], [], 0.3)
print([e & select.EPOLLOUT != 0 for _, e in ep.poll(2)])",
        server.local_addr().unwrap().port(),
        quiet.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || (server.accept().unwrap().0, quiet.accept().unwrap().0));
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    assert_eq!(got, Outcome { output: "True True\n[True]\n".into(), exit: Exit::Code(0) });
    drop(serving.join().unwrap());
}

/// A thread receiving on, or polling, a datagram socket that has sent
/// nothing yet (no host channel, so nothing to wait on) is woken by
/// another thread's send from it, and gets the reply: on Linux the send
/// binds the socket the receiver waits on. With no key for it, the
/// receivers slept to their 5 s deadlines.
#[test]
fn a_datagram_receiver_wakes_at_its_sockets_first_send() {
    let host = host_address();
    let echo = std::net::UdpSocket::bind((host, 0)).unwrap();
    let script = format!(
        "import select, socket, threading, time
def received(s): got.append(s.recvfrom(10)[0])
def polled(s):
    if select.select([s], [], [], 5)[0]: received(s)
got = []
a, b = (socket.socket(socket.AF_INET, socket.SOCK_DGRAM) for _ in range(2))
threads = [threading.Thread(target=received, args=(a,)), threading.Thread(target=polled, args=(b,))]
for t in threads: t.start()
time.sleep(0.1)
start = time.monotonic()
for s in (a, b): s.sendto(b'ping', ('{host}', {}))
for t in threads: t.join()
print(got, time.monotonic() - start < 1)",
        echo.local_addr().unwrap().port()
    );
    let echoing = thread::spawn(move || {
        let mut buf = [0; 10];
        for _ in 0..2 {
            let (n, from) = echo.recv_from(&mut buf).unwrap();
            echo.send_to(&buf[..n], from).unwrap();
        }
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    let want = "[b'ping', b'ping'] True\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) });
    echoing.join().unwrap();
}

/// A connected UDP socket is connected on the host too, as on Linux:
/// it takes only its peer's datagrams, and a port with nothing there is
/// ECONNREFUSED at its next receive (glibc's resolver moves on to its next
/// server at once so). Unconnected on the host, it took the other
/// A UDP port on `host` that refuses, found by a probe from the host: a
/// privileged one, so no test running at once (none is root) can take it
/// between the probe and its use.
fn closed_udp_port(host: std::net::Ipv4Addr) -> u16 {
    let probe = std::net::UdpSocket::bind((host, 0)).unwrap();
    probe.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let refused = |port: u16| {
        probe.connect((host, port)).unwrap();
        // A refusal can be rate-limited away: three tries a port.
        (0..3).any(|_| {
            probe.send(b"?").unwrap();
            let got = probe.recv(&mut [0; 1]);
            got.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
        })
    };
    (1..1024).find(|&port| refused(port)).expect("a closed privileged UDP port")
}

/// sender's datagram first, and waited out its timeout for the refusal.
#[test]
fn a_connected_udp_socket_takes_its_peer_alone() {
    let host = host_address();
    let peer = std::net::UdpSocket::bind((host, 0)).unwrap();
    let other = std::net::UdpSocket::bind((host, 0)).unwrap();
    let closed = closed_udp_port(host);
    // `y` again every 200 ms, as a resolver would: Linux rate-limits its
    // port-unreachable ICMPs, and another test's can take this one's turn.
    let script = format!(
        "import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
s.connect(('{host}', {}))
s.send(b'x')
print(s.recv(10))
s.connect(('{host}', {closed}))
s.settimeout(0.2)
for _ in range(25):
    s.send(b'y')
    try:
        print(s.recv(10))
        break
    except socket.timeout:
        continue
    except OSError as e:
        print(type(e).__name__)
        break",
        peer.local_addr().unwrap().port()
    );
    let answering = thread::spawn(move || {
        let (_, from) = peer.recv_from(&mut [0; 1]).unwrap();
        other.send_to(b"other", from).unwrap();
        thread::sleep(Duration::from_millis(100));
        peer.send_to(b"peer", from).unwrap();
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    let want = "b'peer'\nConnectionRefusedError\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) });
    answering.join().unwrap();
}

/// Two host datagrams, the first of 65,500 bytes: each recvmsg takes one,
/// whole. When `MAX_RECV` was 65,484, the first filled recvmsg's first
/// part, and its loop for more (since cut to streams) took the second into
/// it, cutting the first to the second's 5 bytes and losing the second;
/// since it is 262,076, no UDP datagram fills a part, nor is one cut.
#[test]
fn recvmsg_takes_one_large_datagram() {
    let host = host_address();
    let peer = std::net::UdpSocket::bind((host, 0)).unwrap();
    let script = format!(
        "import socket, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.sendto(b'go', ('{host}', {}))
time.sleep(0.3)
s.settimeout(2)
first = s.recvmsg(70000)[0]
try: second = s.recvmsg(70000)[0]
except socket.timeout: second = b'(none)'
print(len(first) == 65500, set(first), second)",
        peer.local_addr().unwrap().port()
    );
    let sending = thread::spawn(move || {
        let (_, from) = peer.recv_from(&mut [0; 2]).unwrap();
        peer.send_to(&[b'a'; 65_500], from).unwrap();
        peer.send_to(b"hello", from).unwrap();
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    let want = "True {97} b'hello'\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) });
    sending.join().unwrap();
}

/// An ICMP datagram socket (Linux's ping socket, unprivileged within the
/// host's `ping_group_range`: Wine's ping, busybox's and iputils') is the
/// host's, as a UDP socket is: an echo to the host (`host_address`) gets
/// its reply, the host's kernel setting the identifier
/// and checksum, and the replay repeats it; connected, then disconnected
/// (AF_UNSPEC: still a ping socket, not UDP). The host's ping_group_range
/// must take the test's user (it fails at the first send otherwise).
#[test]
fn a_ping_socket_gets_the_hosts_reply() {
    let host = host_address();
    let script = format!(
        "import ctypes, socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_ICMP)
s.sendto(bytes([8, 0, 0, 0, 0, 0, 0, 1]) + b'picobox', ('{host}', 0))
reply, (host, _) = s.recvfrom(100)
print(reply[0], reply[6:], host)
s.connect(('{host}', 0))
s.send(bytes([8, 0, 0, 0, 0, 0, 0, 2]))
print(s.recv(100)[7])
ctypes.CDLL(None).connect(s.fileno(), bytes(16), 16)
s.sendto(bytes([8, 0, 0, 0, 0, 0, 0, 3]), ('{host}', 0))
print(s.recvfrom(100)[0][7])"
    );
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    let want = format!("0 b'\\x00\\x01picobox' {host}\n2\n3\n");
    assert_eq!(got, Outcome { output: want, exit: Exit::Code(0) });
}

/// A sendmsg copies no more of its buffers than one send takes (what a
/// call to the VMM carries, what a pipe has room for), whatever their
/// size: a 64 MiB buffer sent whole, a sendmsg at a time, to a server on
/// the host and to a socketpair's reader, leaves the free memory
/// (MemFree less Slab) where it was. Gathered whole, each call copied the rest of
/// the buffer onto the kernel heap, which kept its 64 MiB (and a buffer
/// larger than the heap could grow ended the run). Prints the MiB lost.
#[test]
fn a_sendmsg_copies_what_one_send_takes() {
    let host = host_address();
    const SIZE: usize = 64 << 20;
    let server = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import os, socket, threading
SIZE = {SIZE}
data = memoryview(b'x' * SIZE)
def free():
    m = dict(l.split()[:2] for l in open('/proc/meminfo'))
    return int(m['MemFree:']) - int(m['Slab:']) >> 10
def send_all(s):
    at = 0
    while at < SIZE:
        at += s.sendmsg([data[at:]])
    s.close()
def drain(s):
    got = 0
    while got < SIZE:
        got += len(s.recv(1 << 16))
    print(got == SIZE)
before = free()
send_all(socket.create_connection(('{host}', {})))
a, b = socket.socketpair()
reader = threading.Thread(target=drain, args=(b,))
reader.start()
send_all(a)
reader.join()
print(before - free())",
        server.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || {
        let mut all = Vec::new();
        server.accept().unwrap().0.read_to_end(&mut all).unwrap();
        all.len()
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    assert_eq!(serving.join().unwrap(), SIZE);
    let lines: Vec<&str> = got.output.lines().collect();
    assert_eq!((lines.len(), lines[0], got.exit), (2, "True", Exit::Code(0)), "{}", got.output);
    let lost: i64 = lines[1].parse().unwrap();
    assert!(lost < 8, "sending 64 MiB took {lost} MiB");
}

/// One sendmsg of 256 KiB to a server on the host is one SEND, sent
/// whole (`MAX_SEND`): it returns all of it, not a 64 KiB call's part.
#[test]
fn a_sendmsg_of_256_kib_to_the_host_is_sent_whole() {
    let host = host_address();
    const SIZE: usize = 256 << 10;
    let server = TcpListener::bind((host, 0)).unwrap();
    let script = format!(
        "import socket
s = socket.create_connection(('{host}', {}))
print(s.sendmsg([b'x' * {SIZE}]))",
        server.local_addr().unwrap().port()
    );
    let serving = thread::spawn(move || {
        let mut all = Vec::new();
        server.accept().unwrap().0.read_to_end(&mut all).unwrap();
        all.len()
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &script]);
    assert_eq!(got, Outcome { output: format!("{SIZE}\n"), exit: Exit::Code(0) });
    assert_eq!(serving.join().unwrap(), SIZE);
}

/// The network: fetching from a server on the host (`host_address`), with
/// busybox's wget and Python's urllib (the server answers late, so the
/// guest waits for its socket), and the calls' edge cases. Each run is
/// recorded, and replays the same offline, once the servers are gone.
#[test]
fn network() {
    let host = host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let url = format!("http://{host}:{}/", server.local_addr().unwrap().port());
    let urllib = format!(
        "import urllib.request; print(urllib.request.urlopen('{url}').read().decode(), end='')"
    );
    // A thread blocked on a connection that never answers (no timeout)
    // doesn't stop another that spins on sched_yield.
    let silent = TcpListener::bind((host, 0)).unwrap();
    let spin = format!(
        "import os, socket, threading
s = socket.create_connection(('{host}', {}))
threading.Thread(target=s.recv, args=(1,), daemon=True).start()
for _ in range(1000): os.sched_yield()
print('spun')",
        silent.local_addr().unwrap().port()
    );
    // With a timeout, Python polls with one: the socket is ready long
    // before it, and the program must see that, not the timeout.
    // The clock: the image's creation at first, then, once the network
    // answers, the host's time (recorded, so the replay says the same).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let clock = format!(
        "import time, urllib.request
before = time.time()
urllib.request.urlopen('{url}').read()
print(before < {} <= time.time())",
        now.unwrap().as_secs()
    );
    // A connection the host never accepts (a listener whose backlog of 0
    // a connection fills drops the next SYN, as a firewall would): the
    // program's own connect timeout ends it, as requests' timeout tests
    // expect, not the host's two minutes of retries.
    let full = TcpListener::bind((host, 0)).unwrap();
    assert_eq!(unsafe { libc::listen(full.as_raw_fd(), 0) }, 0);
    let _held = TcpStream::connect(full.local_addr().unwrap()).unwrap();
    let connect_timeout = format!(
        "import socket, select, errno
P = {}
s = socket.socket(); s.setblocking(False)
print(errno.errorcode[s.connect_ex(('{host}', P))])
try: s.getpeername()
except OSError as e: print(errno.errorcode[e.errno])
print(select.select([], [s], [], 0.5)[1] == [])
print(errno.errorcode[s.connect_ex(('{host}', P))])
try: socket.create_connection(('{host}', P), timeout=0.5)
except OSError as e: print(e)",
        full.local_addr().unwrap().port()
    );
    let urllib_timeout = urllib.replace(&format!("('{url}')"), &format!("('{url}', timeout=5)"));
    // A writev more than a socket takes at once: its short write must
    // stop it (the program writes the rest), not skip to the next buffer.
    let sink = TcpListener::bind((host, 0)).unwrap();
    let writev = format!(
        "import os, socket
s = socket.create_connection(('{host}', {}))
bufs = [memoryview(b'a' * 100000), memoryview(b'b' * 100000)]
while bufs:
    n = os.writev(s.fileno(), bufs)
    while n:
        k = min(n, len(bufs[0])); bufs[0] = bufs[0][k:]; n -= k
        if not len(bufs[0]): bufs.pop(0)
s.shutdown(socket.SHUT_WR)
print(b''.join(iter(lambda: s.recv(100), b'')).decode())",
        sink.local_addr().unwrap().port()
    );
    let sinking = thread::spawn(move || {
        let (mut conn, _) = sink.accept().unwrap();
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        let want = [vec![b'a'; 100000], vec![b'b'; 100000]].concat();
        write!(conn, "{} {}", got.len(), got == want).unwrap();
    });
    // A receive takes all that is there, beyond what crosses the VMM at
    // once: tokio takes a short read as the socket drained, and waits for
    // an edge that never comes (uv's downloads timed out). The select on a
    // connection that stays silent lets real time pass, for the bytes to
    // come.
    let blast = TcpListener::bind((host, 0)).unwrap();
    let big_recv = format!(
        "import select, socket
s = socket.create_connection(('{host}', {}))
quiet = socket.create_connection(('{host}', {}))
select.select([quiet], [], [], 0.5)
print(len(s.recv(1 << 20)) > 65536)",
        blast.local_addr().unwrap().port(),
        silent.local_addr().unwrap().port()
    );
    let blasting = thread::spawn(move || {
        let (mut conn, _) = blast.accept().unwrap();
        let _ = conn.write_all(&vec![b'c'; 1 << 20]);
    });
    // Read dry, a socket's next bytes are a new edge for EPOLLET, even when
    // they come before the next epoll_wait (here during a loop that makes
    // no syscall): Linux reports them, and tokio waits for that.
    let echo = TcpListener::bind((host, 0)).unwrap();
    let edge = format!(
        "import select, socket
s = socket.create_connection(('{host}', {}))
s.setblocking(False)
ep = select.epoll()
ep.register(s, select.EPOLLIN | select.EPOLLET)
s.send(b'a')
print(ep.poll(5) == [(s.fileno(), select.EPOLLIN)], s.recv(10))
try: s.recv(10)
except BlockingIOError: pass
s.send(b'b')
sum(range(3000000))
print(ep.poll(5) == [(s.fileno(), select.EPOLLIN)], s.recv(10))",
        echo.local_addr().unwrap().port()
    );
    let echoing = thread::spawn(move || {
        let (mut conn, _) = echo.accept().unwrap();
        let mut buf = [0; 16];
        while let Ok(n @ 1..) = conn.read(&mut buf) {
            conn.write_all(&buf[..n]).unwrap();
        }
    });
    // Not read dry, too: each arrival is an edge on Linux, though the
    // socket stayed readable: one that came before the epoll_wait (the
    // server rings `bell` after it), though a select took it first, so
    // that a wait of 0 sees it; one during the wait, which it ends (not
    // its timeout); and one another poll took while a thread waited for
    // it, which wakes that thread. The server echoes 100 ms late.
    let late = TcpListener::bind((host, 0)).unwrap();
    let unread = format!(
        "import select, socket, threading, time
P = {}
s = socket.create_connection(('{host}', P))
bell = socket.create_connection(('{host}', P))
s.setblocking(False); bell.setblocking(False)
ep = select.epoll()
ep.register(s, select.EPOLLIN | select.EPOLLET)
def wait(n, timeout=5):
    t = time.monotonic()
    got = ep.poll(timeout) == [(s.fileno(), select.EPOLLIN)]
    print(got and time.monotonic() - t < 2, s.recv(n))
def rung():
    while True:
        try: return bell.recv(1)
        except BlockingIOError: pass
s.send(b'ab'); rung(); wait(1)
s.send(b'c'); rung(); select.select([s], [], [], 0); wait(1, 0)
s.send(b'd'); wait(10); rung()
s.send(b'ef'); rung(); wait(1)
t = threading.Thread(target=wait, args=(10,)); t.start(); time.sleep(0.01)
s.send(b'g'); rung(); select.select([s], [], [], 0); t.join()",
        late.local_addr().unwrap().port()
    );
    let lagging = thread::spawn(move || {
        let (mut conn, _) = late.accept().unwrap();
        let (mut bell, _) = late.accept().unwrap();
        let mut buf = [0; 16];
        while let Ok(n @ 1..) = conn.read(&mut buf) {
            thread::sleep(Duration::from_millis(100));
            conn.write_all(&buf[..n]).unwrap();
            bell.write_all(b"!").unwrap();
        }
    });
    // A writer that filled its socket hears of room as an edge, though its
    // last epoll_wait saw it writable too (mio registers every socket
    // EPOLLOUT|EPOLLET): the room comes during the select.
    let drain = TcpListener::bind((host, 0)).unwrap();
    let room = format!(
        "import select, socket
s = socket.create_connection(('{host}', {}))
quiet = socket.create_connection(('{host}', {}))
s.setblocking(False)
ep = select.epoll()
ep.register(s, select.EPOLLOUT | select.EPOLLET)
ep.poll(5)
try:
    while True: s.send(b'r' * 65536)
except BlockingIOError: pass
select.select([quiet], [], [], 0.5)
print(ep.poll(5) == [(s.fileno(), select.EPOLLOUT)])",
        drain.local_addr().unwrap().port(),
        silent.local_addr().unwrap().port()
    );
    let draining = thread::spawn(move || {
        let (mut conn, _) = drain.accept().unwrap();
        thread::sleep(Duration::from_millis(100));
        std::io::copy(&mut conn, &mut std::io::sink()).unwrap();
    });
    // An EPOLLET entry on a socket hung up both ways, reported, waits for
    // its next edge: the hangup doesn't end the wait, which the other
    // socket's bytes end, 100 ms later. That next poll has `r`, and may
    // have `s` again: Linux re-arms an EPOLLET entry at the TCP state
    // change after both FINs (the ACK of `s`'s own), a wakeup with no new
    // readiness bit, so natively `s` came again in 795 of 1,000 runs
    // (the host socket's edge reaches the guest so too). That
    // re-arm may come before `r`'s byte, and a poll returns with what is
    // ready, so it polls until `r` comes, within 2 s.
    let hup = TcpListener::bind((host, 0)).unwrap();
    let hung_up = format!(
        "import select, socket, time
P = {}
s = socket.create_connection(('{host}', P))
r = socket.create_connection(('{host}', P))
s.shutdown(socket.SHUT_WR)
ep = select.epoll()
ep.register(s, select.EPOLLIN | select.EPOLLET)
ep.register(r, select.EPOLLIN)
print([fd for fd, _ in ep.poll(5)] == [s.fileno()])
r.send(b'x'); t = time.monotonic(); got = False
while not got and time.monotonic() - t < 2:
    got = r.fileno() in [fd for fd, _ in ep.poll(2)]
print(got, time.monotonic() - t < 2)",
        hup.local_addr().unwrap().port()
    );
    let hanging_up = thread::spawn(move || {
        drop(hup.accept().unwrap());
        let (mut conn, _) = hup.accept().unwrap();
        let mut buf = [0; 1];
        conn.read_exact(&mut buf).unwrap();
        thread::sleep(Duration::from_millis(100));
        conn.write_all(&buf).unwrap();
        conn
    });
    // A peek leaves the bytes for the next receive: wget reads a
    // response's head so, and lost the status line when it was taken. A
    // connected stream doesn't connect again: EISCONN.
    let hello = TcpListener::bind((host, 0)).unwrap();
    let peek = format!(
        "import errno, socket
P = {}
s = socket.create_connection(('{host}', P))
print(s.recv(5, socket.MSG_PEEK), s.recv(5))
try: s.connect(('{host}', P))
except OSError as e: print(errno.errorcode[e.errno])",
        hello.local_addr().unwrap().port()
    );
    let greeting = thread::spawn(move || {
        let (mut conn, _) = hello.accept().unwrap();
        conn.write_all(b"hello").unwrap();
    });
    // A peer that doesn't read: sends stop once the host socket's buffers
    // are full, and go on once it reads.
    let slow = TcpListener::bind((host, 0)).unwrap();
    let window = format!(
        "import socket
s = socket.create_connection(('{host}', {}))
s.setblocking(False)
sent = 0
try:
    while sent < 64 << 20: sent += s.send(b'w' * 65536)
except BlockingIOError: print('full')
s.setblocking(True)
s.sendall(b'w' * (2 << 20)); sent += 2 << 20
s.shutdown(socket.SHUT_WR)
print(int(s.recv(20)) == sent)",
        slow.local_addr().unwrap().port()
    );
    let slowing = thread::spawn(move || {
        let (mut conn, _) = slow.accept().unwrap();
        thread::sleep(Duration::from_millis(500));
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        assert!(got.iter().all(|&b| b == b'w'));
        write!(conn, "{}", got.len()).unwrap();
    });
    // A read with a timeout on a host socket while another thread spins on
    // sched_yield: the bytes the host sends 300 ms later come, as they do
    // on Linux, where the yield had let the read's 5 s pass at once (a
    // resolver's lookup timed out so beside uv's idle threads).
    let late = TcpListener::bind((host, 0)).unwrap();
    let yielding = format!(
        "import os, socket, threading
s = socket.create_connection(('{host}', {}))
done = False
def spin():
    while not done: os.sched_yield()
t = threading.Thread(target=spin); t.start()
s.settimeout(5)
try: print(s.recv(10))
except TimeoutError: print('timed out')
done = True; t.join()",
        late.local_addr().unwrap().port()
    );
    let lating = thread::spawn(move || {
        let (mut conn, _) = late.accept().unwrap();
        thread::sleep(Duration::from_millis(300));
        conn.write_all(b"late").unwrap();
    });
    // A refused non-blocking connect: poll says it is done, SO_ERROR says
    // how, once, and then it is not connected; a blocking one is refused.
    let (_held, closed) = picobox_tests::refusing_port();
    let refused = format!(
        "import socket, select, errno
s = socket.socket(); s.setblocking(False)
print(errno.errorcode[s.connect_ex(('{host}', {closed}))])
print(select.select([], [s], [], 5)[1] == [s])
print(errno.errorcode[s.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)])
print(s.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR))
try: socket.create_connection(('{host}', {closed}))
except ConnectionRefusedError: print('refused')"
    );
    // A connection reset after bytes: the error once, then the end, and
    // sends EPIPE, as Linux gives them.
    let rude = TcpListener::bind((host, 0)).unwrap();
    let reset = format!(
        "import socket, select
s = socket.create_connection(('{host}', {}))
try:
    while select.select([s], [], [], 5)[0] and s.recv(10): pass
except ConnectionResetError: print('reset')
print(s.recv(10))
try: s.send(b'x')
except BrokenPipeError: print('EPIPE')",
        rude.local_addr().unwrap().port()
    );
    let resetting = thread::spawn(move || {
        let (mut conn, _) = rude.accept().unwrap();
        conn.write_all(b"hi").unwrap();
        thread::sleep(Duration::from_millis(100));
        close_with_reset(conn);
    });
    // A reset just after 64 KiB less the heads: the read gets them all and
    // meets the reset, which the next call finds, a send too (ECONNRESET,
    // as Linux keeps it), not lost to the read. (As many as one RECV brings
    // when it was 64 KiB; `MAX_RECV`'s 262,076 can't be: a reset drops what
    // the host's receive buffer, 128,000 bytes here, didn't hold: a known loss.)
    let abrupt = TcpListener::bind((host, 0)).unwrap();
    let after_bytes = format!(
        "import select, socket
s = socket.create_connection(('{host}', {}))
quiet = socket.create_connection(('{host}', {}))
select.select([quiet], [], [], 0.5)
print(len(s.recv(1 << 20)))
try: s.send(b'x')
except ConnectionResetError: print('reset')",
        abrupt.local_addr().unwrap().port(),
        silent.local_addr().unwrap().port()
    );
    let aborting = thread::spawn(move || {
        let (mut conn, _) = abrupt.accept().unwrap();
        conn.write_all(&vec![b'r'; 65536 - 16 - 28]).unwrap();
        close_with_reset(conn);
    });
    // A close with bytes queued for a peer that stopped reading returns at
    // once, as Linux's: the VMM sends them on in the background, and the
    // VM goes on (the next connect's wait brings the host's time).
    let deaf = TcpListener::bind((host, 0)).unwrap();
    let close = format!(
        "import socket, time
s = socket.create_connection(('{host}', {}))
s.setblocking(False)
try:
    while True: s.send(b'z' * 65536)
except BlockingIOError: pass
before = time.time()
s.close()
socket.create_connection(('{host}', {})).close()
print(time.time() - before < 5)",
        deaf.local_addr().unwrap().port(),
        silent.local_addr().unwrap().port()
    );
    let deafening = thread::spawn(move || deaf.accept().unwrap().0);
    let runs = [
        ("python", vec!["python3", "-c", &close], "True\n"),
        ("python", vec!["python3", "-c", &window], "full\nTrue\n"),
        ("python", vec!["python3", "-c", &yielding], "b'late'\n"),
        (
            "python",
            vec!["python3", "-c", &refused],
            "EINPROGRESS\nTrue\nECONNREFUSED\n0\nrefused\n",
        ),
        ("python", vec!["python3", "-c", &reset], "reset\nb''\nEPIPE\n"),
        ("python", vec!["python3", "-c", &after_bytes], "65492\nreset\n"),
        ("busybox", vec!["wget", "-qO-", &url], "hello\n"),
        ("python", vec!["python3", "-c", &edge], "True b'a'\nTrue b'b'\n"),
        (
            "python",
            vec!["python3", "-c", &unread],
            "True b'a'\nTrue b'b'\nTrue b'cd'\nTrue b'e'\nTrue b'fg'\n",
        ),
        ("python", vec!["python3", "-c", &room], "True\n"),
        ("python", vec!["python3", "-c", &hung_up], "True\nTrue True\n"),
        ("python", vec!["python3", "-c", &peek], "b'hello' b'hello'\nEISCONN\n"),
        ("python", vec!["python3", "-c", &big_recv], "True\n"),
        ("python", vec!["python3", "-c", &writev], "200000 true\n"),
        ("python", vec!["python3", "-c", &urllib], "hello\n"),
        ("python", vec!["python3", "-c", &clock], "True\n"),
        ("python", vec!["python3", "-c", &urllib_timeout], "hello\n"),
        ("python", vec!["python3", "-c", &spin], "spun\n"),
        (
            "python",
            vec!["python3", "-c", &connect_timeout],
            "EINPROGRESS\nENOTCONN\nTrue\nEALREADY\ntimed out\n",
        ),
    ];
    let serving = thread::spawn(move || {
        for _ in 0..4 {
            let (mut conn, _) = server.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let n = conn.read(&mut buf).unwrap();
                request.extend(&buf[..n]);
            }
            thread::sleep(Duration::from_millis(50));
            conn.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 6\r\n\r\nhello\n").unwrap();
        }
    });
    let journals = record_all(runs);
    serving.join().unwrap(); // the servers are gone
    sinking.join().unwrap();
    blasting.join().unwrap();
    echoing.join().unwrap();
    lagging.join().unwrap();
    draining.join().unwrap();
    drop(hanging_up.join().unwrap());
    greeting.join().unwrap();
    slowing.join().unwrap();
    lating.join().unwrap();
    drop(deafening.join().unwrap());
    resetting.join().unwrap();
    aborting.join().unwrap();
    replay_all(&journals);
}

/// A lookup with glibc of the name in argv[1], both families: glibc sorts
/// them, through a connected socket's name.
const GETADDRINFO: &str = "import socket, sys
print(sorted({a[4][0] for a in socket.getaddrinfo(sys.argv[1], 80)}))";

/// nslookup's answers, sorted (the server's own line has a tab).
const ANSWERS: &str = "grep '^Address: ' | sort";

/// The internet's servers: DNS upstream, through the resolvers our layer
/// names (Google's), with glibc and musl, and `pip install` from PyPI over
/// HTTPS; recorded, and replayed offline.
#[test]
#[ignore = "the internet"]
fn the_internet() {
    let nslookup = format!("nslookup one.one.one.one | {ANSWERS}");
    let pip = "pip install -q --no-cache-dir --disable-pip-version-check \
               --root-user-action=ignore six==1.17.0 && \
               python3 -c 'import six; print(six.__version__)'";
    let cloudflare = "['1.0.0.1', '1.1.1.1', '2606:4700:4700::1001', '2606:4700:4700::1111']\n";
    let answers = "Address: 1.0.0.1\nAddress: 1.1.1.1\n\
                   Address: 2606:4700:4700::1001\nAddress: 2606:4700:4700::1111\n";
    replay_all(&record_all([
        ("python", vec!["python3", "-c", GETADDRINFO, "one.one.one.one"], cloudflare),
        ("busybox", vec!["sh", "-c", &nslookup], answers),
        ("python", vec!["sh", "-c", pip], "1.17.0\n"),
    ]));
}

/// Each run (its image's name, command, and output) recorded, all at once:
/// each waits on the network. Each one's reference, journal, and outcome.
fn record_all<const N: usize>(
    runs: [(&str, Vec<&str>, &str); N],
) -> Vec<(String, Vec<u8>, Outcome)> {
    thread::scope(|s| {
        let runs: Vec<_> = (runs.into_iter())
            .map(|(name, cmd, output)| {
                s.spawn(move || {
                    let want = Outcome { output: output.into(), exit: Exit::Code(0) };
                    let reference = reference(name);
                    image(&reference); // pulled first
                    let config = picobox_tests::config(&reference);
                    let run = config.run(cmd.iter().map(|s| s.to_string()).collect());
                    let header = Header { image: reference, run };
                    let ((got, log), journal) =
                        record(image(&header.image), &header, Captured::default(), true);
                    assert_eq!(got, want, "{log}");
                    (header.image, journal, want)
                })
            })
            .collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    })
}

/// Each journal replayed: the same outcome, offline.
fn replay_all(journals: &[(String, Vec<u8>, Outcome)]) {
    thread::scope(|s| {
        for (reference, journal, want) in journals {
            s.spawn(move || {
                let (got, log) = replay(image(reference), journal, true);
                assert_eq!(&got, want, "{log}");
            });
        }
    });
}

/// Closes `conn` with an RST: a zero linger time makes the close one.
fn close_with_reset(conn: TcpStream) {
    let linger = libc::linger { l_onoff: 1, l_linger: 0 };
    let len = size_of::<libc::linger>() as libc::socklen_t;
    let (level, name, value) = (libc::SOL_SOCKET, libc::SO_LINGER, (&raw const linger).cast());
    assert_eq!(unsafe { libc::setsockopt(conn.as_raw_fd(), level, name, value, len) }, 0);
    drop(conn);
}

/// A connection to the guest's listener on `port`, once it listens on
/// the host's `LISTEN_AT` (refused till then; never, test.sh's timeout).
fn connect_to_guest(port: u16) -> TcpStream {
    loop {
        match TcpStream::connect((LISTEN_AT, port)) {
            Ok(conn) => return conn,
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// An HTTP/1.0 GET of `/` on `conn` (sent first) and its status line.
fn status(mut conn: TcpStream) -> String {
    let mut response = String::new();
    conn.read_to_string(&mut response).unwrap();
    response.lines().next().unwrap_or_default().to_string()
}

/// A guest's TCP listener is one on the host too, at its environment's address
/// (the tests' `LISTEN_AT`): Python's http.server in the guest answers curl on the host, and two
/// clients at once (the second answered while the first's request is yet
/// to come). Recorded with its incoming connections, and replayed the
/// same (`vm`).
#[test]
fn a_guest_server_is_reached_from_the_host() {
    let port = free_port();
    let server = format!(
        "import http.server
class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args): pass
http.server.ThreadingHTTPServer.daemon_threads = False
s = http.server.ThreadingHTTPServer(('', {port}), Quiet)
s.timeout = 30
for _ in range(3): s.handle_request()
s.server_close()
print('served')"
    );
    let clients = thread::spawn(move || {
        drop(connect_to_guest(port)); // listening: a connection with no request
        let (first, mut second) = (connect_to_guest(port), connect_to_guest(port));
        second.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
        let second = status(second);
        let mut first = first;
        first.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
        (status(first), second)
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &server]);
    let (first, second) = clients.join().unwrap();
    assert_eq!((first.as_str(), second.as_str()), ("HTTP/1.0 200 OK", "HTTP/1.0 200 OK"));
    assert_eq!(got, Outcome { output: "served\n".into(), exit: Exit::Code(0) });
}

/// The same, fetched by curl on the host from `python -m http.server`
/// (an IPv6 listener taking IPv4 too, as its own dual-stack server is),
/// until the server logs curl's request.
#[test]
fn curl_on_the_host_fetches_from_python_m_http_server() {
    let port = free_port();
    let server = format!(
        "import subprocess
p = subprocess.Popen(['python3', '-m', 'http.server', '{port}'], stderr=subprocess.PIPE, text=True)
for line in p.stderr:
    if 'GET /etc/passwd' in line: break
p.kill()
print('served')"
    );
    let curl = thread::spawn(move || {
        drop(connect_to_guest(port));
        let url = format!("http://{LISTEN_AT}:{port}/etc/passwd");
        let args = [
            "--noproxy",
            "*",
            "--max-time",
            "20",
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            &url,
        ];
        let out = std::process::Command::new("curl").args(args).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &server]);
    assert_eq!(curl.join().unwrap(), "200");
    assert_eq!(got, Outcome { output: "served\n".into(), exit: Exit::Code(0) });
}

/// A guest client's connect to the guest's own listener stays inside,
/// whether or not the listener is the host's too; and a port the host
/// has taken leaves the guest's listen working inside, the host's
/// listener getting nothing, logged as missing.
#[test]
fn a_guest_listen_on_a_port_the_host_has_stays_inside() {
    let inside = |port: u16| {
        format!(
            "import socket
l = socket.create_server(('', {port}))
c = socket.create_connection(('127.0.0.1', {port}))
a, _ = l.accept()
c.sendall(b'inside')
print(a.recv(6).decode())"
        )
    };
    let env = [&format!("PATH={}", picobox_host::oci::DEFAULT_PATH)[..]];
    let want = Outcome { output: "inside\n".into(), exit: Exit::Code(0) };
    let python = image(&reference("python"));
    let free = inside(free_port());
    let (got, log) = picobox_tests::vm_console(python, &["python3", "-c", &free], &env, "/", None);
    assert_eq!(got, want, "{log}");
    let taken = TcpListener::bind((LISTEN_AT, 0)).unwrap();
    let script = inside(taken.local_addr().unwrap().port());
    let (got, log) =
        picobox_tests::vm_console(python, &["python3", "-c", &script], &env, "/", None);
    assert_eq!(got, want, "{log}");
    taken.set_nonblocking(true).unwrap();
    assert!(taken.accept().is_err(), "the guest's connect reached the host's listener");
    let missing = picobox_tests::missing(&log);
    assert!(missing.iter().any(|m| m.contains("listen")), "{missing:?}");
}

/// Closing a guest's listener closes the host's: once the guest closed
/// it (an accepted connection still open), the host binds its port,
/// within a second: it failed now and then beside the file's other cases
/// (the holder of the port never caught; the VMM's sockets are
/// close-on-exec and no case here forks the test process).
#[test]
fn closing_a_guest_listener_releases_the_host_port() {
    let port = free_port();
    let server = format!(
        "import socket
l = socket.create_server(('', {port}))
l.settimeout(30)
a, _ = l.accept()
l.close()
a.sendall(b'closed\\n')
print(a.recv(10).decode())"
    );
    let host = thread::spawn(move || {
        let mut conn = connect_to_guest(port);
        let mut closed = [0; 7];
        conn.read_exact(&mut closed).unwrap();
        let bound = (0..100).any(|_| {
            let bound = TcpListener::bind((LISTEN_AT, port)).is_ok();
            if !bound {
                thread::sleep(Duration::from_millis(10));
            }
            bound
        });
        conn.write_all(if bound { b"bound" } else { b"in use" }).unwrap();
    });
    let got = vm(image(&reference("python")), &["python3", "-c", &server]);
    host.join().unwrap();
    assert_eq!(got, Outcome { output: "bound\n".into(), exit: Exit::Code(0) });
}

/// An accept with no fd left for the connection (EMFILE) drops that one
/// connection, logged as missing (Linux's leaves it queued), so a poll of
/// the listener after it isn't readable again at once (a server's loop
/// would spin), and the next connection, with an fd free, is accepted
/// (made once the guest says so, on a connection to the host's `go`).
#[test]
fn an_accept_with_no_fd_left_drops_that_connection() {
    let host = host_address();
    let port = free_port();
    let go = TcpListener::bind((host, 0)).unwrap();
    let go_port = go.local_addr().unwrap().port();
    let server = format!(
        "import os, select, socket
l = socket.create_server(('', {port}))
fds = []
try:
    while True: fds.append(os.dup(0))
except OSError: pass
select.select([l], [], [], 30)
try: l.accept()
except OSError as e: print(e.strerror)
print(select.select([l], [], [], 0)[0] == [])
os.close(fds.pop())
socket.create_connection(('{host}', {go_port}))
select.select([l], [], [], 30)
a, _ = l.accept()
a.sendall(b'accepted')"
    );
    let clients = thread::spawn(move || {
        let mut first = connect_to_guest(port);
        let mut dropped = Vec::new();
        first.read_to_end(&mut dropped).unwrap(); // closed by the guest
        drop(go.accept().unwrap());
        let mut second = connect_to_guest(port);
        let mut accepted = String::new();
        second.read_to_string(&mut accepted).unwrap();
        accepted
    });
    let env = [&format!("PATH={}", picobox_host::oci::DEFAULT_PATH)[..]];
    let python = image(&reference("python"));
    let (got, log) =
        picobox_tests::vm_console(python, &["python3", "-c", &server], &env, "/", None);
    assert_eq!(clients.join().unwrap(), "accepted");
    let want = "Too many open files\nTrue\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) }, "{log}");
    let missing = picobox_tests::missing(&log);
    assert!(missing.iter().any(|m| m.contains("no fd")), "{missing:?}");
}

/// An accept with no host channel left for the connection (every one a
/// datagram socket's that sent, to the host: the 8,189th send
/// EADDRNOTAVAIL) drops it as when no fd is left, logged, ENFILE (Linux's
/// for a system out of files; never EADDRNOTAVAIL), so the listener isn't
/// readable again at once; with a channel free, the next connection is accepted.
#[test]
fn an_accept_with_no_channel_left_drops_that_connection() {
    let host = host_address();
    let port = free_port();
    let go = TcpListener::bind((host, 0)).unwrap();
    let go_port = go.local_addr().unwrap().port();
    let server = format!(
        "import resource, select, socket
resource.setrlimit(resource.RLIMIT_NOFILE, (10000, 10000))
l = socket.create_server(('', {port}))
held = []
try:
    while True:
        held.append(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
        held[-1].sendto(b'', ('{host}', 9))
except OSError as e: print(e.strerror)
select.select([l], [], [], 30)
try: l.accept()
except OSError as e: print(e.strerror)
print(select.select([l], [], [], 0)[0] == [])
held.pop(0).close()
socket.create_connection(('{host}', {go_port})).close()
select.select([l], [], [], 30)
a, _ = l.accept()
a.sendall(b'accepted')"
    );
    let clients = thread::spawn(move || {
        let mut first = connect_to_guest(port);
        let mut dropped = Vec::new();
        first.read_to_end(&mut dropped).unwrap(); // closed by the guest
        drop(go.accept().unwrap());
        let mut second = connect_to_guest(port);
        let mut accepted = String::new();
        second.read_to_string(&mut accepted).unwrap();
        accepted
    });
    let env = [&format!("PATH={}", picobox_host::oci::DEFAULT_PATH)[..]];
    let python = image(&reference("python"));
    let (got, log) =
        picobox_tests::vm_console(python, &["python3", "-c", &server], &env, "/", None);
    assert_eq!(clients.join().unwrap(), "accepted");
    let want = "Cannot assign requested address\nToo many open files in system\nTrue\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) }, "{log}");
    let missing = picobox_tests::missing(&log);
    assert!(missing.iter().any(|m| m.contains("host channels at once")), "{missing:?}");
}

/// Past 64 host listeners in a VM (the VMM's cap) a guest's listen fails
/// with EMFILE, as when out of fds, rather than taking host ports without
/// end; closing them makes room. (Some of the guest's ports may be taken
/// on the host's loopback, those listens the guest's alone: so 64 or
/// more before the EMFILE.)
#[test]
fn a_guest_listens_on_at_most_64_host_ports() {
    let script = "import socket
held = []
try:
    while len(held) < 200: held.append(socket.create_server(('', 0)))
except OSError as e: print(e.strerror, 64 <= len(held) < 200)
for l in held: l.close()
socket.create_server(('', 0))
print('room')";
    let got = vm(image(&reference("python")), &["python3", "-c", script]);
    let want = "Too many open files True\nroom\n";
    assert_eq!(got, Outcome { output: want.into(), exit: Exit::Code(0) });
}
