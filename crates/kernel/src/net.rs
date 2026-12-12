//! Sockets, internet ones at the socket level (see worldline-abi's NET): the VMM
//! has the host sockets, and the host's TCP/IP does the protocol; we keep
//! what programs see, so fds, poll, and epoll work as for any file.
//!
//! Loopback stays inside the guest, as a container's own localhost does:
//! a socket bound to a loopback address (or any address) and listening
//! takes connections to that port at 127.0.0.1, ::1, or any address, each
//! a pair of pipes (`Stream`).
//! Unix stream sockets are the same, found by a socket file's path.
//!
//! Poll and epoll ask the VMM whether a host socket is ready (`ready`).
//! What a program found not ready (a poll, or a receive or send that would
//! block) is kept, and when no thread can run, `wait` asks the VMM to wait
//! for that, so only such sockets make time pass for real; with none, time
//! jumps as usual.

pub mod msg;

use crate::file::FileRef;
use crate::fs::pipe::{Pipe, Stream};
use crate::fs::{self, Kind};
use crate::{Global, Result, fd, host, user, would_block};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::net::SocketAddr;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{
    AF_INET, AF_INET6, AF_UNIX, AF_UNSPEC, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, SHUT_RD, SHUT_WR,
    SO_ERROR, SO_PASSCRED, SO_PEERCRED, SO_TYPE, SOCK_DGRAM, SOCK_SEQPACKET, SOCK_STREAM,
    SOL_SOCKET,
};
use worldline_abi::{
    ANSWER_HEAD, IO_BUF_SIZE, NET_CLOSE, NET_CONNECT, NET_RECV, NET_RECV_HEAD, NET_SEND,
    NET_SHUTDOWN, NET_SOCKET, NET_WAIT, REQUEST_HEAD, SIN_ADDR, SIN_PORT, SIN6_ADDR, socket_addr,
};

pub struct Socket {
    /// SOCK_STREAM, SOCK_DGRAM, or SOCK_SEQPACKET (a socketpair's).
    ty: u32,
    family: u32,
    /// The VMM's socket, with the network.
    host_socket: Option<u32>,
    /// Its own address, once bound.
    local: Option<Vec<u8>>,
    /// The peer's address, once connected (or connecting).
    peer: Option<Vec<u8>>,
    /// The host socket's connect is in progress (a non-blocking one's).
    connecting: bool,
    /// Connected inside the guest.
    stream: Option<Stream>,
    /// Listening: connections waiting for `accept`.
    queue: Option<VecDeque<SocketRef>>,
    /// The POLL* events a program found the host socket not ready for.
    awaited: u32,
    /// An error a receive took from the host socket after data, for the next.
    error: Option<u32>,
    /// Options set, by level and name: they change nothing here, but read
    /// back as set (gRPC checks TCP_NODELAY so).
    options: BTreeMap<(u32, u32), u32>,
}

pub type SocketRef = Rc<RefCell<Socket>>;

