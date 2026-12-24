//! Responding to a guest's calls live: stdin, the network, and the host's
//! time. A journal records these responses by wrapping a `Live`, and a
//! replay gives them in its place.
//!
//! The network is at the socket level: the guest's dialed channels are host
//! sockets (docs/vmm.md's table), and the host's TCP/IP does the protocol.
//! Addresses go to the host's calls as they are: where they lead is the
//! host network's to say (design.md's "Limits").

use picobox_abi::*;
use picobox_vmm::{Answer, Responder};
use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Instant;

/// The host's time, in ns since 1970, which responses that bring input
/// carry: the guest's clock catches up to it.
fn host_time() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| d.as_nanos() as u64)
}

/// How long a guest waits idle before its free memory goes back: soon
/// enough that an agent's pause between commands holds none of it, long
/// enough that a command's own short waits don't give back (docs/memory.md).
const GIVE_BACK_AFTER_MS: i32 = 1_000;

/// Whether a response is a POLL's own timeout: no error and nothing ready.
/// The guest can predict it, so it carries no host time, and a journal
/// holds it as its channel count alone.
pub(crate) fn is_timed_out(call: &Hypercall, result: i64, data: &[u8]) -> bool {
    let poll_done = matches!(call, Hypercall::Poll { .. }) && result == 0;
    poll_done && data.iter().all(|&byte| byte == 0) // a RECV's data never scanned
}

/// What a read of stdin found (`HostIo::stdin`).
pub enum Input {
    /// So many bytes: 0 at its end.
    Read(usize),
    /// Nothing yet, which the guest then awaits in a POLL (`stdin_fd`).
    NoneYet,
    /// Nothing yet, and the VM stops once that response is given.
    Pause,
}

/// Where a live responder's output goes and its stdin comes from, and when.
pub trait HostIo {
    /// What the guest sends out on `channel` (`Responder::output`).
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()>;
    /// Write only the bytes reported by `Input::Read` into the guest response.
    /// Never block. Only sources with a `stdin_fd` may return `NoneYet`.
    fn stdin(&mut self, _buf: &mut [u8]) -> io::Result<Input> {
        Ok(Input::Read(0))
    }
    /// What a POLL awaiting CONTROL polls: an fd readable once `stdin` would
    /// not be `NoneYet` (none for a source whose `stdin` never is).
    fn stdin_fd(&self) -> Option<RawFd> {
        None
    }
    /// When the input just read came, in ns since 1970, or 0 for no real
    /// time: the guest's wall clock catches up to it.
    fn now(&self) -> u64 {
        host_time()
    }
    /// Count a response delivered during live execution or replay.
    fn responded(&mut self) {}
}

/// A live responder: `source`'s output and stdin, and `net`, the VM's
/// sockets (none in a new one).
pub struct Live<S> {
    pub source: S,
    pub net: Net,
}

impl<S> Live<S> {
    pub fn new(source: S) -> Self {
        Live { source, net: Net::default() }
    }
}

impl<S: HostIo> Responder for Live<S> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.source.output(channel, bytes)
    }

    /// A RECV on CONTROL reads `stdin` (which may stop the VM); the rest
    /// go to `net`.
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<Answer> {
        self.source.responded();
        let Hypercall::Recv { channel: Channel::CONTROL, most, .. } = call else {
            // No stdin fd is -1, which a poll skips.
            let stdin = self.source.stdin_fd().unwrap_or(-1);
            let (result, len) = self.net.respond(call, data, stdin, give_back);
            // The host's own poll failed (more pollfds than its fd limit):
            // the host's error, ending the VM.
            if matches!(call, Hypercall::Poll { .. }) && result < 0 {
                return Err(io::Error::from_raw_os_error(-result as i32));
            }
            // With the host's time where input came: a result not -errno,
            // nor a POLL's own timeout, which brings nothing.
            let came = result >= 0 && !is_timed_out(&call, result, &data[..len]);
            let time = if came { host_time() } else { 0 };
            let response = Response::to(&call, result, time);
            return Ok(Answer { response, len, pause: false });
        };
        let none_yet = Response::to(&call, -libc::EAGAIN as i64, 0);
        let len = match self.source.stdin(&mut data[..most])? {
            Input::Read(len) => len,
            Input::NoneYet => return Ok(Answer { response: none_yet, len: 0, pause: false }),
            Input::Pause => return Ok(Answer { response: none_yet, len: 0, pause: true }),
        };
        let response = Response::to(&call, len as i64, self.source.now());
        Ok(Answer { response, len, pause: false })
    }
}

