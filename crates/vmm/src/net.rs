//! The network, at the socket level: the guest's dialed channels are host
//! sockets here, which we use on its behalf (the calls: see kernook-abi).
//! The host's TCP/IP does the protocol, and the host socket's buffers hold
//! what is sent and what came; the guest keeps the sockets' state as
//! programs see it. The kernel is ours and makes its calls right; the
//! addresses its programs choose are checked (a sockaddr's family, at DIAL
//! and a datagram's SEND); where they go is the host network's to say, as
//! for a container.

use kernook_abi::*;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;

/// A guest's host sockets, by the channel the guest dialed, each with an
/// epoll of it alone, edge-triggered: readable once something came since
/// a WAIT last answered EDGE for it (a poll, level-triggered, can't see
/// more bytes come to a socket readable already). They reach wherever
/// the host's do. And stdin that a WAIT read (`Host::call`), until a RECV
/// takes it all (`None`: nothing read; empty: its end).
#[derive(Default)]
pub struct Net {
    channels: BTreeMap<u32, (Channel, OwnedFd)>,
    pub(crate) stdin: Option<Vec<u8>>,
}

enum Channel {
    Stream(TcpStream),
    Datagram(UdpSocket),
}

impl Channel {
    fn fd(&self) -> i32 {
        match self {
            Channel::Stream(s) => s.as_raw_fd(),
            Channel::Datagram(s) => s.as_raw_fd(),
        }
    }
}

/// A result as an answer's: a count, or -errno.
fn result(r: io::Result<usize>) -> i64 {
    match r {
        Ok(n) => n as i64,
        Err(e) => -(e.raw_os_error().unwrap_or(libc::EIO) as i64),
    }
}

/// A syscall's return value, or its error.
fn os(ret: i32) -> io::Result<i32> {
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(ret) }
}

/// A syscall's return value as an answer's result.
fn check(ret: i32) -> i64 {
    result(os(ret).map(|n| n as usize))
}

/// Connect `fd` to `at`, or ask again how its connect goes: Linux's
/// answer, as the program's own repeated connect would get it.
fn connect(fd: i32, at: SocketAddr) -> i64 {
    let (sa, len) = sockaddr(at);
    check(unsafe { libc::connect(fd, sa.as_ptr().cast(), len as libc::socklen_t) })
}

/// Linux's TCP state of a socket closed (include/net/tcp_states.h).
const TCP_CLOSE: u8 = 7;

/// How `fd`'s connect goes, asked again: the repeated connect's answer,
/// but for a connection reset since the peer acknowledged its SYN
/// (TCP_INFO: closed, and bytes acked; a refused one has none), which is
/// done, its bytes and the reset left for the reads, as a program asking
/// when it was done would have found it; a connect() again disconnects a
/// reset socket, dropping what came.
fn connect_again(fd: i32, at: SocketAddr) -> i64 {
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
    let (level, name, out) = (libc::IPPROTO_TCP, libc::TCP_INFO, (&raw mut info).cast());
    let got = unsafe { libc::getsockopt(fd, level, name, out, &mut len) };
    let reset = got == 0 && info.tcpi_state == TCP_CLOSE && info.tcpi_bytes_acked > 0;
    if reset { 0 } else { connect(fd, at) }
}

/// A TCP connection to `at`, going on in the background, or a UDP socket
/// of `at`'s family on any port, whose sends name where to; and its
/// edges' epoll.
fn dial(kind: u32, at: SocketAddr) -> io::Result<(Channel, OwnedFd)> {
    let socket = if kind == DIAL_STREAM {
        let family = if at.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
        let ty = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let fd = os(unsafe { libc::socket(family, ty, 0) })?;
        let socket = unsafe { TcpStream::from_raw_fd(fd) };
        match connect(fd, at) {
            e if e == 0 || e == -libc::EINPROGRESS as i64 => Channel::Stream(socket),
            e => return Err(io::Error::from_raw_os_error(-e as i32)),
        }
    } else {
        let any: SocketAddr = if at.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().unwrap();
        let socket = UdpSocket::bind(any)?;
        socket.set_nonblocking(true)?;
        Channel::Datagram(socket)
    };
    let epoll = os(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
    let edges = unsafe { OwnedFd::from_raw_fd(epoll) };
    let both = (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET) as u32;
    let mut event = libc::epoll_event { events: both, u64: 0 };
    os(unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, socket.fd(), &mut event) })?;
    Ok((socket, edges))
}

