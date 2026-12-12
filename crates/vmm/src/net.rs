//! The network, at the socket level: the guest's dialed channels are host
//! sockets here, which we use on its behalf (the calls: see kernook-abi).
//! The host's TCP/IP does the protocol; the guest keeps the sockets' state
//! as programs see it. The kernel is ours and makes its calls right; the
//! addresses its programs choose are checked (an `Addr`'s family, at
//! DIAL); where they go is the host network's to say, as for a container.

use kernook_abi::{
    ADDR_SIZE, Addr, CLOSED, CONNECTED, Credit, DATA, DIAL, HANGUP, Messages, REFUSED,
    REQUEST_HEAD, RESET, Request, SEND, SENT, STREAM, read_head, sockaddr,
};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::Instant;

/// A guest's host sockets, by the channel the guest dialed. They reach
/// wherever the host's do.
#[derive(Default)]
pub struct Net {
    channels: BTreeMap<u32, Channel>,
}

enum Channel {
    Stream(Stream),
    Datagram(UdpSocket),
    /// The dial failed (its errno), for RECV to say.
    Refused(i32),
}

struct Stream {
    socket: TcpStream,
    /// Not yet CONNECTED.
    connecting: bool,
    /// What the guest sent that the socket hasn't taken yet: no more than
    /// SEND_WINDOW.
    queued: VecDeque<u8>,
    /// Bytes the socket took since the last SENT.
    sent: usize,
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

impl Stream {
    /// Give the socket what it takes now of what is queued. A failed
    /// connection's bytes count as sent: RECV says how it failed.
    fn flush(&mut self) {
        while !self.queued.is_empty() {
            match self.socket.write(self.queued.as_slices().0) {
                Ok(n) => {
                    self.queued.drain(..n);
                    self.sent += n;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.sent += self.queued.len();
                    self.queued.clear();
                }
            }
        }
    }

    /// Shut `how`'s directions (SHUT_*). The bytes queued go first, from a
    /// thread of their own if the socket can't take them now: a peer that
    /// stopped reading mustn't stop the VM, as Linux's close returns at
    /// once. The thread shuts writing once they are sent (or the peer is
    /// gone); its copy of the socket keeps the connection until then.
    fn hangup(&mut self, how: i32) {
        self.flush();
        let drain = how != libc::SHUT_RD && !self.queued.is_empty();
        if drain && let Ok(socket) = self.socket.try_clone() {
            let queued = std::mem::take(&mut self.queued);
            std::thread::spawn(move || drain_then_shut(socket, Vec::from(queued)));
        }
        let (read, write) = (how != libc::SHUT_WR, how != libc::SHUT_RD && !drain);
        let shut = match (read, write) {
            (true, true) => Shutdown::Both,
            (true, false) => Shutdown::Read,
            (false, true) => Shutdown::Write,
            (false, false) => return,
        };
        let _ = self.socket.shutdown(shut);
    }