impl Socket {
    fn new(ty: u32, family: u32, host_socket: Option<u32>) -> Socket {
        Socket {
            ty,
            family,
            host_socket,
            local: None,
            peer: None,
            connecting: false,
            stream: None,
            queue: None,
            awaited: 0,
            error: None,
            options: BTreeMap::new(),
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(host) = self.host_socket {
            let _ = host::call(NET_CLOSE, host, &[]);
        }
    }
}

/// Every socket, for `wait`.
static SOCKETS: Global<Vec<Weak<RefCell<Socket>>>> = Global::new(Vec::new());
/// The guest's bound sockets, by family and port (a socket that is gone
/// frees its port).
type Ports = BTreeMap<(u32, u16), Weak<RefCell<Socket>>>;
static PORTS: Global<Ports> = Global::new(BTreeMap::new());
/// Linux's ephemeral ports, which a bind to port 0 picks from.
const EPHEMERAL: Range<u16> = 32768..61000;
/// Where `free_port`'s next search starts.
static NEXT_PORT: Global<u16> = Global::new(EPHEMERAL.start);
/// Unix sockets bound to a path, by the socket file's inode.
static UNIX: Global<BTreeMap<u64, Weak<RefCell<Socket>>>> = Global::new(BTreeMap::new());

pub fn socket(domain: u64, ty: u64, protocol: u64) -> Result<u64> {
    let (family, flags) = (domain as u32, ty as u32);
    let ty = flags & 0xf;
    let host = match (family, ty) {
        // A Unix socket stays in the guest; a stream is all programs needed.
        (AF_UNIX, SOCK_STREAM) => None,
        (AF_INET | AF_INET6, SOCK_STREAM | SOCK_DGRAM) => {
            // If the host refuses the family, the socket reaches only the
            // guest's own loopback.
            match host::call(NET_SOCKET, ty, &[&family.to_le_bytes()]).0 {
                Ok(host) => Some(host as u32),
                Err(EAFNOSUPPORT) => None,
                Err(e) => return Err(e),
            }
        }
        // Unix datagrams, raw IP, netlink, other families.
        _ => {
            let e = match family {
                AF_UNIX => EOPNOTSUPP,
                AF_INET | AF_INET6 => EINVAL,
                _ => EAFNOSUPPORT,
            };
            host::missing(format_args!("socket({family}, {ty}, {protocol}) (errno {e})"));
            return Err(e);
        }
    };
    let socket = Rc::new(RefCell::new(Socket::new(ty, family, host)));
    let sockets = SOCKETS.get();
    sockets.retain(|s| s.strong_count() > 0);
    sockets.push(Rc::downgrade(&socket));
    install(socket, flags)
}

/// An fd for `socket`; `flags` may have SOCK_NONBLOCK and SOCK_CLOEXEC.
fn install(socket: SocketRef, flags: u32) -> Result<u64> {
    fd::install_node(fs::new_node(S_IFSOCK | 0o777, Kind::Socket(socket)), O_RDWR, flags)
}

/// An IPv4-mapped IPv6 address's first 12 bytes (::ffff:a.b.c.d).
const V4_MAPPED: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff];

/// What a sockaddr says, and whether it is the guest's own address: a
/// loopback address, or any address.
fn parse(addr: &[u8]) -> Result<(SocketAddr, bool)> {
    let addr = socket_addr(addr).ok_or(EAFNOSUPPORT)?;
    let ip = addr.ip().to_canonical();
    Ok((addr, ip.is_loopback() || ip.is_unspecified()))
}

/// Bind `socket` (whose fields are `s`) to `addr`, one of the guest's own;
/// port 0 picks a free one.
fn bind_to(socket: &SocketRef, s: &mut Socket, addr: &[u8]) -> Result<()> {
    if s.family == AF_UNIX {
        if abstract_name(addr) {
            return Err(EINVAL);
        }
        // A socket file at the path, which connects find the socket by.
        let (dir, name) = fs::resolve_parent(&fd::cwd(), unix_path(addr)?)?;
        let mode = S_IFSOCK | 0o777 & !fd::files().umask;
        let file = fs::insert(&dir, name, mode, Kind::File(fs::Data::default()));
        let file = file.map_err(|e| if e == EEXIST { EADDRINUSE } else { e })?;
        UNIX.get().insert(file.borrow().ino, Rc::downgrade(socket));
        s.local = Some([&addr[..2], unix_path(addr)?, b"\0"].concat());
        return Ok(());
    }
    let (at, own) = parse(addr)?;
    if !own {
        return Err(EADDRNOTAVAIL);
    }
    // Per family, as Linux keeps them when IPv6 is IPv6 only (Redis binds
    // 0.0.0.0 and [::] to one port).
    let ports = PORTS.get();
    let taken = |p: u16| ports.get(&(s.family, p)).is_some_and(|s| s.strong_count() > 0);
    let port = match at.port() {
        0 => free_port(taken)?,
        p if taken(p) => return Err(EADDRINUSE),
        p => p,
    };
    ports.insert((s.family, port), Rc::downgrade(socket));
    let mut local = addr.to_vec();
    local[SIN_PORT..SIN_PORT + 2].copy_from_slice(&port.to_be_bytes());
    s.local = Some(local);
    Ok(())
}

/// An ephemeral port not `taken`, for a bind to port 0: the next after the
/// last one picked, not the lowest, so a port bound and closed isn't picked
/// again at once (Jupyter finds free ports so, and wants each different).
fn free_port(taken: impl Fn(u16) -> bool) -> Result<u16> {
    let next = NEXT_PORT.get();
    let mut search = (*next..EPHEMERAL.end).chain(EPHEMERAL.start..*next);
    let port = search.find(|&p| !taken(p)).ok_or(EADDRINUSE)?;
    *next = if port + 1 == EPHEMERAL.end { EPHEMERAL.start } else { port + 1 };
    Ok(port)
}