/// A guest's host sockets, by the channel the guest dialed. They reach
/// wherever the host's do.
#[derive(Default)]
pub struct Net {
    channels: BTreeMap<u32, HostSocket>,
    /// Where a guest's listeners are on the host: an address in 127/8, the
    /// VM's alone; or none, and a LISTEN is EACCES.
    pub listen_at: Option<Ipv4Addr>,
}

/// A dialed channel: its socket, what it is, and an edge-triggered epoll
/// of it alone, readable once something came since a POLL last reported
/// EDGE for it (a level-triggered poll can't see more bytes arrive).
struct HostSocket {
    socket: OwnedFd,
    edges: OwnedFd,
    kind: SocketKind,
}

/// The most host listeners a VM holds: a guest's listen past them is
/// EMFILE, so it can't take the host's ports without end.
pub const MAX_LISTENERS: usize = 64;

/// A dialed channel's socket: a stream's; a datagram one's, whose READs
/// bring the sender; or a listener's at the guest's `port`, which ACCEPTs
/// take connections from.
#[derive(Clone, Copy, PartialEq)]
enum SocketKind {
    Stream,
    Datagram,
    Listener { port: u16 },
}

impl Net {
    /// On `channel`, a socket of `kind`: a TCP connection, going on in the
    /// background; or a datagram socket, connected if `kind` has an
    /// address. A ping socket is an ICMP datagram socket, never a raw one.
    fn dial(&mut self, channel: u32, kind: DialKind) -> Result<(), i64> {
        let (v6, ty, protocol, to) = match kind {
            DialKind::Tcp { to } => (to.is_ipv6(), libc::SOCK_STREAM, 0, Some(to)),
            DialKind::Udp { v6, to } => (v6, libc::SOCK_DGRAM, 0, to),
            DialKind::Icmp { v6: false } => (false, libc::SOCK_DGRAM, libc::IPPROTO_ICMP, None),
            DialKind::Icmp { v6: true } => (true, libc::SOCK_DGRAM, libc::IPPROTO_ICMPV6, None),
        };
        let family = if v6 { libc::AF_INET6 } else { libc::AF_INET };
        let socket = socket(family, ty, protocol)?;
        let kind = if ty == libc::SOCK_STREAM { SocketKind::Stream } else { SocketKind::Datagram };
        if let SocketKind::Stream = kind {
            set_int(socket.as_raw_fd(), NODELAY, 1)?;
        }
        if let Some(to) = to {
            let e = connect(socket.as_raw_fd(), to);
            if e != 0 && e != -libc::EINPROGRESS as i64 {
                return Err(e);
            }
        }
        self.add_socket(channel, socket, kind)
    }