    /// A connected stream's messages: SENT for what the socket took, and
    /// then, with credit, the bytes that came, its end, or how it failed.
    fn take(&mut self, channel: u32, credit: usize, revents: i16, out: &mut Messages) {
        if revents & libc::POLLOUT != 0 {
            self.flush();
        }
        if self.sent > 0 && out.put(channel, SENT, &(self.sent as u32).to_le_bytes()) {
            self.sent = 0;
        }
        let max = out.room().min(credit);
        if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 || max == 0 {
            return;
        }
        match self.socket.read(&mut out.bytes()[..max]) {
            Ok(0) => out.add(channel, CLOSED, 0),
            Ok(n) => out.add(channel, DATA, n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => {
                out.put(channel, RESET, &errno_bytes(errno(&e)));
            }
        }
    }
}

/// Write all of `bytes` to a non-blocking `socket`, waiting for room,
/// then shut writing.
fn drain_then_shut(socket: TcpStream, bytes: Vec<u8>) {
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        let mut fd = libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        unsafe { libc::poll(&mut fd, 1, -1) };
        match (&socket).write(rest) {
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
    }
    let _ = socket.shutdown(Shutdown::Write);
}

/// A TCP connection to `at`, going on in the background.
fn dial(at: SocketAddr) -> Channel {
    let family = if at.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
    let ty = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    let fd = unsafe { libc::socket(family, ty, 0) };
    if fd < 0 {
        return Channel::Refused(errno(&io::Error::last_os_error()));
    }
    let socket = unsafe { TcpStream::from_raw_fd(fd) };
    let (sa, len) = sockaddr(at);
    if unsafe { libc::connect(fd, sa.as_ptr().cast(), len as libc::socklen_t) } < 0 {
        let e = errno(&io::Error::last_os_error());
        if e != libc::EINPROGRESS {
            return Channel::Refused(e);
        }
    }
    Channel::Stream(Stream { socket, connecting: true, queued: VecDeque::new(), sent: 0 })
}

/// A UDP socket of `at`'s family, on any port: its sends name where to.
fn bind(at: SocketAddr) -> Channel {
    let any: SocketAddr = if at.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().unwrap();
    match UdpSocket::bind(any).and_then(|s| s.set_nonblocking(true).map(|_| s)) {
        Ok(socket) => Channel::Datagram(socket),
        Err(e) => Channel::Refused(errno(&e)),
    }
}

impl Net {
    /// In a forked copy of the VM: the parent's connections stay the
    /// parent's, so here they are gone, and RECV says they were reset.
    pub(crate) fn reset(&mut self) {
        self.channels.clear();
    }

    /// Serve a DIAL, a SEND, or a HANGUP. A SEND or HANGUP on a channel
    /// gone (reset) does nothing: RECV says it is gone.
    pub(crate) fn call(&mut self, request: &[u8]) {
        let Request { op, channel, flags } = read_head(request);
        let data = &request[REQUEST_HEAD..];
        match op {
            DIAL => {
                // The VMM is the boundary: whatever the guest asks, it
                // dials only internet addresses.
                let dialed = match read_head::<Addr>(data).get() {
                    Some(at) if flags == STREAM => dial(at),
                    Some(at) => bind(at),
                    None => Channel::Refused(libc::EAFNOSUPPORT),
                };
                self.channels.insert(channel, dialed);
            }
            SEND => match self.channels.get_mut(&channel) {
                Some(Channel::Stream(stream)) => {
                    stream.queued.extend(data);
                    stream.flush();
                }
                // A datagram that can't go now is lost, as on a network.
                Some(Channel::Datagram(socket)) => {
                    if let Some(to) = read_head::<Addr>(data).get() {
                        let _ = socket.send_to(&data[ADDR_SIZE..], to);
                    }
                }
                _ => {}
            },
            HANGUP => {
                if let Some(Channel::Stream(stream)) = self.channels.get_mut(&channel) {
                    stream.hangup(flags as i32);
                }
                if flags as i32 == libc::SHUT_RDWR {
                    self.channels.remove(&channel);
                }
            }
            _ => unreachable!("network op {op}"),
        }
    }

    /// Wait until a channel `credits` lists has a message, or `timeout` ns
    /// pass: the messages, how long that took, and the host's time.
    pub(crate) fn recv(&mut self, timeout: u64, credits: &[Credit], mut out: Messages) -> usize {
        let start = Instant::now();
        loop {
            let mut fds: Vec<libc::pollfd> = credits.iter().map(|c| self.awaits(c)).collect();
            // A message already there (a channel gone, refused, or with
            // bytes sent) answers at once.
            let at_once = credits.iter().any(|c| self.has_message(c.channel));
            let left = timeout.saturating_sub(start.elapsed().as_nanos() as u64);
            let ms = match timeout {
                _ if at_once => 0,
                kernook_abi::FOREVER => -1,
                _ => left.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
            };
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
            for (credit, pollfd) in credits.iter().zip(&fds) {
                self.take(credit, pollfd.revents, &mut out);
            }
            if out.count() > 0 || start.elapsed().as_nanos() as u64 >= timeout {
                break;
            }
        }
        // Nothing came: exactly the timeout passed, as far as the guest
        // knows.
        let waited = (start.elapsed().as_nanos() as u64).min(timeout);
        out.finish(waited, crate::host_time())
    }