/// Whether a sockaddr_un names an abstract socket (a leading NUL), which
/// there are none of: a bind fails (EINVAL), a connect is refused.
fn abstract_name(addr: &[u8]) -> bool {
    let named = addr.len() > 3 && addr[2] == 0;
    if named {
        host::missing(format_args!("abstract Unix socket names"));
    }
    named
}

/// A sockaddr_un's path (abstract names, with a leading NUL, aren't
/// supported).
fn unix_path(addr: &[u8]) -> Result<&[u8]> {
    if addr.len() > 110 || addr.get(..2) != Some(&UNNAMED) {
        return Err(EINVAL);
    }
    let path = &addr[2..];
    let path = &path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())];
    if path.is_empty() { Err(EINVAL) } else { Ok(path) }
}

/// Any address of `family`, port 0 (a Unix socket's: unnamed).
fn any(family: u32) -> Vec<u8> {
    let mut addr = match family {
        AF_UNIX => alloc::vec![0; 2],
        AF_INET => alloc::vec![0; 16],
        _ => alloc::vec![0; 28],
    };
    addr[..2].copy_from_slice(&(family as u16).to_le_bytes());
    addr
}

/// An fd's socket, and whether a call on it that would block fails
/// instead (O_NONBLOCK, or `flags`' MSG_DONTWAIT).
fn socket_of(fd: u64, flags: u64) -> Result<(SocketRef, bool)> {
    let file = fd::get(fd)?;
    let open = file.borrow();
    let nonblock = open.nonblock() || flags as u32 & MSG_DONTWAIT != 0;
    let Kind::Socket(socket) = &open.node.borrow().kind else { return Err(ENOTSOCK) };
    Ok((socket.clone(), nonblock))
}

/// An unnamed Unix socket's address: a socketpair's ends', or an unbound
/// client's.
const UNNAMED: [u8; 2] = (AF_UNIX as u16).to_le_bytes();

/// Two connected Unix sockets, each reading what the other writes:
/// SOCK_STREAM (node uses them for its children's stdio) or SOCK_SEQPACKET
/// (Rust's spawning).
pub fn socketpair(domain: u64, ty: u64, sv: u64) -> Result<u64> {
    let flags = ty as u32;
    let ty = flags & 0xf;
    if domain as u32 != AF_UNIX || !matches!(ty, SOCK_STREAM | SOCK_SEQPACKET) {
        return Err(EOPNOTSUPP);
    }
    let packets = ty == SOCK_SEQPACKET;
    let (a, b) = (Pipe::socket(packets), Pipe::socket(packets));
    for (i, (rx, tx)) in [(a.clone(), b.clone()), (b, a)].into_iter().enumerate() {
        let mut end = Socket::new(ty, AF_UNIX, None);
        end.peer = Some(UNNAMED.to_vec());
        end.stream = Some(Stream { rx: Some(rx), tx: Some(tx) });
        let fd = install(Rc::new(RefCell::new(end)), flags)?;
        user::write_struct(sv + 4 * i as u64, &(fd as u32));
    }
    Ok(0)
}

