//! The network, at the socket level: the guest's dialed channels are host
//! sockets here, which we use on its behalf (the calls: see kernook-abi).
//! The host's TCP/IP does the protocol, and the host socket's buffers hold
//! what is sent and what came; the guest keeps the sockets' state as
//! programs see it. The kernel is ours and makes its calls right; the
//! sockaddrs it gives go to the host's calls as they are (a datagram's
//! sendto's as its program gave it, which the host's Linux checks as the
//! program's own would), only DIAL's family ours to check: an internet
//! socket; where they go is the host network's to say, as for a
//! container.

use kernook_abi::*;
use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;

/// A guest's host sockets, by the channel the guest dialed, each with an
/// epoll of it alone, edge-triggered: readable once something came since
/// a WAIT last answered EDGE for it (a poll, level-triggered, can't see
/// more bytes come to a socket readable already), and whether it is a
/// datagram socket, whose RECVs bring the sender. They reach wherever the
/// host's do.
#[derive(Default)]
pub struct Net {
    channels: BTreeMap<u32, (OwnedFd, OwnedFd, bool)>,
}

/// A syscall's return value, or its error as an answer's result.
fn os(ret: i32) -> Result<i32, i64> {
    if ret < 0 { Err(check(ret as isize)) } else { Ok(ret) }
}

/// A syscall's return value as an answer's result: a count, or -errno.
fn check(ret: isize) -> i64 {
    if ret < 0 { -io::Error::last_os_error().raw_os_error().unwrap() as i64 } else { ret as i64 }
}

/// Connect `fd` to the sockaddr `at`, or ask again how its connect goes:
/// Linux's answer, as the program's own repeated connect would get it.
fn connect(fd: i32, at: &[u8]) -> i64 {
    check(unsafe { libc::connect(fd, at.as_ptr().cast(), at.len() as libc::socklen_t) } as _)
}

/// Linux's TCP state of a socket closed (include/net/tcp_states.h).
const TCP_CLOSE: u8 = 7;

/// How `fd`'s connect goes, asked again: the repeated connect's answer,
/// but for a connection reset since the peer acknowledged its SYN
/// (TCP_INFO: closed, and bytes acked; a refused one has none), which is
/// done, its bytes and the reset left for the reads, as a program asking
/// when it was done would have found it; a connect() again disconnects a
/// reset socket, dropping what came.
fn connect_again(fd: i32, at: &[u8]) -> i64 {
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
    let (level, name, out) = (libc::IPPROTO_TCP, libc::TCP_INFO, (&raw mut info).cast());
    let got = unsafe { libc::getsockopt(fd, level, name, out, &mut len) };
    let reset = got == 0 && info.tcpi_state == TCP_CLOSE && info.tcpi_bytes_acked > 0;
    if reset { 0 } else { connect(fd, at) }
}

/// Whether `request` is one the kernel makes, in all the VMM reads of it:
/// an op it knows, a SEND's sockaddr within its data, a RECV's most
/// within the answer, a WAIT's timeout, and a DIAL's family an internet
/// one (the VMM is the boundary: it makes only internet sockets; the
/// kernel checks a program's address first). The kernel is ours, but a
/// program may have taken it over: any other request ends the VM, with
/// an error, before any of it is used (fuzz/ holds the calls to that).
/// `Guest::hypercall` checks each request before any `Host` sees it (a
/// journal's replay answers without `Host::call`'s default, which checks
/// again for its other callers), and takes only a length a head long or
/// more (`request_len`), so `request` has its head. A DIAL_AGAIN's sockaddr
/// goes unchecked: only to connect(2), on a socket `dial` made, an
/// internet one, which the host's Linux checks it for.
pub(crate) fn well_made(request: &[u8]) -> io::Result<()> {
    let Request { op, channel, arg, flags } = read_head(request);
    let data = &request[REQUEST_HEAD..];
    let family = data.first_chunk().map(|f| u16::from_le_bytes(*f) as i32);
    let internet = matches!(family, Some(libc::AF_INET | libc::AF_INET6));
    let made = match op {
        DIAL => flags == DIAL_AGAIN || internet,
        SEND => arg as usize <= data.len(),
        RECV => arg as usize <= MAX_RECV,
        WAIT => data.len() >= size_of::<u64>(),
        HANGUP => true,
        _ => false,
    };
    if made {
        return Ok(());
    }
    let len = data.len();
    let what = format!("op {op}, channel {channel}, arg {arg}, flags {flags}, {len} bytes");
    Err(io::Error::other(format!("a request the kernel never makes: {what}")))
}