    fn has_message(&self, channel: u32) -> bool {
        match self.channels.get(&channel) {
            Some(Channel::Stream(stream)) => stream.sent > 0,
            Some(Channel::Datagram(_)) => false,
            None | Some(Channel::Refused(_)) => true,
        }
    }

    /// What to poll a channel for: to be connected, to send what is
    /// queued, and, with credit, to receive. Nothing (fd -1, which poll
    /// skips) if none of these: a hung-up socket's POLLHUP would otherwise
    /// end every wait.
    fn awaits(&self, credit: &Credit) -> libc::pollfd {
        let (fd, events) = match self.channels.get(&credit.channel) {
            Some(Channel::Stream(s)) if s.connecting => (s.socket.as_raw_fd(), libc::POLLOUT),
            Some(Channel::Stream(s)) => {
                let send = if s.queued.is_empty() { 0 } else { libc::POLLOUT };
                let receive = if credit.bytes > 0 { libc::POLLIN } else { 0 };
                (s.socket.as_raw_fd(), send | receive)
            }
            Some(Channel::Datagram(s)) if credit.bytes > 0 => (s.as_raw_fd(), libc::POLLIN),
            _ => (-1, 0),
        };
        let fd = if events == 0 { -1 } else { fd };
        libc::pollfd { fd, events, revents: 0 }
    }