/// Connecting inside the guest is done at once, to a listener's queue;
/// outside, the VMM connects, a non-blocking socket's in the background
/// (`getsockopt`'s SO_ERROR asks how it went). Our own address with no
/// listener on the port goes to the VMM too, so to the host's.
pub fn connect(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.peer.is_some() && matches!(s.ty, SOCK_STREAM | SOCK_SEQPACKET) && !s.connecting {
        return Err(EISCONN);
    }
    let addr = user::bytes(addr, len as usize);
    if addr.get(..2) == Some(&(AF_UNSPEC as u16).to_le_bytes()) {
        // Dissolving the association (glibc's getaddrinfo does, to reuse a
        // socket); the next connect makes a new one.
        s.peer = None;
        s.connecting = false;
        return Ok(0);
    }
    if s.family == AF_UNIX {
        // No abstract name is bound, so none listens: refused, as Linux's
        // answer for one no one bound, after which libxcb tries the X
        // server's path.
        if abstract_name(addr) {
            return Err(ECONNREFUSED);
        }
        let file = fs::lookup(AT_FDCWD as u64, unix_path(addr)?, true)?;
        let listener = UNIX.get().get(&file.borrow().ino).and_then(Weak::upgrade);
        let listening = |l: &SocketRef| !Rc::ptr_eq(l, &socket) && l.borrow().queue.is_some();
        let listener = listener.filter(listening).ok_or(ECONNREFUSED)?;
        join(&mut s, &listener);
        s.peer = Some(addr.to_vec());
        return Ok(0);
    }
    let (at, own) = parse(addr)?;
    // An IPv4 address reaches an IPv4 listener, or else an IPv6 one, which
    // takes IPv4 connections too (as Linux's do unless IPv6 only).
    let ports = PORTS.get();
    let listener = [AF_INET, AF_INET6]
        .iter()
        .filter(|&&f| f == AF_INET6 || at.is_ipv4())
        .find_map(|&f| ports.get(&(f, at.port())).and_then(Weak::upgrade))
        .filter(|l| own && !Rc::ptr_eq(l, &socket) && l.borrow().queue.is_some());
    match listener {
        Some(listener) => {
            if s.local.is_none() {
                // At the address it connects to, as Linux picks the source.
                let mut local = addr.to_vec();
                local[SIN_PORT..SIN_PORT + 2].fill(0);
                bind_to(&socket, &mut s, &local)?;
            }
            // Bound to any address: it is from the one it reaches, as
            // Linux picks it (Redis lets only loopback peers in).
            let ip = if s.family == AF_INET {
                SIN_ADDR..SIN_ADDR + 4
            } else {
                SIN6_ADDR..SIN6_ADDR + 16
            };
            if let Some(local) = &mut s.local
                && local.get(ip.clone()).is_some_and(|b| b.iter().all(|&b| b == 0))
                && addr.len() >= ip.end
                && local[..2] == addr[..2]
            {
                local[ip.clone()].copy_from_slice(&addr[ip]);
            }
            join(&mut s, &listener);
        }
        None => {
            let none = if own { ECONNREFUSED } else { ENETUNREACH };
            let host = s.host_socket.ok_or(none)?;
            let r = host::call(NET_CONNECT, host, &[&(nonblock as u32).to_le_bytes(), addr]).0;
            // A non-blocking socket's goes on: its poll says when it is
            // done, SO_ERROR how (requests' connect timeouts wait so).
            s.connecting = matches!(r, Err(EINPROGRESS | EALREADY));
            s.peer = s.connecting.then(|| addr.to_vec());
            r?;
        }
    }
    s.peer = Some(addr.to_vec());
    Ok(0)
}

/// Connect `s` to `listener`: two pipes, one each way, and the server's
/// end in the listener's queue for `accept`. A Unix socket's carry
/// messages, as a socketpair's, so files pass (Python's multiprocessing
/// forkserver passes fds so), and credentials once connected with
/// SO_PASSCRED (`setsockopt`).
fn join(s: &mut Socket, listener: &SocketRef) {
    let pipe = || match s.family {
        AF_UNIX => Pipe::socket(false),
        _ => Pipe::new(),
    };
    let (to_server, to_client) = (pipe(), pipe());
    s.stream = Some(Stream { rx: Some(to_client.clone()), tx: Some(to_server.clone()) });
    let mut l = listener.borrow_mut();
    let mut server = Socket::new(s.ty, s.family, None);
    (server.local, server.peer) =
        (l.local.clone(), Some(s.local.clone().unwrap_or(UNNAMED.to_vec())));
    server.stream = Some(Stream { rx: Some(to_server), tx: Some(to_client) });
    l.queue.as_mut().unwrap().push_back(Rc::new(RefCell::new(server)));
    crate::proc::notify();
}

/// Only to the guest's own addresses (binding to any address and port 0,
/// as resolvers do before sending, is what the host does anyway).
pub fn bind(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.local.is_some() {
        return Err(EINVAL);
    }
    bind_to(&socket, &mut s, user::bytes(addr, len as usize))?;
    Ok(0)
}

pub fn listen(fd: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.ty != SOCK_STREAM {
        return Err(EOPNOTSUPP);
    }
    if s.local.is_none() && s.family != AF_UNIX {
        let any = any(s.family);
        bind_to(&socket, &mut s, &any)?;
    }
    s.queue.get_or_insert_default();
    Ok(0)
}

