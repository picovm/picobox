//! Sockets. The guest has no network stack: an internet socket is a host
//! socket the VMM holds, and the host's TCP/IP does the protocol
//! (`host.rs`). A stream's connection to a listener at the guest's own
//! address stays inside it, as a container's localhost does, and so do
//! Unix sockets and socketpairs (`local.rs`): each such connection is a
//! pair of pipes.
//! We keep what programs see (the fd, the addresses, readiness), so poll
//! and epoll work as for any file.
//!
//! Each syscall here takes its arguments, then matches on the socket's
//! `State`; `addr` (below) reads and writes the addresses, and `msg.rs` has
//! the calls that take a struct msghdr.

pub mod host;
mod local;
pub mod msg;

use crate::file::FileRef;
use crate::fs::pipe::Stream;
use crate::fs::{self, Kind};
use crate::{Result, fd, user, would_block};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use host::HostSocket;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, AF_UNSPEC, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK,
    SHUT_RD, SHUT_RDWR, SHUT_WR, SO_ERROR, SO_PASSCRED, SO_PEERCRED, SO_TYPE, SOCK_DGRAM,
    SOCK_SEQPACKET, SOCK_STREAM, SOL_SOCKET,
};

pub struct Socket {
    /// SOCK_STREAM, SOCK_DGRAM, or SOCK_SEQPACKET (a socketpair's).
    ty: u32,
    family: u32,
    /// Its own address, once bound.
    local: Option<Vec<u8>>,
    state: State,
    /// Options set, by level and name: they change nothing here, but read
    /// back as set (gRPC checks TCP_NODELAY so).
    options: BTreeMap<(u32, u32), u32>,
}

enum State {
    /// Inside the guest, neither listening nor connected: where a Unix
    /// socket starts, and an internet one whose family the host refuses.
    Unconnected,
    /// Connections waiting for `accept`.
    Listening(VecDeque<SocketRef>),
    /// Connected inside the guest (`local.rs`), to `peer`.
    Connected { stream: Stream, peer: Vec<u8> },
    /// The VMM's socket: where an internet socket starts. It is closed
    /// once the socket listens or connects inside the guest instead.
    Host(HostSocket),
}

pub type SocketRef = Rc<RefCell<Socket>>;

/// The type's bits in `socket`'s and `socketpair`'s type argument; the
/// rest are SOCK_NONBLOCK and SOCK_CLOEXEC.
const TYPE_MASK: u32 = 0xf;

impl Socket {
    fn new(ty: u32, family: u32, state: State) -> Socket {
        Socket { ty, family, local: None, state, options: BTreeMap::new() }
    }

    /// The peer's address, once connected (or connecting).
    fn peer(&self) -> Option<&[u8]> {
        match &self.state {
            State::Connected { peer, .. } => Some(peer),
            State::Host(host) => host.peer(),
            _ => None,
        }
    }
}

pub fn socket(domain: u64, type_and_flags: u64, protocol: u64) -> Result<u64> {
    let family = domain as u32;
    let flags = type_and_flags as u32;
    let ty = flags & TYPE_MASK;
    let state = match (family, ty) {
        // A Unix socket stays in the guest; a stream is all programs needed.
        (AF_UNIX, SOCK_STREAM) => State::Unconnected,
        // If the host refuses the family, the socket reaches only the
        // guest's own loopback.
        (AF_INET | AF_INET6, SOCK_STREAM | SOCK_DGRAM) => {
            HostSocket::open(family, ty)?.map_or(State::Unconnected, State::Host)
        }
        // Unix datagrams, raw IP, netlink, other families.
        _ => {
            let e = match family {
                AF_UNIX => EOPNOTSUPP,
                AF_INET | AF_INET6 => EINVAL,
                // So getifaddrs fails with EINVAL, which ZeroMQ's bind (a
                // Jupyter kernel's) takes for no interfaces, as on WSL 1;
                // EAFNOSUPPORT, for a family Linux lacks, it aborts on.
                AF_NETLINK => EINVAL,
                _ => EAFNOSUPPORT,
            };
            crate::host::missing(format_args!("socket({family}, {ty}, {protocol}) (errno {e})"));
            return Err(e);
        }
    };
    let socket = Rc::new(RefCell::new(Socket::new(ty, family, state)));
    if let State::Host(_) = socket.borrow().state {
        host::track(&socket);
    }
    install(socket, flags)
}