impl Net {
    /// On `channel`, a TCP connection to the sockaddr `at`, going on in
    /// the background, or a UDP socket of `at`'s family, whose sends name
    /// where to (the host binds it at its first); and its edges' epoll.
    fn dial(&mut self, channel: u32, kind: u32, at: &[u8]) -> Result<(), i64> {
        let family = u16::from_le_bytes(*at.first_chunk().unwrap()) as i32; // `well_made`
        let datagram = kind == DIAL_DATAGRAM;
        let ty = if datagram { libc::SOCK_DGRAM } else { libc::SOCK_STREAM };
        let fd =
            os(unsafe { libc::socket(family, ty | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) })?;
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        let e = if datagram { 0 } else { connect(fd, at) };
        if e != 0 && e != -libc::EINPROGRESS as i64 {
            return Err(e);
        }
        let epoll = os(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
        let edges = unsafe { OwnedFd::from_raw_fd(epoll) };
        let both = (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET) as u32;
        let mut event = libc::epoll_event { events: both, u64: 0 };
        os(unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, fd, &mut event) })?;
        self.channels.insert(channel, (socket, edges, datagram));
        Ok(())
    }

    /// Serve a DIAL, a SEND or RECV on a dialed channel, a WAIT, or a
    /// HANGUP, the answer in `answer`; returns its length. Answers that
    /// bring something from outside (a WAIT, a RECV that isn't -errno)
    /// carry the host's time, the rest 0.
    /// A WAIT polls `stdin` (`Host::input`) for STDIN.
    pub(crate) fn call(&mut self, request: &[u8], answer: &mut [u8], stdin: i32) -> usize {
        let Request { op, channel, arg, flags } = read_head(request);
        let data = &request[REQUEST_HEAD..];
        let out = &mut answer[ANSWER_HEAD..];
        let dialed = self.channels.get(&channel).map(|(s, _, dgram)| (s.as_raw_fd(), *dgram));
        let (result, extra) = match (op, dialed) {
            (DIAL, _) if flags != DIAL_AGAIN => {
                (self.dial(channel, flags, data).err().unwrap_or(0), 0)
            }
            (WAIT, _) => self.wait(data, out, stdin),
            (HANGUP, _) if flags == HANGUP_CLOSE => {
                self.channels.remove(&channel);
                (0, 0)
            }
            (_, None) => (-libc::ECONNRESET as i64, 0),
            (DIAL, Some((fd, _))) => (connect_again(fd, data), 0),
            (SEND, Some((fd, _))) => (send(fd, arg as usize, data), 0),
            (RECV, Some((fd, dgram))) => {
                recv(fd, dgram, arg as usize, flags as i32 & libc::MSG_PEEK, out)
            }
            (HANGUP, Some((fd, _))) => (check(unsafe { libc::shutdown(fd, flags as i32) } as _), 0),
            _ => unreachable!("network op {op}"),
        };
        let outside = op == WAIT || op == RECV && result >= 0;
        write_head(answer, Answer { result, time: if outside { crate::host_time() } else { 0 } });
        ANSWER_HEAD + extra
    }

    /// Wait until one of the channels listed has an event it awaits, or the
    /// timeout passes: the ns that passed, and each one's events.
    fn wait(&self, data: &[u8], out: &mut [u8], stdin: i32) -> (i64, usize) {
        let timeout: u64 = read_head(data);
        let listed = data[size_of::<u64>()..].as_chunks::<8>().0;
        // Two each: the socket, for the POLL* events awaited (EDGE, past
        // them, cut off), and its edges' epoll, for EDGE.
        let pollfd = |fd, events| libc::pollfd { fd, events, revents: 0 };
        let mut fds: Vec<[libc::pollfd; 2]> = (listed.iter())
            .map(|entry| {
                let [channel, events] = read_head::<[u32; 2]>(entry);
                // A channel gone is -1, which poll skips: answered below.
                let (socket, edges) = if channel == STDIN {
                    (stdin, -1) // no edges
                } else {
                    let fds = |(socket, edges, _): &(OwnedFd, OwnedFd, bool)| {
                        (socket.as_raw_fd(), edges.as_raw_fd())
                    };
                    self.channels.get(&channel).map_or((-1, -1), fds)
                };
                // Awaiting only an edge, its socket's hangup is no answer.
                let socket = if events as i16 == 0 { -1 } else { socket };
                let edge = if events & EDGE != 0 { libc::POLLIN } else { 0 };
                [pollfd(socket, events as i16), pollfd(edges, edge)]
            })
            .collect();
        // (A channel awaiting only an edge has a socket of -1 too.)
        let gone = |[socket, edges]: &[libc::pollfd; 2]| socket.fd < 0 && edges.fd < 0;
        let any_gone = fds.iter().any(gone);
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
        for (o, pair) in out.as_chunks_mut::<4>().0.iter_mut().zip(&fds) {
            let [socket, edges] = pair;
            // A channel gone (EDGE too), or with an error or a hangup, is
            // ready for what it awaits: for its reader or writer to find;
            // the error and hangup said too (a refused connect's poll is
            // POLLOUT|POLLERR|POLLHUP: Rust's connect_timeout looks for them).
            let (gone, edge) = (gone(pair), edges.revents != 0);
            let failed = gone || socket.revents & (libc::POLLERR | libc::POLLHUP) != 0;
            let revents = socket.revents | if failed { socket.events } else { 0 };
            // Gone says so (POLLNVAL, which no socket of ours gives: a
            // POLLHUP is passed on): the kernel takes its EDGE, the reset, once.
            let revents = revents | if gone { libc::POLLNVAL } else { 0 };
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
/// `to_len` bytes; a stream's none): what the socket takes now.
fn send(fd: i32, to_len: usize, data: &[u8]) -> i64 {
    let (to, bytes) = data.split_at(to_len);
    let (bytes, len, flags) = (bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL);
    check(unsafe {
        libc::sendto(fd, bytes, len, flags, to.as_ptr().cast(), to_len as libc::socklen_t)
    })
}

/// Up to `max` of what came (with MSG_PEEK in `flags`, left for the
/// next), and a datagram's sender before it, its sockaddr in
/// SOCKADDR_IN6_SIZE bytes: the result, and the answer's data length.
fn recv(fd: i32, datagram: bool, max: usize, flags: i32, out: &mut [u8]) -> (i64, usize) {
    let sender = if datagram { SOCKADDR_IN6_SIZE } else { 0 };
    let (from, buf) = out.split_at_mut(sender);
    let mut len = sender as libc::socklen_t;
    let (buf, from) = (buf[..max].as_mut_ptr().cast(), from.as_mut_ptr().cast());
    let n = check(unsafe { libc::recvfrom(fd, buf, max, flags, from, &mut len) });
    (n, if n < 0 { 0 } else { sender + n as usize })
}