pub fn accept4(fd: u64, addr: u64, addr_len: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, 0)?;
    let conn = (socket.borrow_mut().queue.as_mut().ok_or(EINVAL)?)
        .pop_front()
        .ok_or(would_block(nonblock))?;
    if addr != 0 {
        write_addr(conn.borrow().peer.as_deref().unwrap_or_default(), addr, addr_len);
    }
    install(conn, flags as u32)
}

/// A receive: the bytes, who sent them, and what came with them; a peek
/// (MSG_PEEK) leaves the bytes for the next: wget reads a response's head
/// so, and Chromium and chromedriver peek over loopback.
pub fn recv(socket: &SocketRef, out: &mut [u8], nonblock: bool, peek: bool) -> Result<Received> {
    let mut s = socket.borrow_mut();
    if let Some(stream) = &s.stream {
        // An unnamed sender's address is empty, as Linux gives it.
        let from = s.peer.clone().filter(|p| p[..] != UNNAMED).unwrap_or_default();
        let (n, passed) = if peek {
            (stream.peek(out, nonblock)?, Default::default())
        } else {
            stream.recv(out, nonblock)?
        };
        return Ok(Received { len: n as u64, from, passed });
    }
    if let Some(e) = s.error.take() {
        return Err(e);
    }
    let host = s.host_socket.ok_or(ENOTCONN)?;
    let mut got = 0;
    let mut from = Vec::new();
    // A stream's receive takes all there is, up to `out`, as Linux's:
    // edge-triggered readers (tokio) take a short read as drained, so the
    // VMM's per-call limit mustn't cut it short. A datagram is one call.
    loop {
        let max = (out.len() - got).min(IO_BUF_SIZE - ANSWER_HEAD - NET_RECV_HEAD);
        let flags = if peek { MSG_PEEK } else { 0 };
        let asked: [&[u8]; 2] = [&(max as u32).to_le_bytes(), &flags.to_le_bytes()];
        let (n, data) = match host::call(NET_RECV, host, &asked) {
            (Ok(n), data) => (n, data),
            (Err(EAGAIN), _) if got == 0 => {
                // Only a non-blocking receive makes an event: two blocked
                // receivers would wake each other forever.
                if nonblock {
                    crate::proc::notify();
                }
                s.awaited |= POLLIN;
                return Err(would_block(nonblock));
            }
            (Err(EAGAIN), _) => break,
            (Err(e), _) if got == 0 => return Err(e),
            // An error after data: return the data now and the error on the
            // next receive, as Linux does.
            (Err(e), _) => {
                s.error = Some(e);
                break;
            }
        };
        let (addr, bytes) = data.split_at(NET_RECV_HEAD);
        out[got..got + n].copy_from_slice(&bytes[..n]);
        got += n;
        let addr_len = u32::from_le_bytes(*addr.first_chunk().unwrap()) as usize;
        from = addr[4..4 + addr_len].to_vec();
        // Another peek would see the same bytes again.
        if n < max || got == out.len() || s.ty != SOCK_STREAM || peek {
            break;
        }
    }
    // Read dry: what comes next is a new edge for EPOLLET, even before the
    // next epoll_wait looks (as on Linux). A peek leaves the bytes there.
    if got < out.len() && !peek {
        crate::proc::notify();
    }
    Ok(Received { len: got as u64, from, passed: Default::default() })
}

/// What a read would get now from an in-guest stream (FIONREAD); None
/// for a host socket.
pub fn waiting(socket: &SocketRef) -> Option<usize> {
    socket.borrow().stream.as_ref().map(Stream::waiting)
}

/// How much a send may put in now (the in-guest stream's room).
pub fn room(socket: &SocketRef) -> usize {
    socket.borrow().stream.as_ref().map_or(usize::MAX, Stream::room)
}

/// A send, to `to` if not empty, or else to the peer.
fn send(
    socket: &SocketRef,
    bytes: &[u8],
    to: &[u8],
    files: Vec<FileRef>,
    nonblock: bool,
) -> Result<u64> {
    let mut s = socket.borrow_mut();
    if let Some(stream) = &s.stream {
        return stream.send(bytes, files, nonblock).map(|n| n as u64);
    }
    let host = s.host_socket.ok_or(if to.is_empty() { ENOTCONN } else { ENETUNREACH })?;
    let room = IO_BUF_SIZE - REQUEST_HEAD - 4 - to.len();
    let bytes = &bytes[..bytes.len().min(room)];
    let to_len = (to.len() as u32).to_le_bytes();
    match host::call(NET_SEND, host, &[&to_len, to, bytes]).0 {
        Err(EAGAIN) => {
            s.awaited |= POLLOUT;
            Err(would_block(nonblock))
        }
        r => r.map(|n| n as u64),
    }
}