/// Two connected Unix sockets: SOCK_STREAM (node uses them for its
/// children's stdio) or SOCK_SEQPACKET (Rust's spawning).
pub fn socketpair(domain: u64, type_and_flags: u64, sv: u64) -> Result<u64> {
    let flags = type_and_flags as u32;
    let ty = flags & TYPE_MASK;
    if domain as u32 != AF_UNIX || !matches!(ty, SOCK_STREAM | SOCK_SEQPACKET) {
        return Err(EOPNOTSUPP);
    }
    for (i, end) in local::pair(ty).into_iter().enumerate() {
        let fd = install(Rc::new(RefCell::new(end)), flags)?;
        user::write_struct(sv + 4 * i as u64, &(fd as u32))?;
    }
    Ok(0)
}

/// To one of the guest's own addresses, kept here: a host socket's bind
/// never reaches the VMM (binding to any address and port 0, as resolvers
/// do before sending, is what the host does anyway).
pub fn bind(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.local.is_some() {
        return Err(EINVAL);
    }
    local::bind(&socket, &mut s, user::bytes(addr, len as usize)?)?;
    Ok(0)
}

/// Listening is inside the guest: a host socket is closed. Listening
/// again keeps the queue.
pub fn listen(fd: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.ty != SOCK_STREAM {
        return Err(EOPNOTSUPP);
    }
    match s.state {
        State::Listening(_) => return Ok(0),
        State::Connected { .. } => return Err(EINVAL),
        State::Unconnected | State::Host(_) => {}
    }
    // A free port, which connects find the listener by.
    if s.local.is_none() && s.family != AF_UNIX {
        let any = addr::any(s.family);
        local::bind(&socket, &mut s, &any)?;
    }
    // Replacing a host socket closes it.
    s.state = State::Listening(VecDeque::new());
    Ok(0)
}

pub fn accept4(fd: u64, addr: u64, addr_len: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    let State::Listening(queue) = &mut s.state else { return Err(EINVAL) };
    let conn = queue.pop_front().ok_or(would_block(nonblock))?;
    if addr != 0 {
        addr::write_with_len(conn.borrow().peer().unwrap_or_default(), addr, addr_len)?;
    }
    install(conn, flags as u32)
}

/// Connecting inside the guest is done at once, to a listener's queue;
/// outside, the VMM connects (`HostSocket::connect`). A stream to our own
/// address with no listener on the port goes to the VMM too, so to the
/// host's.
pub fn connect(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    match &s.state {
        State::Connected { .. } => return Err(EISCONN),
        State::Host(host) if host.connected_stream() => return Err(EISCONN),
        State::Listening(_) => return Err(EINVAL),
        _ => {}
    }
    let addr = user::bytes(addr, len as usize)?;
    if addr::of_family(addr, AF_UNSPEC) {
        // Dissolving the association (glibc's getaddrinfo does, to reuse a
        // socket); the next connect makes a new one.
        if let State::Host(host) = &mut s.state {
            host.disconnect();
        }
        return Ok(0);
    }
    if s.family == AF_UNIX {
        let listener = local::unix_listener(&socket, addr)?;
        local::connect(&socket, &mut s, &listener, addr)?;
        return Ok(0);
    }
    let at = addr::parse(addr)?;
    let own = addr::is_own(at);
    // Only a stream has a listener to reach (a datagram goes to the host).
    if own
        && s.ty == SOCK_STREAM
        && let Some(listener) = local::port_listener(&socket, at)
    {
        local::connect(&socket, &mut s, &listener, addr)?;
        return Ok(0);
    }
    match &mut s.state {
        State::Host(host) => host.connect(addr, nonblock),
        _ => Err(if own { ECONNREFUSED } else { ENETUNREACH }),
    }
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let bytes = user::bytes(buf, len as usize)?;
    let to = user::bytes(addr, addr_len as usize)?;
    send_to(&socket, nonblock, bytes, to, Vec::new(), flags)
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let peek = flags as u32 & MSG_PEEK != 0;
    let received = recv(&socket, user::bytes_mut(buf, len as usize)?, nonblock, peek)?;
    if addr != 0 {
        addr::write_with_len(&received.from, addr, addr_len)?;
    }
    Ok(received.len)
}

