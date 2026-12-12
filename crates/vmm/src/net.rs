//! The network, at the socket level: the guest's dialed channels are host
//! sockets here, which we use on its behalf (the calls: see kernook-abi).
//! The host's TCP/IP does the protocol, and the host socket's buffers hold
//! what is sent and what came; the guest keeps the sockets' state as
//! programs see it. The kernel is ours and makes its calls right; the
//! addresses its programs choose are checked (a sockaddr's family, at DIAL
//! and a datagram's SEND); where they go is the host network's to say, as
//! for a container.

use kernook_abi::{
    AGAIN, ANSWER_HEAD, Answer, CLOSE, DIAL, FOREVER, HANGUP, RECV, REQUEST_HEAD, Request, SEND,
    SOCKADDR_IN6_SIZE, STDIN, STREAM, WAIT, read_head, sockaddr, socket_addr, write_head,
};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::Instant;

/// A guest's host sockets, by the channel the guest dialed. They reach
/// wherever the host's do. And stdin that a WAIT read (`Host::call`),
/// until a RECV takes it all (`None`: nothing read; empty: its end).
#[derive(Default)]
pub struct Net {
    channels: BTreeMap<u32, Channel>,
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

/// A syscall's return value as an answer's result.
fn check(ret: i32) -> i64 {
    result(if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(ret as usize) })
}

/// Connect `fd` to `at`, or ask again how its connect goes: Linux's
/// answer, as the program's own repeated connect would get it.
fn connect(fd: i32, at: SocketAddr) -> i64 {
    let (sa, len) = sockaddr(at);
    check(unsafe { libc::connect(fd, sa.as_ptr().cast(), len as libc::socklen_t) })
}