impl Net {
    /// Serve a DIAL, a SEND or RECV on a dialed channel, a WAIT, or a
    /// HANGUP, or a RECV of stdin (all a WAIT read, or -EAGAIN), the answer
    /// in `answer`; returns its length. Answers that bring something from
    /// outside (a WAIT, a RECV that isn't -errno) carry the host's time
    /// (stdin's came with its WAIT), the rest 0.
    pub(crate) fn call(&mut self, request: &[u8], answer: &mut [u8]) -> usize {
        let Request { op, channel, arg, flags } = read_head(request);
        let data = &request[REQUEST_HEAD..];
        let out = &mut answer[ANSWER_HEAD..];
        // The VMM is the boundary: whatever the guest asks, it dials only
        // internet addresses.
        let to = socket_addr(data);
        let (result, extra) = match (op, self.channels.get(&channel).map(|(ch, _)| ch)) {
            (DIAL, _) if to.is_none() => (-libc::EAFNOSUPPORT as i64, 0),
            (DIAL, _) if flags != DIAL_AGAIN => match dial(flags, to.unwrap()) {
                Ok(dialed) => {
                    self.channels.insert(channel, dialed);
                    (0, 0)
                }
                Err(e) => (result(Err(e)), 0),
            },
            (WAIT, _) => self.wait(data, out),
            (RECV, _) if channel == STDIN => match self.stdin.take() {
                Some(bytes) => {
                    out[..bytes.len()].copy_from_slice(&bytes);
                    (bytes.len() as i64, bytes.len())
                }
                None => (-libc::EAGAIN as i64, 0),
            },
            (HANGUP, _) if flags == HANGUP_CLOSE => {
                self.channels.remove(&channel);
                (0, 0)
            }
            (_, None) => (-libc::ECONNRESET as i64, 0),
            (DIAL, Some(ch)) => (connect_again(ch.fd(), to.unwrap()), 0),
            (SEND, Some(ch)) => (send(ch, arg as usize, data), 0),
            (RECV, Some(ch)) => recv(ch, arg as usize, flags as i32 & libc::MSG_PEEK != 0, out),
            (HANGUP, Some(ch)) => (check(unsafe { libc::shutdown(ch.fd(), flags as i32) }), 0),
            _ => unreachable!("network op {op}"),
        };
        let outside = op == WAIT || op == RECV && result >= 0 && channel != STDIN;
        write_head(answer, Answer { result, time: if outside { crate::host_time() } else { 0 } });
        ANSWER_HEAD + extra
    }

    /// Wait until one of the channels listed has an event it awaits, or the
    /// timeout passes: the ns that passed, and each one's events.
    fn wait(&self, data: &[u8], out: &mut [u8]) -> (i64, usize) {
        let timeout: u64 = read_head(data);
        let listed = data[size_of::<u64>()..].as_chunks::<8>().0;
        // Two each: the socket, for the POLL* events awaited (EDGE, past
        // them, cut off), and its edges' epoll, for EDGE.
        let pollfd = |fd, events| libc::pollfd { fd, events, revents: 0 };
        let mut fds: Vec<[libc::pollfd; 2]> = (listed.iter())
            .map(|entry| {
                let [channel, events] = read_head::<[u32; 2]>(entry);
                // A channel gone is -1, which poll skips: answered below.
                let (socket, edges) = (self.channels.get(&channel))
                    .map_or((-1, -1), |(ch, edges)| (ch.fd(), edges.as_raw_fd()));
                // Awaiting only an edge, its socket's hangup is no answer.
                let socket = if events as i16 == 0 { -1 } else { socket };
                let edge = if events & EDGE != 0 { libc::POLLIN } else { 0 };
                [pollfd(socket, events as i16), pollfd(edges, edge)]
            })
            .collect();
        let any_gone = fds.iter().any(|[_, edges]| edges.fd < 0);
        let ms = match timeout {
            _ if any_gone => 0,
            FOREVER => -1,
            _ => timeout.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
        };
        let start = Instant::now();
        let all = fds.as_flattened_mut();
        let n = unsafe { libc::poll(all.as_mut_ptr(), all.len() as libc::nfds_t, ms) };
        // Timed out: exactly the timeout passed, as far as the guest knows.
        let waited = match n {
            0 if !any_gone => timeout,
            _ => (start.elapsed().as_nanos() as u64).min(timeout),
        };
        for (o, [socket, edges]) in out.as_chunks_mut::<4>().0.iter_mut().zip(&fds) {
            // A channel gone (EDGE too), or with an error or a hangup, is
            // ready for what it awaits: for its reader or writer to find.
            let (gone, edge) = (edges.fd < 0, edges.revents != 0);
            let failed = gone || socket.revents & (libc::POLLERR | libc::POLLHUP) != 0;
            let revents = if failed { socket.events } else { socket.revents };
            if edge {
                // Taken: the epoll is readable again at the next edge.
                let mut event = libc::epoll_event { events: 0, u64: 0 };
                unsafe { libc::epoll_wait(edges.fd, &mut event, 1, 0) };
            }
            let edge = edge || gone && edges.events != 0;
            *o = (revents as u16 as u32 | if edge { EDGE } else { 0 }).to_le_bytes();
        }
        (waited.min(i64::MAX as u64) as i64, fds.len() * 4)
    }
}