pub fn shutdown(fd: u64, how: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let how = how as u32;
    match &mut socket.borrow_mut().state {
        // Closing a direction is dropping that half of the stream: as a
        // Stream of its own, whose drop counts that end closed.
        State::Connected { stream, .. } => {
            let closes_read = matches!(how, SHUT_RD | SHUT_RDWR);
            let closes_write = matches!(how, SHUT_WR | SHUT_RDWR);
            let rx = if closes_read { stream.rx.take() } else { None };
            let tx = if closes_write { stream.tx.take() } else { None };
            drop(Stream { rx, tx });
        }
        State::Host(host) => host.shutdown(how)?,
        _ => return Err(ENOTCONN),
    }
    Ok(0)
}

/// Where bound, or else any address (`addr::unbound`).
pub fn getsockname(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let name = s.local.clone().unwrap_or_else(|| addr::unbound(s.family, s.peer()));
    addr::write_with_len(&name, addr, addr_len)?;
    Ok(0)
}

pub fn getpeername(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let name = match &s.state {
        State::Connected { peer, .. } => Some(&peer[..]),
        State::Host(host) => host.connected_peer(),
        _ => None,
    };
    addr::write_with_len(name.ok_or(ENOTCONN)?, addr, addr_len)?;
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
        let value = user::read_struct::<u32>(val)?;
        if key == (SOL_SOCKET, SO_PASSCRED) {
            if let State::Connected { stream: Stream { rx: Some(rx), .. }, .. } = &s.state {
                rx.borrow_mut().passcred = value != 0;
            } else {
                crate::host::missing(format_args!("SO_PASSCRED before connecting (no effect)"));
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
    let mut s = socket.borrow_mut();
    let key = (level as u32, name as u32);
    let value = match key {
        (SOL_SOCKET, SO_ERROR) => match &mut s.state {
            State::Host(host) => host.connect_error(),
            _ => 0,
        },
        // The peer's credentials: the caller's own, one user's sandbox's
        // (dbus-daemon reads the client's pid and uid by it).
        (SOL_SOCKET, SO_PEERCRED) => {
            let c = crate::proc::cred::current();
            addr::write_with_len(&[c.pid, c.uid, c.gid].map(u32::to_le_bytes).concat(), val, len)?;
            return Ok(0);
        }
        (SOL_SOCKET, SO_TYPE) => s.ty,
        _ => s.options.get(&key).copied().unwrap_or(0),
    };
    addr::write_with_len(&value.to_le_bytes(), val, len)?;
    Ok(0)
}

// What the file calls (`fs/file.rs`, `fs/fd.rs`, `fs/poll.rs`) and
// `msg.rs` use: sockets as files.

/// A send, to `to` if not empty, or else to the peer, and SIGPIPE if the
/// reader is gone, unless `flags` has MSG_NOSIGNAL.
pub fn send_to(
    socket: &SocketRef,
    nonblock: bool,
    bytes: &[u8],
    to: &[u8],
    files: Vec<FileRef>,
    flags: u64,
) -> Result<u64> {
    let sent = match &mut socket.borrow_mut().state {
        State::Connected { stream, .. } => stream.send(bytes, files, nonblock).map(|n| n as u64),
        State::Host(host) => host.send(bytes, to, nonblock),
        _ => Err(if to.is_empty() { ENOTCONN } else { ENETUNREACH }),
    };
    if flags as u32 & MSG_NOSIGNAL != 0 { sent } else { crate::signal::sigpipe(sent) }
}

/// A receive: the bytes, who sent them, and what came with them; a peek
/// (MSG_PEEK) leaves the bytes for the next: wget reads a response's head
/// so, and Chromium and chromedriver peek over loopback.
pub fn recv(socket: &SocketRef, out: &mut [u8], nonblock: bool, peek: bool) -> Result<Received> {
    match &mut socket.borrow_mut().state {
        State::Connected { stream, peer } => {
            // An unnamed sender's address is empty, as Linux gives it.
            let from = if *peer == addr::UNNAMED { Vec::new() } else { peer.clone() };
            let (n, passed) = if peek {
                (stream.peek(out, nonblock)?, Default::default())
            } else {
                stream.recv(out, nonblock)?
            };
            Ok(Received { len: n as u64, from, passed })
        }
        State::Host(host) => host.recv(out, nonblock, peek),
        _ => Err(ENOTCONN),
    }
}

/// A receive's bytes (`len`, in the buffer given), who sent them, and
/// what was passed with them.
pub struct Received {
    pub len: u64,
    from: Vec<u8>,
    passed: fs::pipe::Passed,
}

/// What a read would get now (FIONREAD), from a socket connected inside
/// the guest; None for any other.
pub fn waiting(socket: &SocketRef) -> Option<usize> {
    match &socket.borrow().state {
        State::Connected { stream, .. } => Some(stream.waiting()),
        _ => None,
    }
}

/// How much a send may put in now (the in-guest stream's room).
pub fn room(socket: &SocketRef) -> usize {
    match &socket.borrow().state {
        State::Connected { stream, .. } => stream.room(),
        _ => usize::MAX,
    }
}

/// Whether `socket` can be read (or accepted from), and written, now.
pub fn ready(socket: &SocketRef) -> (bool, bool) {
    match &mut socket.borrow_mut().state {
        State::Connected { stream, .. } => stream.ready(),
        State::Listening(queue) => (!queue.is_empty(), false),
        State::Host(host) => host.ready(),
        State::Unconnected => (false, false),
    }
}

/// An fd for `socket`; `flags` may have SOCK_NONBLOCK and SOCK_CLOEXEC.
fn install(socket: SocketRef, flags: u32) -> Result<u64> {
    fd::install_node(fs::new_node(S_IFSOCK | 0o777, Kind::Socket(socket)), O_RDWR, flags)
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

mod addr {
    //! Socket addresses as programs give and get them: a sockaddr_in's,
    //! sockaddr_in6's, or sockaddr_un's parts read, and one written back.

    use crate::{Result, host, user};
    use alloc::vec::Vec;
    use core::mem::offset_of;
    use core::net::SocketAddr;
    use linux_raw_sys::errno::*;
    use linux_raw_sys::net::{
        AF_INET, AF_INET6, AF_UNIX, in_addr, in6_addr, sockaddr_in, sockaddr_in6, sockaddr_un,
    };
    use worldline_abi::{SIN_ADDR, SIN_PORT, SIN6_ADDR, socket_addr};

    /// Every sockaddr starts with its family, in this many bytes.
    const FAMILY_LEN: usize = 2;
    /// Where a sockaddr_un's path starts (right after the family).
    const SUN_PATH: usize = offset_of!(sockaddr_un, sun_path);

    /// An IPv4-mapped IPv6 address's first 12 bytes (::ffff:a.b.c.d).
    const V4_MAPPED: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff];

    /// An unnamed Unix socket's address: a socketpair's ends', or an unbound
    /// client's.
    pub const UNNAMED: [u8; 2] = (AF_UNIX as u16).to_le_bytes();

    /// Whether `addr` is of `family` (AF_*).
    pub fn of_family(addr: &[u8], family: u32) -> bool {
        addr.get(..FAMILY_LEN) == Some(&(family as u16).to_le_bytes())
    }

    /// What an internet sockaddr says.
    pub fn parse(addr: &[u8]) -> Result<SocketAddr> {
        socket_addr(addr).ok_or(EAFNOSUPPORT)
    }

    /// Whether `at` is the guest's own address: a loopback address, or any
    /// address.
    pub fn is_own(at: SocketAddr) -> bool {
        let ip = at.ip().to_canonical();
        ip.is_loopback() || ip.is_unspecified()
    }

    /// `addr` (a sockaddr_in or sockaddr_in6) at `port`.
    pub fn with_port(addr: &[u8], port: u16) -> Vec<u8> {
        let mut addr = addr.to_vec();
        addr[SIN_PORT..SIN_PORT + 2].copy_from_slice(&port.to_be_bytes());
        addr
    }

    /// A socket bound to any address (`local`) and connected to `to` is from
    /// then on bound to the address it reached, as Linux picks the source
    /// (Redis lets only loopback peers in).
    pub fn fill_unspecified_ip(local: &mut [u8], to: &[u8]) {
        let ip = if of_family(local, AF_INET) {
            SIN_ADDR..SIN_ADDR + size_of::<in_addr>()
        } else {
            SIN6_ADDR..SIN6_ADDR + size_of::<in6_addr>()
        };
        let unspecified = local[ip.clone()].iter().all(|&b| b == 0);
        let same_family = local[..FAMILY_LEN] == to[..FAMILY_LEN];
        if unspecified && same_family && to.len() >= ip.end {
            local[ip.clone()].copy_from_slice(&to[ip]);
        }
    }

    /// Whether a sockaddr_un names an abstract socket (a NUL, then the name),
    /// which there are none of: a bind fails (EINVAL), a connect is refused.
    /// Logged as missing.
    pub fn abstract_name(addr: &[u8]) -> bool {
        let named = addr.len() > SUN_PATH + 1 && addr[SUN_PATH] == 0;
        if named {
            host::missing(format_args!("abstract Unix socket names"));
        }
        named
    }

    /// A sockaddr_un's path (abstract names, with a leading NUL, aren't
    /// supported).
    pub fn unix_path(addr: &[u8]) -> Result<&[u8]> {
        if addr.len() > size_of::<sockaddr_un>() || !of_family(addr, AF_UNIX) {
            return Err(EINVAL);
        }
        let path = &addr[SUN_PATH..];
        let path = &path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())];
        if path.is_empty() { Err(EINVAL) } else { Ok(path) }
    }

    /// Any address of `family`, port 0 (a Unix socket's: unnamed).
    pub fn any(family: u32) -> Vec<u8> {
        let mut addr = match family {
            AF_UNIX => alloc::vec![0; FAMILY_LEN],
            AF_INET => alloc::vec![0; size_of::<sockaddr_in>()],
            _ => alloc::vec![0; size_of::<sockaddr_in6>()],
        };
        addr[..FAMILY_LEN].copy_from_slice(&(family as u16).to_le_bytes());
        addr
    }

    /// The name of a socket of `family` not bound (the host's business): any
    /// address, port 0, in the form of its peer's, if any: an IPv6 socket
    /// connected to an IPv4 address has an IPv4-mapped one (glibc's
    /// getaddrinfo asserts it, sorting addresses).
    pub fn unbound(family: u32, peer: Option<&[u8]>) -> Vec<u8> {
        let mut name = any(family);
        let mapped = SIN6_ADDR..SIN6_ADDR + V4_MAPPED.len();
        // A dual-stack socket takes IPv4 peers as sockaddr_in or mapped.
        let is_v4_peer =
            |a: &[u8]| of_family(a, AF_INET) || a.get(mapped.clone()) == Some(&V4_MAPPED);
        if family == AF_INET6 && peer.is_some_and(is_v4_peer) {
            name[mapped].copy_from_slice(&V4_MAPPED);
        }
        name
    }

    /// Write `bytes` (a sockaddr, or an option's value) to the program's `buf`,
    /// which has room for `*len` bytes, as Linux does: truncated if need be,
    /// and `*len` set to the full length.
    pub fn write_with_len(bytes: &[u8], buf: u64, len: u64) -> Result<()> {
        let room = user::read_struct::<u32>(len)? as usize;
        let n = room.min(bytes.len());
        user::bytes_mut(buf, n)?.copy_from_slice(&bytes[..n]);
        user::write_struct(len, &(bytes.len() as u32))
    }
}