    /// On `channel`, a non-blocking TCP listener at `port` on `listen_at`.
    /// SO_REUSEADDR, as servers set it, so a guest's server listening again
    /// binds past its old connections' TIME_WAIT.
    pub(crate) fn listen(&mut self, channel: u32, port: u16) -> Result<(), i64> {
        let Some(address) = self.listen_at else { return Err(-libc::EACCES as i64) };
        let (at, len) = sockaddr(SocketAddr::new(address.into(), port));
        if self.listeners().len() == MAX_LISTENERS {
            return Err(-libc::EMFILE as i64);
        }
        let socket = socket(libc::AF_INET, libc::SOCK_STREAM, 0)?;
        let fd = socket.as_raw_fd();
        set_int(fd, (libc::SOL_SOCKET, libc::SO_REUSEADDR), 1)?;
        // SAFETY: the kernel reads the sockaddr in `at`, `len` bytes.
        ok_or_errno(unsafe { libc::bind(fd, at.as_ptr().cast(), len as libc::socklen_t) })?;
        // SAFETY: no memory involved.
        ok_or_errno(unsafe { libc::listen(fd, libc::SOMAXCONN) })?;
        self.add_socket(channel, socket, SocketKind::Listener { port })
    }

    /// The host's listeners: each one's channel and port.
    pub(crate) fn listeners(&self) -> Vec<(u32, u16)> {
        let port = |(&channel, dialed): (&u32, &HostSocket)| match dialed.kind {
            SocketKind::Listener { port } => Some((channel, port)),
            _ => None,
        };
        self.channels.iter().filter_map(port).collect()
    }

    /// A connection waiting on the listener `fd`, taken on `channel`: the
    /// result (the channel, or -EAGAIN for none yet), and the peer's
    /// sockaddr in SOCKADDR_IN6_SIZE bytes of `out`.
    fn accept(&mut self, fd: i32, channel: u32, out: &mut [u8]) -> (i64, usize) {
        let mut len = SOCKADDR_IN6_SIZE as libc::socklen_t;
        let flags = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        // An IPv4 peer fills 16 bytes: the rest zeros, not what was there.
        out[..SOCKADDR_IN6_SIZE].fill(0);
        let peer = out[..SOCKADDR_IN6_SIZE].as_mut_ptr().cast();
        // SAFETY: the kernel writes at most `len` bytes, `peer`'s.
        let accepted = unsafe { libc::accept4(fd, peer, &mut len, flags) };
        let watched = ok_or_errno(accepted).and_then(|conn| {
            // SAFETY: a new fd, owned by nothing else.
            let socket = unsafe { OwnedFd::from_raw_fd(conn) };
            set_int(conn, NODELAY, 1)?;
            self.add_socket(channel, socket, SocketKind::Stream)
        });
        match watched {
            Ok(()) => (channel as i64, SOCKADDR_IN6_SIZE),
            Err(e) => (e, 0),
        }
    }

    /// `socket` on `channel`, with its edges' epoll.
    fn add_socket(&mut self, channel: u32, socket: OwnedFd, kind: SocketKind) -> Result<(), i64> {
        let both = (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET) as u32;
        let edges = epoll_of([socket.as_raw_fd()], both)?;
        self.channels.insert(channel, HostSocket { socket, edges, kind });
        Ok(())
    }