/// A send (`send`), and SIGPIPE if the reader is gone, unless `flags` has
/// MSG_NOSIGNAL.
pub fn send_to(
    socket: &SocketRef,
    nonblock: bool,
    bytes: &[u8],
    to: &[u8],
    files: Vec<FileRef>,
    flags: u64,
) -> Result<u64> {
    let sent = send(socket, bytes, to, files, nonblock);
    if flags as u32 & MSG_NOSIGNAL != 0 { sent } else { crate::signal::sigpipe(sent) }
}

/// A receive's bytes (`len`, in the buffer given), who sent them, and
/// what was passed with them.
pub struct Received {
    pub len: u64,
    from: Vec<u8>,
    passed: fs::pipe::Passed,
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let bytes = user::bytes(buf, len as usize);
    let to = user::bytes(addr, addr_len as usize);
    send_to(&socket, nonblock, bytes, to, Vec::new(), flags)
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let peek = flags as u32 & MSG_PEEK != 0;
    let received = recv(&socket, user::bytes_mut(buf, len as usize), nonblock, peek)?;
    if addr != 0 {
        write_addr(&received.from, addr, addr_len);
    }
    Ok(received.len)
}

/// Write a sockaddr (or an option's value) for a caller with room for
/// `*addr_len` bytes, as Linux does: truncated if need be, and `*addr_len`
/// set to its full length.
fn write_addr(sockaddr: &[u8], addr: u64, addr_len: u64) {
    let room = user::read_struct::<u32>(addr_len) as usize;
    let n = room.min(sockaddr.len());
    user::bytes_mut(addr, n).copy_from_slice(&sockaddr[..n]);
    user::write_struct(addr_len, &(sockaddr.len() as u32));
}

pub fn getpeername(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    // Connecting isn't connected, as Linux's SYN_SENT.
    let name = s.peer.clone().filter(|_| !s.connecting).ok_or(ENOTCONN)?;
    write_addr(&name, addr, addr_len);
    Ok(0)
}

/// Where bound, or else (the host's business) any address, port 0, in
/// the peer's form: an IPv6 socket connected to an IPv4 address has an
/// IPv4-mapped one (glibc's getaddrinfo asserts it, sorting addresses).
pub fn getsockname(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let local = s.local.clone().unwrap_or_else(|| {
        let mut local = any(s.family);
        // A dual-stack socket takes IPv4 peers as sockaddr_in or mapped.
        let v4 = |a: &[u8]| {
            a.get(..2) == Some(&(AF_INET as u16).to_le_bytes())
                || a.get(SIN6_ADDR..SIN6_ADDR + 12) == Some(&V4_MAPPED)
        };
        if s.family == AF_INET6 && s.peer.as_deref().is_some_and(v4) {
            local[SIN6_ADDR..SIN6_ADDR + 12].copy_from_slice(&V4_MAPPED);
        }
        local
    });
    write_addr(&local, addr, addr_len);
    Ok(0)
}

pub fn shutdown(fd: u64, how: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if let Some(stream) = &mut s.stream {
        // Closing a direction is dropping that half of the stream.
        let read = how as u32 != SHUT_WR;
        let write = how as u32 != SHUT_RD;
        drop(Stream { rx: stream.rx.take_if(|_| read), tx: stream.tx.take_if(|_| write) });
    } else {
        let host = s.host_socket.ok_or(ENOTCONN)?;
        host::call(NET_SHUTDOWN, host, &[&(how as u32).to_le_bytes()]).0?;
    }
    Ok(0)
}

/// Options are kept, for getsockopt to read back, and change nothing (the
/// host socket keeps its defaults) but SO_PASSCRED on a connected Unix
/// socket: its reads then come with the sender's credentials (Chrome sets
/// it on a socketpair, and finds a zygote child's pid so).
pub fn setsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if len >= 4 {
        let key = (level as u32, name as u32);
        let value = user::read_struct::<u32>(val);
        if key == (SOL_SOCKET, SO_PASSCRED) {
            match s.stream.as_ref().and_then(|stream| stream.rx.as_ref()) {
                Some(rx) => rx.borrow_mut().passcred = value != 0,
                None => host::missing(format_args!("SO_PASSCRED before connecting (no effect)")),
            }
        }
        s.options.insert(key, value);
    }
    Ok(0)
}