    /// The messages a channel has, `revents` being what poll found.
    fn take(&mut self, credit: &Credit, revents: i16, out: &mut Messages) {
        let Credit { channel, bytes } = *credit;
        let Some(entry) = self.channels.get_mut(&channel) else {
            out.put(channel, RESET, &errno_bytes(libc::ECONNRESET));
            return;
        };
        match &mut *entry {
            Channel::Refused(e) => {
                out.put(channel, REFUSED, &errno_bytes(*e));
            }
            Channel::Datagram(socket) => {
                let room = out.room().min(ADDR_SIZE + bytes as usize);
                if revents != 0 && room > ADDR_SIZE {
                    let (from, buf) = out.bytes().split_at_mut(ADDR_SIZE);
                    if let Ok((n, addr)) = socket.recv_from(&mut buf[..room - ADDR_SIZE]) {
                        from.copy_from_slice(Addr::new(addr).bytes());
                        out.add(channel, DATA, ADDR_SIZE + n);
                    }
                }
            }
            Channel::Stream(stream) if stream.connecting => {
                if revents == 0 {
                    return;
                }
                match stream.socket.take_error() {
                    Ok(None) => {
                        if out.put(channel, CONNECTED, &[]) {
                            stream.connecting = false;
                        }
                    }
                    Ok(Some(e)) | Err(e) => {
                        let e = errno(&e);
                        if out.put(channel, REFUSED, &errno_bytes(e)) {
                            *entry = Channel::Refused(e);
                        }
                    }
                }
            }
            Channel::Stream(stream) => stream.take(channel, bytes as usize, revents, out),
        }
    }
}

fn errno_bytes(e: i32) -> [u8; 4] {
    (e as u32).to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernook_abi::{DATAGRAM, write_head};

    fn request(op: u32, channel: u32, flags: u32, data: &[u8]) -> Vec<u8> {
        let mut request = [&[0; REQUEST_HEAD][..], data].concat();
        write_head(&mut request, Request { op, channel, flags });
        request
    }

    /// RECV for `credits`, without waiting: the messages' channels and kinds.
    fn look(net: &mut Net, credits: &[Credit]) -> Vec<(u32, u16)> {
        let mut answer = [0u8; 256];
        net.recv(0, credits, Messages::new(&mut answer));
        kernook_abi::messages(&answer).map(|(channel, kind, _)| (channel, kind)).collect()
    }

    /// In a forked copy, the parent's channels are reset, and a RECV for
    /// them answers at once, so the program finds out; so does a channel
    /// a replay dialed (the host never did), once the run goes on live.
    #[test]
    fn reset() {
        let mut net = Net::default();
        let any = Addr::new("127.0.0.1:0".parse().unwrap());
        net.call(&request(DIAL, 4, DATAGRAM, any.bytes()));
        let credits = [Credit { channel: 4, bytes: 16 }, Credit { channel: 5, bytes: 16 }];
        assert_eq!(look(&mut net, &credits[..1]), []);
        net.reset();
        assert_eq!(look(&mut net, &credits), [(4, RESET), (5, RESET)]);
    }

    /// A refused connection says so, and a stream's bytes come back as
    /// DATA, then the peer's end as CLOSED; what was sent is SENT.
    #[test]
    fn a_stream() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = Addr::new(listener.local_addr().unwrap());
        let mut net = Net::default();
        net.call(&request(DIAL, 4, STREAM, at.bytes()));
        let credit = [Credit { channel: 4, bytes: 16 }];
        let mut answer = [0u8; 256];
        net.recv(kernook_abi::FOREVER, &credit, Messages::new(&mut answer));
        assert_eq!(kernook_abi::messages(&answer).next().unwrap().1, CONNECTED);
        let (mut peer, _) = listener.accept().unwrap();
        net.call(&request(SEND, 4, 0, b"hi"));
        peer.write_all(b"yo").unwrap();
        let mut hi = [0; 2];
        peer.read_exact(&mut hi).unwrap(); // or the close would reset it
        drop(peer);
        let mut kinds = Vec::new();
        while kinds.len() < 3 {
            kinds.extend(look(&mut net, &credit).into_iter().map(|(_, kind)| kind));
        }
        assert_eq!(kinds, [SENT, DATA, CLOSED]);
        drop(listener);
        net.call(&request(DIAL, 5, STREAM, at.bytes()));
        let credit = [Credit { channel: 5, bytes: 16 }];
        let mut answer = [0u8; 256];
        net.recv(kernook_abi::FOREVER, &credit, Messages::new(&mut answer));
        let (_, kind, errno) = kernook_abi::messages(&answer).next().unwrap();
        assert_eq!((kind, read_head::<u32>(errno)), (REFUSED, libc::ECONNREFUSED as u32));
    }

    /// A full answer takes no more messages, not even one with no bytes
    /// (a CONNECTED): its head wouldn't fit.
    #[test]
    fn a_full_answer_takes_no_more() {
        let mut answer = [0u8; 64];
        let mut m = Messages::new(&mut answer);
        let full = 64 - kernook_abi::RECEIVED_HEAD - kernook_abi::MESSAGE_HEAD;
        assert!(m.put(4, DATA, &[1; 64][..full]));
        assert!(!m.put(5, CONNECTED, &[]));
        assert_eq!(m.finish(0, 0), 64);
        assert_eq!(kernook_abi::messages(&answer).count(), 1);
    }

    /// The VMM is the boundary: a DIAL of anything but an internet
    /// address, whatever the guest asks, is refused (EAFNOSUPPORT).
    #[test]
    fn only_internet_addresses() {
        let mut net = Net::default();
        net.call(&request(DIAL, 4, STREAM, &[0; ADDR_SIZE]));
        let mut answer = [0u8; 64];
        net.recv(0, &[Credit { channel: 4, bytes: 16 }], Messages::new(&mut answer));
        let (_, kind, errno) = kernook_abi::messages(&answer).next().unwrap();
        assert_eq!((kind, read_head::<u32>(errno)), (REFUSED, libc::EAFNOSUPPORT as u32));
    }
}