/// A TCP connection to `at`, going on in the background, or a UDP socket
/// of `at`'s family on any port, whose sends name where to.
fn dial(kind: u32, at: SocketAddr) -> io::Result<Channel> {
    if kind == STREAM {
        let family = if at.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
        let ty = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let fd = unsafe { libc::socket(family, ty, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = unsafe { TcpStream::from_raw_fd(fd) };
        return match connect(fd, at) {
            0 => Ok(Channel::Stream(socket)),
            e if e == -libc::EINPROGRESS as i64 => Ok(Channel::Stream(socket)),
            e => Err(io::Error::from_raw_os_error(-e as i32)),
        };
    }
    let any: SocketAddr = if at.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().unwrap();
    let socket = UdpSocket::bind(any)?;
    socket.set_nonblocking(true)?;
    Ok(Channel::Datagram(socket))
}

impl Net {
    /// In a forked copy of the VM: the parent's connections stay the
    /// parent's, so here they are gone, and answer as reset.
    pub(crate) fn reset(&mut self) {
        self.channels.clear();
    }

    /// Serve a DIAL, a SEND or RECV on a dialed channel, a WAIT, or a
    /// HANGUP, or a RECV of stdin (all a WAIT read, or -EAGAIN), the answer
    /// in `answer`; returns its length. Answers that bring something from
    /// outside (a WAIT, a RECV that isn't -errno) carry the host's time
    /// (stdin's came with its WAIT), the rest 0.
    pub(crate) fn call(&mut self, request: &[u8], answer: &mut [u8]) -> usize {
        let Request { op, channel, len, flags } = read_head(request);
        let data = &request[REQUEST_HEAD..];
        let out = &mut answer[ANSWER_HEAD..];
        // The VMM is the boundary: whatever the guest asks, it dials only
        // internet addresses.
        let to = socket_addr(data);
        let (result, extra) = match (op, self.channels.get(&channel)) {
            (DIAL, _) if to.is_none() => (-libc::EAFNOSUPPORT as i64, 0),
            (DIAL, _) if flags != AGAIN => match dial(flags, to.unwrap()) {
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
            (HANGUP, _) if flags == CLOSE => {
                self.channels.remove(&channel);
                (0, 0)
            }
            (_, None) => (-libc::ECONNRESET as i64, 0),
            (DIAL, Some(ch)) => (connect(ch.fd(), to.unwrap()), 0),
            (SEND, Some(ch)) => (send(ch, len as usize, data), 0),
            (RECV, Some(ch)) => recv(ch, len as usize, flags as i32 & libc::MSG_PEEK != 0, out),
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
        let mut fds: Vec<libc::pollfd> = (listed.iter())
            .map(|entry| {
                let [channel, events] = read_head::<[u32; 2]>(entry);
                // A channel gone is -1, which poll skips: answered below.
                let fd = self.channels.get(&channel).map_or(-1, Channel::fd);
                libc::pollfd { fd, events: events as i16, revents: 0 }
            })
            .collect();
        let any_gone = fds.iter().any(|pollfd| pollfd.fd < 0);
        let ms = match timeout {
            _ if any_gone => 0,
            FOREVER => -1,
            _ => timeout.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
        };
        let start = Instant::now();
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        // Timed out: exactly the timeout passed, as far as the guest knows.
        let waited = match n {
            0 if !any_gone => timeout,
            _ => (start.elapsed().as_nanos() as u64).min(timeout),
        };
        for (o, pollfd) in out.as_chunks_mut::<4>().0.iter_mut().zip(&fds) {
            // A channel gone, or with an error or a hangup, is ready for
            // what it awaits: for its reader or writer to find.
            let failed = pollfd.revents & (libc::POLLERR | libc::POLLHUP) != 0;
            let revents = if pollfd.fd < 0 || failed { pollfd.events } else { pollfd.revents };
            *o = (revents as u16 as u32).to_le_bytes();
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
    use kernook_abi::DATAGRAM;

    /// A call: its result, and its answer's data.
    fn call(
        net: &mut Net,
        op: u32,
        channel: u32,
        len: u32,
        flags: u32,
        data: &[u8],
    ) -> (i64, Vec<u8>) {
        let mut request = [&[0; REQUEST_HEAD][..], data].concat();
        write_head(&mut request, Request { op, channel, len, flags });
        let mut answer = [0u8; 256];
        let n = net.call(&request, &mut answer);
        (read_head::<Answer>(&answer).result, answer[ANSWER_HEAD..n].to_vec())
    }

    fn sockaddr_of(at: &str) -> Vec<u8> {
        let (sa, len) = sockaddr(at.parse().unwrap());
        sa[..len].to_vec()
    }

    /// A WAIT's data: for `events` on `channel`, for good.
    fn wait(channel: u8, events: i16) -> Vec<u8> {
        [FOREVER.to_le_bytes(), [channel, 0, 0, 0, events as u8, 0, 0, 0]].concat()
    }

    /// In a forked copy, the parent's channels are reset: a call on one is
    /// ECONNRESET, and a wait for it returns at once, ready for what it
    /// awaits, so the program finds out; so does a channel a replay dialed
    /// (the host never did), once the run goes on live.
    #[test]
    fn reset() {
        let mut net = Net::default();
        assert_eq!(call(&mut net, DIAL, 4, 0, DATAGRAM, &sockaddr_of("0.0.0.0:0")).0, 0);
        assert_eq!(call(&mut net, RECV, 4, 16, 0, &[]).0, -libc::EAGAIN as i64);
        net.reset();
        assert_eq!(call(&mut net, RECV, 4, 16, 0, &[]).0, -libc::ECONNRESET as i64);
        let (_, events) = call(&mut net, WAIT, 0, 0, 0, &wait(4, libc::POLLIN));
        assert_eq!(events, (libc::POLLIN as u32).to_le_bytes());
    }

    /// A stream: connected (a DIAL again says so), its bytes both ways, a
    /// peek, its writing shut, then the peer's end, and closed, gone; a
    /// refused one says so at that DIAL.
    #[test]
    fn a_stream() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = sockaddr_of(&listener.local_addr().unwrap().to_string());
        let mut net = Net::default();
        assert_eq!(call(&mut net, DIAL, 4, 0, STREAM, &at).0, 0);
        let (mut peer, _) = listener.accept().unwrap();
        call(&mut net, WAIT, 0, 0, 0, &wait(4, libc::POLLOUT));
        assert_eq!(call(&mut net, DIAL, 4, 0, AGAIN, &at).0, 0);
        assert_eq!(call(&mut net, DIAL, 4, 0, AGAIN, &at).0, -libc::EISCONN as i64);
        assert_eq!(call(&mut net, SEND, 4, 0, 0, b"hi").0, 2);
        assert_eq!(call(&mut net, HANGUP, 4, 0, libc::SHUT_WR as u32, &[]).0, 0);
        let mut hi = Vec::new();
        peer.read_to_end(&mut hi).unwrap(); // or the close would reset it
        peer.write_all(b"yo").unwrap();
        drop(peer);
        call(&mut net, WAIT, 0, 0, 0, &wait(4, libc::POLLIN));
        let peek = libc::MSG_PEEK as u32;
        assert_eq!(call(&mut net, RECV, 4, 16, peek, &[]), (2, b"yo".to_vec()));
        assert_eq!(call(&mut net, RECV, 4, 16, 0, &[]), (2, b"yo".to_vec()));
        assert_eq!(call(&mut net, RECV, 4, 16, 0, &[]).0, 0);
        assert_eq!(call(&mut net, HANGUP, 4, 0, CLOSE, &[]).0, 0);
        assert_eq!(call(&mut net, RECV, 4, 16, 0, &[]).0, -libc::ECONNRESET as i64);
        drop(listener);
        assert_eq!(call(&mut net, DIAL, 5, 0, STREAM, &at).0, 0);
        call(&mut net, WAIT, 0, 0, 0, &wait(5, libc::POLLOUT));
        assert_eq!(call(&mut net, DIAL, 5, 0, AGAIN, &at).0, -libc::ECONNREFUSED as i64);
    }

    /// A connect the host can't make at once (here, nowhere to route it)
    /// fails at DIAL, which makes no channel.
    #[test]
    fn a_failed_dial_makes_no_channel() {
        let mut net = Net::default();
        let nowhere = sockaddr_of("255.255.255.255:9");
        assert!(call(&mut net, DIAL, 4, 0, STREAM, &nowhere).0 < 0);
        assert_eq!(call(&mut net, RECV, 4, 16, 0, &[]).0, -libc::ECONNRESET as i64);
    }

    /// The VMM is the boundary: a DIAL of anything but an internet
    /// address, whatever the guest asks, fails (EAFNOSUPPORT), and so does
    /// a datagram to one.
    #[test]
    fn only_internet_addresses() {
        let mut net = Net::default();
        let none = [0; 16];
        assert_eq!(call(&mut net, DIAL, 4, 0, STREAM, &none).0, -libc::EAFNOSUPPORT as i64);
        assert_eq!(call(&mut net, DIAL, 4, 0, DATAGRAM, &sockaddr_of("0.0.0.0:0")).0, 0);
        let to = [&none[..], b"x"].concat();
        assert_eq!(call(&mut net, SEND, 4, 16, 0, &to).0, -libc::EAFNOSUPPORT as i64);
    }
}