/// SO_TYPE is the type; SO_ERROR how a non-blocking connect went (else
/// none); any other option reads as set, or 0.
pub fn getsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let key = (level as u32, name as u32);
    if key == (SOL_SOCKET, SO_ERROR) && socket.borrow().connecting {
        let mut s = socket.borrow_mut();
        // Connecting again asks how it went: done, going on, or failed (and
        // then not connected).
        let peer = s.peer.take().unwrap();
        let r = host::call(NET_CONNECT, s.host_socket.unwrap(), &[&1u32.to_le_bytes(), &peer]).0;
        s.connecting = matches!(r, Err(EALREADY | EINPROGRESS));
        let error = match r {
            Ok(_) | Err(EISCONN) | Err(EALREADY | EINPROGRESS) => 0,
            Err(e) => e,
        };
        if error == 0 {
            s.peer = Some(peer);
        }
        write_addr(&error.to_le_bytes(), val, len);
        return Ok(0);
    }
    // The peer's credentials: the caller's own, one user's sandbox's
    // (tmux's server lets in a client of its own uid).
    if key == (SOL_SOCKET, SO_PEERCRED) {
        let c = crate::proc::cred::current();
        write_addr(&[c.pid, c.uid, c.gid].map(u32::to_le_bytes).concat(), val, len);
        return Ok(0);
    }
    let s = socket.borrow();
    let value = match key {
        (SOL_SOCKET, SO_TYPE) => s.ty,
        _ => s.options.get(&key).copied().unwrap_or(0),
    };
    write_addr(&value.to_le_bytes(), val, len);
    Ok(0)
}

/// Whether `socket` can be read (or accepted from), and written, now.
pub fn ready(socket: &SocketRef) -> (bool, bool) {
    let s = socket.borrow();
    let host = match (&s.stream, &s.queue, s.host_socket) {
        (Some(stream), ..) => return stream.ready(),
        (_, Some(queue), _) => return (!queue.is_empty(), false),
        (.., Some(host)) => host,
        _ => return (false, false),
    };
    drop(s);
    let no_wait = 0u64.to_le_bytes();
    let want = [&no_wait[..], &host.to_le_bytes(), &(POLLIN | POLLOUT).to_le_bytes()];
    let (_, events) = host::call(NET_WAIT, 0, &want);
    let events = ready_for(u32::from_le_bytes(*events.first_chunk().unwrap()));
    socket.borrow_mut().awaited = (POLLIN | POLLOUT) & !events;
    (events & POLLIN != 0, events & POLLOUT != 0)
}

/// What the VMM said a socket is ready for: an error or a hangup is for
/// whoever reads or writes to find.
fn ready_for(events: u32) -> u32 {
    if events & (POLLERR | POLLHUP) == 0 { events } else { POLLIN | POLLOUT }
}

/// When no thread can run: wait until a socket a program found not ready
/// is ready, or `timeout` ns (if any) pass. Returns how long that took, or
/// None if no socket awaits anything.
pub fn wait(timeout: Option<u64>) -> Option<u64> {
    let awaited: Vec<(SocketRef, u32, u32)> = (SOCKETS.get().iter())
        .filter_map(Weak::upgrade)
        .filter_map(|socket| {
            let s = socket.borrow();
            let (host, events) = (s.host_socket, s.awaited);
            drop(s);
            (events != 0).then_some((socket, host?, events))
        })
        .collect();
    if awaited.is_empty() {
        return None;
    }
    let mut data = timeout.unwrap_or(u64::MAX).to_le_bytes().to_vec();
    for (_, host, events) in &awaited {
        data.extend(host.to_le_bytes());
        data.extend(events.to_le_bytes());
    }
    let (passed, events) = host::call(NET_WAIT, 0, &[&data]);
    let passed = passed.expect("the VMM can't wait for the network") as u64;
    let mut ready = false;
    for ((socket, ..), e) in awaited.iter().zip(events.as_chunks::<4>().0) {
        let e = ready_for(u32::from_le_bytes(*e));
        socket.borrow_mut().awaited &= !e;
        ready |= e != 0;
    }
    if ready {
        crate::proc::notify();
    }
    Some(passed)
}