/// Bytes to a stream's peer, or a datagram to the sockaddr before them (its
/// `to_len` bytes): what the socket takes now.
fn send(ch: &Channel, to_len: usize, data: &[u8]) -> i64 {
    let (to, bytes) = data.split_at(to_len);
    match ch {
        Channel::Stream(socket) => result((&*socket).write(bytes)),
        Channel::Datagram(socket) => match socket_addr(to) {
            Some(to) => result(socket.send_to(bytes, to)),
            None => -libc::EAFNOSUPPORT as i64,
        },
    }
}

/// Up to `max` of what came (with `peek`, left for the next), and a
/// datagram's sender before it: the result, and the answer's data length.
fn recv(ch: &Channel, max: usize, peek: bool, out: &mut [u8]) -> (i64, usize) {
    match ch {
        Channel::Stream(socket) => {
            let buf = &mut out[..max];
            let r = if peek { socket.peek(buf) } else { (&*socket).read(buf) };
            let n = *r.as_ref().unwrap_or(&0);
            (result(r), n)
        }
        Channel::Datagram(socket) => {
            let (from, buf) = out.split_at_mut(SOCKADDR_IN6_SIZE);
            let buf = &mut buf[..max];
            match if peek { socket.peek_from(buf) } else { socket.recv_from(buf) } {
                Ok((n, at)) => {
                    from.copy_from_slice(&sockaddr(at).0);
                    (n as i64, SOCKADDR_IN6_SIZE + n)
                }
                Err(e) => (result(Err(e)), 0),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// `net`'s answer to a call: its result and its data.
    fn call(net: &mut Net, head: Request, data: &[u8]) -> (i64, Vec<u8>) {
        let mut request = vec![0; REQUEST_HEAD];
        write_head(&mut request, head);
        request.extend(data);
        let mut answer = vec![0; HYPERCALL_BUF_SIZE];
        let n = net.call(&request, &mut answer);
        (read_head::<Answer>(&answer).result, answer[ANSWER_HEAD..n].to_vec())
    }

    /// A connection the peer accepted, wrote to, and reset before the guest
    /// asked again how its connect went is connected: its bytes are read,
    /// then the reset. A connect() again had answered ECONNRESET and
    /// disconnected the socket, dropping them (network.rs's after_bytes,
    /// exit 1 and no output under load: the reset came before the ask).
    #[test]
    fn a_reset_before_the_connect_is_asked_again_keeps_the_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (at, len) = sockaddr(listener.local_addr().unwrap());
        let ch = FIRST_DIALED;
        let mut net = Net::default();
        let dial = |flags| Request { op: DIAL, channel: ch, arg: 0, flags };
        let first = call(&mut net, dial(DIAL_STREAM), &at[..len]).0;
        assert!(first == 0 || first == -libc::EINPROGRESS as i64, "{first}");
        let (mut conn, _) = listener.accept().unwrap();
        conn.write_all(b"bytes").unwrap();
        let linger = libc::linger { l_onoff: 1, l_linger: 0 };
        let size = size_of::<libc::linger>() as libc::socklen_t;
        let (level, name) = (libc::SOL_SOCKET, libc::SO_LINGER);
        let set = unsafe {
            libc::setsockopt(conn.as_raw_fd(), level, name, (&raw const linger).cast(), size)
        };
        assert_eq!(set, 0);
        drop(conn);
        // The reset in: the host socket hung up.
        let mut hung = libc::pollfd { fd: net.channels[&ch].0.fd(), events: 0, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut hung, 1, 10_000) }, 1);
        assert_eq!(call(&mut net, dial(DIAL_AGAIN), &at[..len]).0, 0, "connected");
        let recv = || Request { op: RECV, channel: ch, arg: 64, flags: 0 };
        assert_eq!(call(&mut net, recv(), &[]), (5, b"bytes".to_vec()));
        assert_eq!(call(&mut net, recv(), &[]).0, -libc::ECONNRESET as i64);
    }
}