    /// Serve a call on the network, or a POLL (`stdin` polled for CONTROL),
    /// its response's data in `out`: the result, and the data's length.
    fn respond(
        &mut self,
        call: Hypercall,
        out: &mut [u8],
        stdin: i32,
        give_back: &mut dyn FnMut(),
    ) -> (i64, usize) {
        let reset = (-libc::ECONNRESET as i64, 0);
        let ok = |done: Result<(), i64>| (done.err().unwrap_or(0), 0);
        match call {
            // On a channel dialed already, the host's connect again.
            Hypercall::Dial { channel, kind } => match (self.host_socket(channel), kind) {
                (None, _) => ok(self.dial(channel.number(), kind)),
                (Some((fd, _)), DialKind::Tcp { to } | DialKind::Udp { to: Some(to), .. }) => {
                    (connect_again(fd, to), 0)
                }
                (Some(_), _) => (-libc::EISCONN as i64, 0),
            },
            Hypercall::Listen { channel, port } => ok(self.listen(channel.number(), port)),
            Hypercall::Poll { channels, timeout } => {
                self.poll(timeout, channels, out, stdin, give_back)
            }
            Hypercall::Send { channel, to, bytes } => {
                self.host_socket(channel).map_or(reset, |(fd, _)| (send(fd, to, bytes), 0))
            }
            Hypercall::Accept { listener, into } => match self.host_socket(listener) {
                Some((fd, SocketKind::Listener { .. })) => self.accept(fd, into.number(), out),
                Some(_) => (-libc::EINVAL as i64, 0),
                None => reset,
            },
            Hypercall::Recv { channel, most, peek } => match self.host_socket(channel) {
                Some((fd, kind)) => {
                    let flags = if peek { libc::MSG_PEEK } else { 0 };
                    recv(fd, kind == SocketKind::Datagram, most, flags, out)
                }
                None => reset,
            },
            Hypercall::Hangup { channel, how } => {
                let how = match how {
                    HangupMode::ShutdownRead => libc::SHUT_RD,
                    HangupMode::ShutdownWrite => libc::SHUT_WR,
                    HangupMode::ShutdownBoth => libc::SHUT_RDWR,
                    HangupMode::Close => {
                        self.channels.remove(&channel.number());
                        return (0, 0);
                    }
                };
                let Some((fd, _)) = self.host_socket(channel) else { return reset };
                // SAFETY: no memory involved.
                (count_or_errno(unsafe { libc::shutdown(fd, how) } as _), 0)
            }
        }
    }

    /// `channel`'s socket and what it is, if dialed.
    fn host_socket(&self, channel: Channel) -> Option<(i32, SocketKind)> {
        let dialed = self.channels.get(&channel.number());
        dialed.map(|dialed| (dialed.socket.as_raw_fd(), dialed.kind))
    }

    /// Wait until one of the channels listed has an event it awaits, or the
    /// timeout passes: how long it waited (0 at the timeout), and each
    /// one's events. If nothing is ready `GIVE_BACK_AFTER_MS` into the
    /// wait, `give_back` runs once and the wait goes on for the time left.
    fn poll(
        &self,
        timeout: u64,
        listed: &[[u8; 8]],
        out: &mut [u8],
        stdin: i32,
        give_back: &mut dyn FnMut(),
    ) -> (i64, usize) {
        // Two each: the socket, for the POLL* events awaited (EDGE, past
        // them, cut off), and its edges' epoll, for EDGE.
        let pollfd = |fd, events| libc::pollfd { fd, events, revents: 0 };
        let mut fds: Vec<[libc::pollfd; 2]> = (listed.iter())
            .map(|entry| {
                let (channel, events) = unpair(entry);
                // A channel gone is -1, which poll skips: its response below.
                let (socket, edges) = if channel == CONTROL {
                    (stdin, -1) // no edges
                } else {
                    let fd_pair =
                        |dialed: &HostSocket| (dialed.socket.as_raw_fd(), dialed.edges.as_raw_fd());
                    self.channels.get(&channel).map_or((-1, -1), fd_pair)
                };
                let polled = (events & !EDGE) as i16; // the POLL* events awaited
                // Awaiting only an edge, its socket's hangup is no response.
                let socket = if polled == 0 { -1 } else { socket };
                let edge = if events & EDGE != 0 { libc::POLLIN } else { 0 };
                [pollfd(socket, polled), pollfd(edges, edge)]
            })
            .collect();
        // Not worked out from the fds, which are -1 for an edge alone too.
        // CONTROL with no fd to poll is answered at once, as a channel gone
        // is: ready for what it awaits.
        let is_gone = |entry: &[u8; 8]| match unpair(entry) {
            (CONTROL, _) => stdin < 0,
            (channel, _) => !self.channels.contains_key(&channel),
        };
        let any_gone = listed.iter().any(is_gone);
        let ms = match timeout {
            _ if any_gone => 0,
            FOREVER => -1,
            _ => timeout.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
        };
        let start = Instant::now();
        let all = fds.as_flattened_mut();
        // A signal to the host (EINTR) waits again for the time left, as
        // does a give-back: an answer before the timeout would be input.
        // Until then, the wait polls only to the give-back's time.
        let mut give_back_at = (ms == -1 || ms > GIVE_BACK_AFTER_MS).then_some(GIVE_BACK_AFTER_MS);
        let n = loop {
            let passed = start.elapsed().as_millis().min(i32::MAX as u128) as i32;
            let left = if ms < 0 { ms } else { (ms - passed).max(0) };
            let wait = give_back_at.map_or(left, |at| (at - passed).max(0));
            // SAFETY: the kernel reads and writes `all`'s pollfds, its length.
            let n = unsafe { libc::poll(all.as_mut_ptr(), all.len() as libc::nfds_t, wait) };
            if n == 0 && give_back_at.is_some() {
                give_back_at = None;
                give_back();
                continue;
            }
            if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break n;
            }
        };
        // Its poll failed (more fds than RLIMIT_NOFILE): the host's error.
        if n < 0 {
            return (count_or_errno(n as isize), 0);
        }

        let (words, _) = out.as_chunks_mut::<4>();
        for ((word, [socket, edges]), entry) in words.iter_mut().zip(&fds).zip(listed) {
            // A channel gone (EDGE too), or with an error or a hangup, is
            // ready for what it awaits: for its reader or writer to find;
            // the error and hangup said too (a refused connect's poll is
            // POLLOUT|POLLERR|POLLHUP: Rust's connect_timeout looks for them).
            let (gone, had_edge) = (is_gone(entry), edges.revents != 0);
            let failed = gone || socket.revents & (libc::POLLERR | libc::POLLHUP) != 0;
            let ready = socket.revents | if failed { socket.events } else { 0 };
            // Gone says so (POLLNVAL, which no socket of ours gives: a
            // POLLHUP is passed on): the kernel takes its EDGE, the reset, once.
            let ready = ready | if gone { libc::POLLNVAL } else { 0 };
            if had_edge {
                // Taken: the epoll is readable again at the next edge.
                let mut event = libc::epoll_event { events: 0, u64: 0 };
                // SAFETY: the kernel writes at most one event, `event`.
                unsafe { libc::epoll_wait(edges.fd, &mut event, 1, 0) };
            }
            let edge = had_edge || (gone && edges.events != 0);
            let edge_bit = if edge { EDGE } else { 0 };
            *word = (ready as u16 as u32 | edge_bit).to_le_bytes();
        }
        // How long it waited, which the guest's monotonic clock lets pass;
        // a timeout is 0, because the guest knows it already.
        let waited = if n == 0 { 0 } else { start.elapsed().as_nanos() as i64 };
        (waited, fds.len() * size_of::<u32>())
    }
}

/// A new epoll of `fds`, each awaited for `events`.
pub(crate) fn epoll_of(fds: impl IntoIterator<Item = RawFd>, events: u32) -> Result<OwnedFd, i64> {
    // SAFETY: no memory involved.
    let epoll = ok_or_errno(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
    // SAFETY: a new fd, owned by nothing else.
    let epoll = unsafe { OwnedFd::from_raw_fd(epoll) };
    for fd in fds {
        let mut event = libc::epoll_event { events, u64: 0 };
        // SAFETY: the kernel reads `event`.
        ok_or_errno(unsafe {
            libc::epoll_ctl(epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event)
        })?;
    }
    Ok(epoll)
}

/// A new non-blocking socket of `family`, `ty` and `protocol`.
fn socket(family: i32, ty: i32, protocol: i32) -> Result<OwnedFd, i64> {
    let flags = ty | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: no memory involved.
    let fd = ok_or_errno(unsafe { libc::socket(family, flags, protocol) })?;
    // SAFETY: a new fd, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// TCP_NODELAY, set on every stream the host makes, as nearly every
/// program sets it (curl, Go, Node, asyncio, gRPC) and its own setsockopt
/// never reaches the host's socket: with Nagle on, a request written in
/// two pieces waits for the first's delayed ACK.
const NODELAY: (i32, i32) = (libc::IPPROTO_TCP, libc::TCP_NODELAY);

/// Set `fd`'s integer option, at its level and name, to `value`.
fn set_int(fd: i32, (level, name): (i32, i32), value: i32) -> Result<(), i64> {
    let len = size_of::<i32>() as libc::socklen_t;
    // SAFETY: the kernel reads `len` bytes, `value`'s.
    ok_or_errno(unsafe { libc::setsockopt(fd, level, name, (&raw const value).cast(), len) })
        .map(drop)
}

/// A syscall's return value, or its error as a response's result.
fn ok_or_errno(ret: i32) -> Result<i32, i64> {
    if ret < 0 { Err(count_or_errno(ret as isize)) } else { Ok(ret) }
}

/// A syscall's return value as a response's result: a count, or -errno.
fn count_or_errno(ret: isize) -> i64 {
    if ret < 0 { -io::Error::last_os_error().raw_os_error().unwrap() as i64 } else { ret as i64 }
}

/// Connect `fd` to `at`, or ask again how its connect goes: Linux's
/// answer, as the program's own repeated connect would get it.
fn connect(fd: i32, at: SocketAddr) -> i64 {
    let (at, len) = sockaddr(at);
    // SAFETY: the kernel reads the sockaddr in `at`, `len` bytes.
    count_or_errno(unsafe { libc::connect(fd, at.as_ptr().cast(), len as libc::socklen_t) } as _)
}

/// Linux's TCP state of a socket closed (include/net/tcp_states.h).
const TCP_CLOSE: u8 = 7;

/// How `fd`'s connect goes, asked again: the repeated connect's answer,
/// except for a connection reset after it was established (closed, with
/// bytes acked), which is done, its bytes and the reset left for the reads:
/// connecting again would drop what came. A datagram socket is connected
/// again, to `at`.
fn connect_again(fd: i32, at: SocketAddr) -> i64 {
    // SAFETY: a tcp_info is integers alone, so zeros are one.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
    let (level, name, out) = (libc::IPPROTO_TCP, libc::TCP_INFO, (&raw mut info).cast());
    // SAFETY: the kernel writes at most `len` bytes, `info`'s.
    let got = unsafe { libc::getsockopt(fd, level, name, out, &mut len) };
    let reset = got == 0 && info.tcpi_state == TCP_CLOSE && info.tcpi_bytes_acked > 0;
    if reset { 0 } else { connect(fd, at) }
}

/// Bytes to a stream's or a connected datagram socket's peer, or a
/// datagram to `to`: what the socket takes now. No address is a null
/// pointer: a UDP socket refuses one of no bytes (EINVAL).
fn send(fd: i32, to: Option<SocketAddr>, bytes: &[u8]) -> i64 {
    // Kept alive past the call, which reads it through `to_ptr`.
    let address = to.map(sockaddr);
    let none = (std::ptr::null(), 0);
    let (to_ptr, to_len) = address.as_ref().map_or(none, |(sa, len)| (sa.as_ptr(), *len));
    let (bytes, len, flags) = (bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL);
    // SAFETY: the kernel reads `bytes` and the sockaddr at `to_ptr` (or
    // none), by their lengths.
    count_or_errno(unsafe {
        libc::sendto(fd, bytes, len, flags, to_ptr.cast(), to_len as libc::socklen_t)
    })
}

/// Up to `max` of what came (with MSG_PEEK in `flags`, left for the
/// next), and a datagram's sender before it, its sockaddr in
/// SOCKADDR_IN6_SIZE bytes: the result, and the response's data length.
fn recv(fd: i32, datagram: bool, max: usize, flags: i32, out: &mut [u8]) -> (i64, usize) {
    let sender = if datagram { SOCKADDR_IN6_SIZE } else { 0 };
    let (from, buf) = out.split_at_mut(sender);
    from.fill(0); // as `accept`'s
    let mut len = sender as libc::socklen_t;
    let buf_ptr = buf[..max].as_mut_ptr().cast();
    let from_ptr = from.as_mut_ptr().cast();
    // SAFETY: the kernel writes at most `max` bytes of `buf` (`buf[..max]`
    // checked it) and `len` of `from`.
    let n = count_or_errno(unsafe { libc::recvfrom(fd, buf_ptr, max, flags, from_ptr, &mut len) });
    (n, if n < 0 { 0 } else { sender + n as usize })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// Both streams the host makes have Nagle off: one it dials, and one
    /// its listener accepts (here, that dial's other end).
    #[test]
    fn streams_have_nagle_off() {
        let mut net = Net { listen_at: Some(Ipv4Addr::LOCALHOST), ..Default::default() };
        net.listen(1, 0).unwrap();
        let listener = TcpListener::from(net.channels[&1].socket.try_clone().unwrap());
        net.dial(2, DialKind::Tcp { to: listener.local_addr().unwrap() }).unwrap();
        let mut out = [0; SOCKADDR_IN6_SIZE];
        while net.accept(listener.as_raw_fd(), 3, &mut out).0 == -libc::EAGAIN as i64 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        for channel in [2, 3] {
            let stream = TcpStream::from(net.channels[&channel].socket.try_clone().unwrap());
            assert!(stream.nodelay().unwrap(), "channel {channel}");
        }
    }

    /// CONTROL with an fd to poll is no channel gone: awaiting only its edge,
    /// a POLL's response for it is nothing, not POLLNVAL|EDGE. With no fd,
    /// it is ready at once.
    #[test]
    fn stdin_with_an_fd_is_never_gone() {
        let awaiting = |events| pair((CONTROL, events));
        let (reader, _writer) = io::pipe().unwrap();
        let mut out = [0; 4];
        Net::default().poll(0, &[awaiting(EDGE)], &mut out, reader.as_raw_fd(), &mut || {});
        assert_eq!(u32::from_le_bytes(out), 0);
        Net::default().poll(0, &[awaiting(libc::POLLIN as u32)], &mut out, -1, &mut || {});
        assert_ne!(u32::from_le_bytes(out) & libc::POLLIN as u32, 0);
    }

    /// A wait gives back once, `GIVE_BACK_AFTER_MS` into it with nothing
    /// ready, and goes on to its end; one shorter than that never gives
    /// back.
    #[test]
    fn a_wait_gives_back_once_past_its_delay() {
        let waits = [(FOREVER, true), (1_400_000_000, false), (900_000_000, false)];
        let waits = waits.map(|(timeout, input)| {
            std::thread::spawn(move || {
                let (reader, mut writer) = io::pipe().unwrap();
                let pair = pair((CONTROL, libc::POLLIN as u32));
                let mut out = [0; 4];
                let mut given_back = 0;
                let start = Instant::now();
                let writing = std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(1_500));
                    if input {
                        io::Write::write_all(&mut writer, b"x").unwrap();
                    }
                });
                let reader = reader.as_raw_fd();
                let net = Net::default();
                net.poll(timeout, &[pair], &mut out, reader, &mut || given_back += 1);
                let took = start.elapsed().as_millis();
                writing.join().unwrap();
                let timed_out = out == [0; 4];
                (given_back, timed_out, took)
            })
        });
        let [forever, past, before] = waits.map(|wait| wait.join().unwrap());
        assert!(forever.0 == 1 && !forever.1 && (1_500..2_500).contains(&forever.2), "{forever:?}");
        assert!(past.0 == 1 && past.1 && (1_400..1_500).contains(&past.2), "{past:?}");
        assert!(before.0 == 0 && before.1 && (900..1_000).contains(&before.2), "{before:?}");
    }
}
