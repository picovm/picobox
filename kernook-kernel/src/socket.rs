//! Sockets. The guest has no network stack: an internet socket is a host
//! socket the VMM holds, and the host's TCP/IP does the protocol
//! (`net.rs`). A stream's connection to a listener at the guest's own
//! address stays inside it, as a container's localhost does, and so do
//! Unix sockets and socketpairs (below): each such connection is a pair
//! of pipes.
//! We keep what programs see (the fd, the addresses, readiness), so poll
//! and epoll work as for any file.
//!
//! Each syscall here takes its arguments, then matches on the socket's
//! `State`; then sockets as files, connections inside the guest, the calls
//! that take a struct msghdr, and the addresses' reading and writing.
//!
//! Sections, in order:
//! - Sockets: `Socket` and its `State`.
//! - The socket syscalls.
//! - Sockets as files: send, receive, readiness.
//! - Connections inside the guest: loopback, Unix sockets, socketpairs.
//! - Messages: `sendmsg`, `sendmmsg`, `recvmsg`, and control messages.
//! - Addresses: socket addresses read and written back.
//! - Route netlink: the canned dumps.
use crate::file::{OpenFileRef, Target};
use crate::fs::{self, Body};
use crate::net::{self, Channel, Outbound};
use crate::pipe::{self, Pipe, PipeEnd};
use crate::{Global, Result, fd, mm, process, sched, would_block};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::mem::offset_of;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::ops::Range;
use kernook_abi::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::*;
use linux_raw_sys::netlink::*;

// ## Sockets

pub struct Socket {
    /// SOCK_STREAM, SOCK_DGRAM, or SOCK_SEQPACKET (a socketpair's).
    ty: u32,
    family: u32,
    local: Local,
    state: State,
    /// Options set, by level and name: they change nothing here, but read
    /// back as set (gRPC checks TCP_NODELAY so).
    options: BTreeMap<(u32, u32), u32>,
    /// Its number, which its fstat gives (`file::object_ino`).
    pub ino: u64,
}

enum State {
    /// Inside the guest, neither listening nor connected: where a Unix
    /// socket starts.
    Unconnected,
    /// Connections from inside the guest waiting for `accept`, and how
    /// many ever came; and an internet socket's listener on the host's
    /// loopback, whose connections `accept` takes once the queue is empty
    /// (none: the host's port taken, or a branch's copy lost it).
    Listening { queue: VecDeque<SocketRef>, connections: u64, host: Option<Channel> },
    /// A stream connected inside the guest (below), to `peer`.
    Connected { ends: PipeEnd, peer: Addr },
    /// A Unix datagram socket: its pipe its own queue of datagrams, which a
    /// send puts in the one bound at its address (`unix_datagram`), or at
    /// the `peer` it connected to; its write half only says whether it may
    /// send.
    Datagram { ends: PipeEnd, peer: Option<Addr> },
    /// A route netlink socket: its answers (`route`) wait in a pipe of its
    /// own, each request's one message.
    Netlink(PipeEnd),
    /// The VMM's: where an internet socket starts, its connection a
    /// channel the VMM dials. It is hung up once the socket listens or
    /// connects inside the guest instead.
    Host(Outbound),
}

/// A socket's own address.
enum Local {
    Unbound,
    /// Named but not in `BOUND`: an accepted socket, its listener's
    /// address; a Unix socket bound to a path, which its name there
    /// holds (`fs::Body::Socket`).
    Named(Addr),
    /// Bound to a port, found in `BOUND` by its family and port until it
    /// drops.
    Bound(SocketAddr),
}

impl Local {
    fn addr(&self) -> Option<Addr> {
        match self {
            Local::Unbound => None,
            Local::Named(addr) => Some(addr.clone()),
            Local::Bound(at) => Some(Addr::Inet(*at)),
        }
    }
}

pub type SocketRef = Rc<RefCell<Socket>>;

/// The type's bits in `socket`'s and `socketpair`'s type argument; the
/// rest are SOCK_NONBLOCK and SOCK_CLOEXEC.
const TYPE_MASK: u32 = 0xf;
/// getsockopt's level for IP's own options (linux-raw-sys has it as an enum).
const IPPROTO_IP_LEVEL: u32 = linux_raw_sys::net::IPPROTO_IP as u32;

impl Socket {
    fn new(ty: u32, family: u32, state: State) -> Socket {
        let ino = crate::file::object_ino();
        Socket { ty, family, local: Local::Unbound, state, options: BTreeMap::new(), ino }
    }

    /// The peer's address, once connected (or connecting).
    fn peer(&self) -> Option<Addr> {
        match &self.state {
            State::Connected { peer, .. } => Some(peer.clone()),
            State::Datagram { peer, .. } => peer.clone(),
            State::Netlink(_) => Some(Addr::Netlink),
            State::Host(Outbound::Connecting(_, peer) | Outbound::Connected(_, peer)) => {
                Some(Addr::Inet(*peer))
            }
            State::Host(Outbound::Datagram { peer, .. }) => peer.map(Addr::Inet),
            _ => None,
        }
    }
}

// ## The socket syscalls

pub fn socket(domain: u64, type_and_flags: u64, protocol: u64) -> Result<u64> {
    let family = domain as u32;
    let flags = type_and_flags as u32;
    let ty = flags & TYPE_MASK;
    // An internet socket's protocol is its type's own, or 0, or, for an
    // ICMP datagram socket (Linux's ping socket: Wine's and iputils' ping),
    // its family's ICMP.
    let own = if ty == SOCK_STREAM { IPPROTO_TCP } else { IPPROTO_UDP } as u64;
    let icmp = if family == AF_INET6 { IPPROTO_ICMPV6 as u64 } else { IPPROTO_ICMP as u64 };
    let ping = ty == SOCK_DGRAM && protocol == icmp;
    let mut s = Socket::new(ty, family, State::Unconnected);
    s.state = match (family, ty) {
        // A Unix socket stays in the guest; a stream is all programs needed.
        (AF_UNIX, SOCK_STREAM) => State::Unconnected,
        (AF_UNIX, SOCK_DGRAM) => {
            let pipe = Pipe::datagram();
            State::Datagram { ends: PipeEnd { rx: Some(pipe.clone()), tx: Some(pipe) }, peer: None }
        }
        (AF_INET | AF_INET6, SOCK_STREAM | SOCK_DGRAM)
            if protocol == 0 || protocol == own || ping =>
        {
            State::Host(Outbound::new(ty, ping, s.ino))
        }
        (AF_NETLINK, SOCK_RAW | SOCK_DGRAM) if protocol as u32 == NETLINK_ROUTE => {
            let pipe = Pipe::socket(true);
            State::Netlink(PipeEnd { rx: Some(pipe.clone()), tx: Some(pipe) })
        }
        // Raw sockets, other internet protocols, netlink, other families.
        _ => {
            let e = match family {
                AF_UNIX => EOPNOTSUPP,
                AF_INET | AF_INET6 if matches!(ty, SOCK_STREAM | SOCK_DGRAM) => EPROTONOSUPPORT,
                AF_INET | AF_INET6 => EINVAL,
                AF_NETLINK if !matches!(ty, SOCK_RAW | SOCK_DGRAM) => ESOCKTNOSUPPORT,
                // Another protocol (audit, sock_diag), as one not built in:
                // libaudit takes it for no audit.
                AF_NETLINK => EPROTONOSUPPORT,
                _ => EAFNOSUPPORT,
            };
            return Err(crate::unsupported!(e, "socket({family}, {ty}, {protocol})"));
        }
    };
    install(Rc::new(RefCell::new(s)), flags)
}

/// Two connected Unix sockets: SOCK_STREAM (node uses them for its
/// children's stdio) or SOCK_SEQPACKET (Rust's spawning).
pub fn socketpair(domain: u64, type_and_flags: u64, sv: u64) -> Result<u64> {
    let flags = type_and_flags as u32;
    let ty = flags & TYPE_MASK;
    if domain as u32 != AF_UNIX || !matches!(ty, SOCK_STREAM | SOCK_SEQPACKET) {
        return Err(crate::unsupported!(EOPNOTSUPP, "socketpair({domain}, {ty})"));
    }
    for (i, end) in pair(ty).into_iter().enumerate() {
        let fd = install(Rc::new(RefCell::new(end)), flags)?;
        mm::write_struct(sv + 4 * i as u64, &(fd as u32))?;
    }
    Ok(0)
}

/// To one of the guest's own addresses, kept here: a host socket's bind
/// never reaches the VMM (binding to any address and port 0, as resolvers
/// do before sending, is what the host does anyway).
pub fn bind(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.family == AF_NETLINK {
        // Port id 0, the kernel's, which its answers carry too: its name
        // bound or not (`unbound_name`).
        return Ok(0);
    }
    if !matches!(s.local, Local::Unbound) {
        return Err(EINVAL);
    }
    let addr = user_sockaddr(addr, len)?;
    if s.family == AF_UNIX {
        bind_path(&socket, &mut s, addr)?;
    } else {
        // Kept here only: its sends and receives go through its host
        // socket, on a port the host picks, so nothing sent to this
        // address arrives (UDP between processes: LMbench's lat_udp).
        if s.ty == SOCK_DGRAM {
            crate::missing!("a datagram socket's bind (datagrams to it are lost)");
        }
        bind_port(&socket, &mut s, inet_addr(addr).ok_or(EAFNOSUPPORT)?)?;
    }
    Ok(0)
}

/// Listening is inside the guest, and for an internet socket on the
/// host's 127.0.0.1 too, at the same port: a host socket is
/// closed. Listening again keeps the queue.
pub fn listen(fd: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.ty != SOCK_STREAM {
        return Err(EOPNOTSUPP);
    }
    match s.state {
        State::Listening { .. } => return Ok(0),
        State::Unconnected | State::Host(_) => {}
        _ => return Err(EINVAL),
    }
    // A free port, which connects find the listener by.
    if matches!(s.local, Local::Unbound) && s.family != AF_UNIX {
        let any = any_ip(s.family);
        bind_port(&socket, &mut s, any)?;
    }
    // Replacing a host socket closes it.
    let host = match s.local.addr() {
        Some(Addr::Inet(at)) => {
            net::listen(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), at.port()))?
        }
        _ => None,
    };
    s.state = State::Listening { queue: VecDeque::new(), connections: 0, host };
    Ok(0)
}

/// Flags but SOCK_NONBLOCK and SOCK_CLOEXEC are EINVAL, before the fd is
/// looked at, as Linux's (stress-ng's sock passes ~0, and blocked a day).
pub fn accept4(fd: u64, addr: u64, addr_len: u64, flags: u64) -> Result<u64> {
    if flags & !((O_NONBLOCK | O_CLOEXEC) as u64) != 0 {
        return Err(EINVAL);
    }
    let (socket, nonblock) = socket_of(fd, 0)?;
    let s = &mut *socket.borrow_mut();
    let State::Listening { queue, host, .. } = &mut s.state else { return Err(EINVAL) };
    sched::wait_on(sched::Key::Object(s.ino)); // a connect wakes it
    let conn = match queue.pop_front() {
        Some(conn) => conn,
        None => {
            let accepted = host.as_ref().ok_or(would_block(nonblock))?.accept();
            // A branch's copy: the host's listener is gone, the guest's stays.
            if matches!(accepted, Err(ECONNRESET)) {
                *host = None;
            }
            let none_yet =
                |e| if matches!(e, EAGAIN | ECONNRESET) { would_block(nonblock) } else { e };
            let (channel, peer) = accepted.map_err(none_yet)?;
            // An IPv6 socket's IPv4 peer is IPv4-mapped, as Linux gives it.
            let peer = match peer {
                SocketAddr::V4(v4) if s.family == AF_INET6 => {
                    SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
                }
                _ => peer,
            };
            let state = State::Host(Outbound::Connected(channel, peer));
            let mut conn = Socket::new(s.ty, s.family, state);
            conn.local = s.local.addr().map_or(Local::Unbound, Local::Named);
            Rc::new(RefCell::new(conn))
        }
    };
    if addr != 0 {
        mm::write_with_len(&conn.borrow().peer().unwrap().bytes(), addr, addr_len)?;
    }
    // With no fd for it, the connection is dropped, where Linux's stays
    // queued, readable again at once: a server's poll loop would spin.
    let dropped = || crate::missing!("an accepted connection with no fd for it, dropped");
    install(conn, flags as u32).inspect_err(|_| dropped())
}

/// Connecting inside the guest is done at once, to a listener's queue;
/// outside, the VMM connects (`Outbound::connect`). A stream to our own
/// address with no listener on the port goes to the VMM too, so to the
/// host's.
pub fn connect(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, 0)?;
    let s = &mut *socket.borrow_mut();
    let addr = user_sockaddr(addr, len)?;
    if is_family(addr, AF_UNSPEC) && matches!(s.state, State::Host(_)) {
        // Dissolving the association (glibc's getaddrinfo does, to reuse a
        // socket), its channel hung up; the next connect makes a new one.
        let ping = matches!(s.state, State::Host(Outbound::Datagram { ping: true, .. }));
        s.state = State::Host(Outbound::new(s.ty, ping, s.ino));
        return Ok(0);
    }
    if let State::Datagram { peer, .. } = &mut s.state {
        // Connecting only names the peer.
        unix_datagram(&socket, addr)?;
        *peer = Some(Addr::Unix(unix_path(addr)?.to_vec()));
        return Ok(0);
    }
    match &s.state {
        // A stream connects once, where a datagram socket may connect
        // again, to another peer.
        State::Connected { .. } | State::Netlink(_) => return Err(EISCONN),
        State::Host(Outbound::Connected(..)) => return Err(EISCONN),
        State::Listening { .. } => return Err(EINVAL),
        _ => {}
    }
    if s.family == AF_UNIX {
        let listener = unix_listener(&socket, addr)?;
        connect_inside(&socket, s, &listener, Addr::Unix(unix_path(addr)?.to_vec()))?;
        return Ok(0);
    }
    let at = inet_addr(addr).ok_or(EAFNOSUPPORT)?;
    // Only a stream has a listener to reach (a datagram goes to the host).
    if is_own_addr(at)
        && s.ty == SOCK_STREAM
        && let Some(listener) = port_listener(&socket, at)
    {
        connect_inside(&socket, s, &listener, Addr::Inet(at))?;
        return Ok(0);
    }
    let State::Host(host) = &mut s.state else { unreachable!("an internet socket not the host's") };
    // A stream to one of our own addresses with no listener here goes to
    // the host's loopback, never to an environment's address in 127/8
    // (`nook run -d --addr`), where its listeners are.
    let at = if s.ty == SOCK_STREAM && is_own_addr(at) { host_loopback(at) } else { at };
    host.connect(s.family, at, nonblock)
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let bytes = mm::bytes(buf, len as usize)?;
    let to = user_sockaddr(addr, addr_len)?;
    send(&socket, nonblock, bytes, to, Vec::new(), flags)
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let received = recv(&socket, mm::bytes_mut(buf, len as usize)?, nonblock, flags as u32)?;
    if addr != 0 {
        mm::write_with_len(&received.from, addr, addr_len)?;
    }
    Ok(received.len)
}

pub fn shutdown(fd: u64, how: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let how = how as u32;
    if how > SHUT_RDWR {
        return Err(EINVAL);
    }
    match &mut socket.borrow_mut().state {
        // Closing a direction is dropping that half of the connection: as
        // `PipeEnd` of its own, whose drop counts that end closed.
        State::Connected { ends, .. } | State::Datagram { ends, .. } | State::Netlink(ends) => {
            let rx = ends.rx.take_if(|_| how != SHUT_WR);
            let tx = ends.tx.take_if(|_| how != SHUT_RD);
            drop(PipeEnd { rx, tx });
        }
        State::Host(host) => host.shutdown(how)?,
        _ => return Err(ENOTCONN),
    }
    Ok(0)
}

/// Where bound, or else any address (`unbound_name`).
pub fn getsockname(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let name = s.local.addr().unwrap_or_else(|| unbound_name(s.family, s.peer()));
    mm::write_with_len(&name.bytes(), addr, addr_len)?;
    Ok(0)
}

pub fn getpeername(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let name = match &s.state {
        // Connecting isn't connected, as Linux's SYN_SENT.
        State::Host(Outbound::Connecting(..)) => None,
        _ => s.peer(),
    };
    mm::write_with_len(&name.ok_or(ENOTCONN)?.bytes(), addr, addr_len)?;
    Ok(0)
}

/// Options are kept, for getsockopt to read back, and change nothing (the
/// host socket keeps its defaults) but SO_PASSCRED on a Unix socket: its
/// reads then come with the sender's credentials (`recv`; Chrome sets it on
/// a socketpair, and finds a zygote child's pid so).
pub fn setsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if len >= 4 {
        let key = (level as u32, name as u32);
        s.options.insert(key, mm::read_struct::<u32>(val)?);
    }
    Ok(0)
}

/// SO_TYPE is the type; SO_ERROR how a non-blocking connect went (else
/// none); SO_SNDBUF, never set, a connection's room (Thunderbird's IPC
/// aborts on 0); any other option reads as set, or 0.
pub fn getsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    let key = (level as u32, name as u32);
    let value = match key {
        // How a connect that went on went: 0 if done or going on, else its
        // error (and then not connected).
        (SOL_SOCKET, SO_ERROR) => match &mut s.state {
            State::Host(host @ Outbound::Connecting(..)) => host.connected().err().unwrap_or(0),
            _ => 0,
        },
        // The peer's credentials: the caller's own, one user's sandbox's
        // (dbus-daemon reads the client's pid and uid by it).
        (SOL_SOCKET, SO_PEERCRED) => {
            let c = crate::process::ucred();
            mm::write_with_len(&[c.pid, c.uid, c.gid].map(u32::to_le_bytes).concat(), val, len)?;
            return Ok(0);
        }
        (SOL_SOCKET, SO_TYPE) => s.ty,
        (SOL_SOCKET, SO_SNDBUF) => s.options.get(&key).copied().unwrap_or(pipe::CAPACITY as u32),
        // None: sshd reads the connection's IP options and refuses any it
        // finds (a source route), 8 zero bytes too.
        (IPPROTO_IP_LEVEL, IP_OPTIONS) => {
            mm::write_with_len(&[], val, len)?;
            return Ok(0);
        }
        _ => s.options.get(&key).copied().unwrap_or(0),
    };
    mm::write_with_len(&value.to_le_bytes(), val, len)?;
    Ok(0)
}

/// An fd for `socket`; `flags` may have SOCK_NONBLOCK and SOCK_CLOEXEC.
fn install(socket: SocketRef, flags: u32) -> Result<u64> {
    fd::install_target(Target::Socket(socket), O_RDWR, flags)
}

/// An fd's socket, and whether a call on it that would block fails
/// instead (O_NONBLOCK, or `flags`' MSG_DONTWAIT).
fn socket_of(fd: u64, flags: u64) -> Result<(SocketRef, bool)> {
    let file = fd::get(fd)?;
    let open = file.borrow();
    let nonblock = open.nonblock() || flags as u32 & MSG_DONTWAIT != 0;
    let Target::Socket(socket) = &open.target else { return Err(ENOTSOCK) };
    Ok((socket.clone(), nonblock))
}

// ## Sockets as files
//
// What the file calls (`file.rs`, `fd.rs`, `poll.rs`) use: sockets as
// files.

/// A receive's bytes (`len`, in the buffer given), who sent them, and
/// what was passed with them.
#[derive(Default)]
pub struct Received {
    pub len: u64,
    pub(crate) from: Vec<u8>,
    pub(crate) passed: crate::pipe::Passed,
}

/// A send, to `to` if not empty, or else to the peer, and SIGPIPE if the
/// reader is gone, unless `flags` has MSG_NOSIGNAL.
pub fn send(
    socket: &SocketRef,
    nonblock: bool,
    bytes: &[u8],
    to: &[u8],
    files: Vec<OpenFileRef>,
    flags: u64,
) -> Result<u64> {
    let s = &mut *socket.borrow_mut();
    let sent = match &mut s.state {
        State::Datagram { ends, peer } => {
            let to = match (to.is_empty(), peer) {
                (false, _) => to.to_vec(),
                (true, Some(peer)) => peer.bytes(),
                (true, None) => return Err(ENOTCONN),
            };
            // Shut for writing: no SIGPIPE, as Linux's.
            ends.tx.as_ref().ok_or(EPIPE)?;
            if !matches!(s.local, Local::Unbound) {
                crate::missing!("a Unix datagram's sender (received as unnamed)");
            }
            let queue = unix_datagram(socket, &to)?.unwrap_or_else(|| ends.rx.clone());
            // A receiver shut for reading is refused (Linux's EPIPE).
            let queue = queue.ok_or(ECONNREFUSED)?;
            return pipe::write(&queue, bytes, files, nonblock).map(|n| n as u64);
        }
        // A request's answer, into the socket's own pipe; files passed go
        // nowhere.
        State::Netlink(ends) => {
            let answer = route(bytes);
            if answer.len() > ends.room() {
                return Err(ENOBUFS);
            }
            ends.send(&answer, Vec::new(), true).map(|_| bytes.len() as u64)
        }
        State::Connected { ends, .. } => ends.send(bytes, files, nonblock).map(|n| n as u64),
        State::Host(host) => host.send(s.family, bytes, to, nonblock),
        _ => Err(if to.is_empty() { ENOTCONN } else { ENETUNREACH }),
    };
    if flags as u32 & MSG_NOSIGNAL != 0 { sent } else { crate::signal::sigpipe(sent) }
}

/// A receive: the bytes, who sent them, and what came with them; a peek
/// (MSG_PEEK in `flags`) leaves the bytes for the next: wget reads a
/// response's head so, and Chromium and chromedriver peek over loopback.
/// A datagram's in the guest with MSG_TRUNC says its whole length
/// (`pipe::PipeEnd::recv`).
pub fn recv(socket: &SocketRef, out: &mut [u8], nonblock: bool, flags: u32) -> Result<Received> {
    let s = &mut *socket.borrow_mut();
    let passcred = s.options.get(&(SOL_SOCKET, SO_PASSCRED)).is_some_and(|&on| on != 0);
    let (ends, from) = match &mut s.state {
        // An unnamed sender's address is empty, as Linux gives it.
        State::Connected { ends, peer } if *peer == Addr::Unix(Vec::new()) => (ends, Vec::new()),
        State::Connected { ends, peer } => (ends, peer.bytes()),
        // A datagram's sender is not kept: unnamed too.
        State::Datagram { ends, .. } => (ends, Vec::new()),
        State::Netlink(ends) => (ends, Addr::Netlink.bytes()),
        State::Host(host) => return host.recv(out, nonblock, flags & MSG_PEEK != 0, 0),
        _ => return Err(ENOTCONN),
    };
    let (n, passed) = ends.recv(out, nonblock, flags, passcred)?;
    Ok(Received { len: n as u64, from, passed })
}

/// What a read would get now (FIONREAD), from a socket connected inside
/// the guest; None for any other.
pub fn unread(socket: &SocketRef) -> Option<usize> {
    match &socket.borrow().state {
        State::Connected { ends, .. } | State::Datagram { ends, .. } | State::Netlink(ends) => {
            Some(ends.unread())
        }
        _ => None,
    }
}

/// How much a send may put in now (the in-guest stream's room).
pub fn room(socket: &SocketRef) -> usize {
    let s = socket.borrow();
    match &s.state {
        // Shut for writing: no limit, as its send fails (EPIPE), where a
        // splice waiting for room would wait for good. A Unix datagram
        // socket sends into others' pipes, not its own.
        State::Connected { ends, .. } | State::Netlink(ends) if ends.tx.is_some() => ends.room(),
        _ => usize::MAX,
    }
}

/// Whether `socket` can be read (or accepted from), and written, now, and
/// POLLHUP for a stream never connected, writable then, as Linux's (its
/// receive is ENOTCONN, a host stream's send EPIPE), or a host socket's
/// error or hangup.
pub fn ready(socket: &SocketRef) -> ((bool, bool), u32) {
    let s = &mut *socket.borrow_mut();
    match &mut s.state {
        // Writable always, sending into others' pipes (not as Linux's,
        // which asks the connected peer's).
        State::Datagram { ends, .. } => ((ends.ready().0, true), 0),
        // Its peer's writing shut, it reads to the end: POLLIN and
        // POLLRDHUP; shut both ways, POLLHUP too (Linux's unix_poll).
        State::Connected { ends, .. } => {
            let rdhup = if ends.ended() { POLLIN | POLLRDHUP } else { 0 };
            let hup = if ends.ended() && ends.broken() { POLLHUP } else { 0 };
            (ends.ready(), rdhup | hup)
        }
        State::Netlink(ends) => (ends.ready(), 0),
        State::Listening { queue, host, .. } => {
            sched::wait_on(sched::Key::Object(s.ino)); // a connect wakes it
            let waiting = !queue.is_empty() || host.as_ref().is_some_and(Channel::acceptable);
            ((waiting, false), 0)
        }
        State::Unconnected | State::Host(Outbound::Unconnected) => ((false, true), POLLHUP),
        State::Host(host) => host.ready(),
    }
}

/// The events that ever came to `socket` (`OpenFile::events`).
pub fn events(socket: &SocketRef) -> u64 {
    let connections = match &socket.borrow().state {
        State::Connected { ends, .. } | State::Datagram { ends, .. } | State::Netlink(ends) => {
            return ends.events();
        }
        State::Listening { connections, .. } => *connections,
        _ => 0,
    };
    connections + channel(socket).map_or(0, net::edges)
}

/// The host channel a poll of `socket` asks about (`net::ask`), if any.
pub fn channel(socket: &SocketRef) -> Option<u32> {
    match &socket.borrow().state {
        State::Host(host) => host.channel().map(|c| c.number),
        State::Listening { host, .. } => host.as_ref().map(|c| c.number),
        _ => None,
    }
}

// ## Connections inside the guest
//
// Connections inside the guest, as a container's own localhost keeps
// them: a socket bound to a loopback address (or any address) and
// listening takes stream connections to that port at 127.0.0.1, ::1, or
// any address; a Unix stream socket is found by its socket file's path;
// and a socketpair is connected at once. Each connection is a pair of
// pipes (`PipeEnd`), one each way.

/// The guest's sockets bound to a port, each until it drops; a Unix
/// socket's name holds it instead (`bind_path`).
static BOUND: Global<BTreeMap<Port, Weak<RefCell<Socket>>>> = Global::new(BTreeMap::new());

/// A bound socket's key in `BOUND`: its family and port.
type Port = (u32, u16);

impl Drop for Socket {
    fn drop(&mut self) {
        if let Local::Bound(at) = &self.local {
            BOUND.get().remove(&(self.family, at.port()));
        }
    }
}

/// Linux's ephemeral ports, which a bind to port 0 picks from.
const EPHEMERAL: Range<u16> = 32768..61000;
/// Where `free_port`'s next search starts.
static NEXT_PORT: Global<u16> = Global::new(EPHEMERAL.start);

/// Bind `socket` (whose fields are `s`) to a Unix socket's `addr`: a
/// name at the path, holding the socket (weakly), which connects follow.
fn bind_path(socket: &SocketRef, s: &mut Socket, addr: &[u8]) -> Result<()> {
    // An abstract name's bind fails too (`unix_path`).
    let path = unix_path(addr).map_err(|_| EINVAL)?;
    let mode = S_IFSOCK | (0o777 & !process::files().umask);
    fs::walk_to(AT_FDCWD as u64, path)
        .and_then(|w| fs::create(&w, mode, Body::Socket(Rc::downgrade(socket))))
        .map_err(|e| if e == EEXIST { EADDRINUSE } else { e })?;
    s.local = Local::Named(Addr::Unix(path.to_vec()));
    Ok(())
}

/// Bind `socket` (whose fields are `s`) to a port at one of the guest's
/// own addresses, `at`; port 0 picks a free one.
fn bind_port(socket: &SocketRef, s: &mut Socket, at: SocketAddr) -> Result<()> {
    if !is_own_addr(at) {
        return Err(EADDRNOTAVAIL);
    }
    // Per family, as Linux keeps them when IPv6 is IPv6 only (Redis binds
    // 0.0.0.0 and [::] to one port).
    let bound = BOUND.get();
    let taken = |port| bound.contains_key(&(s.family, port));
    let port = match at.port() {
        0 => free_port(taken)?,
        p if taken(p) => return Err(EADDRINUSE),
        p => p,
    };
    bound.insert((s.family, port), Rc::downgrade(socket));
    s.local = Local::Bound(SocketAddr::new(at.ip(), port));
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

/// Whether `socket` can connect to `listener`: it listens, and is another.
fn can_accept(socket: &SocketRef, listener: &SocketRef) -> bool {
    !Rc::ptr_eq(listener, socket) && matches!(listener.borrow().state, State::Listening { .. })
}

/// The listener at a Unix socket's path: ENOENT with no file there,
/// ECONNREFUSED with no listener. No abstract name is bound, so none
/// listens: refused, as Linux's answer for one no one bound, after which
/// libxcb tries the X server's path.
fn unix_listener(socket: &SocketRef, addr: &[u8]) -> Result<SocketRef> {
    unix_bound(addr)?.filter(|listener| can_accept(socket, listener)).ok_or(ECONNREFUSED)
}

/// The queue of the Unix datagram socket bound at a path (`None` within:
/// shut for reading), as `unix_listener` finds a listener: `EPROTOTYPE`
/// if a stream's; `None` if it is `socket`'s own, whose state the caller
/// holds.
fn unix_datagram(socket: &SocketRef, addr: &[u8]) -> Result<Option<Option<pipe::PipeRef>>> {
    let bound = unix_bound(addr)?.ok_or(ECONNREFUSED)?;
    if Rc::ptr_eq(&bound, socket) {
        return Ok(None);
    }
    match &bound.borrow().state {
        State::Datagram { ends, .. } => Ok(Some(ends.rx.clone())),
        _ => Err(EPROTOTYPE),
    }
}

/// The socket bound at a Unix address's path, if any: ENOENT with no file
/// there; an abstract name refused (`unix_path`).
fn unix_bound(addr: &[u8]) -> Result<Option<SocketRef>> {
    let inode = fs::path_at(AT_FDCWD as u64, unix_path(addr)?, true)?;
    let Body::Socket(socket) = &inode.borrow().body else { return Ok(None) };
    Ok(socket.upgrade())
}

/// The listener on `at`'s port, `at` being one of the guest's own
/// addresses.
fn port_listener(socket: &SocketRef, at: SocketAddr) -> Option<SocketRef> {
    // An IPv6 listener takes IPv4 connections too, as Linux's do unless
    // IPv6 only.
    let families: &[u32] = if at.is_ipv4() { &[AF_INET, AF_INET6] } else { &[AF_INET6] };
    let bound = BOUND.get();
    families
        .iter()
        .filter_map(|&family| bound.get(&(family, at.port()))?.upgrade())
        .find(|listener| can_accept(socket, listener))
}

/// Connect `socket` (whose fields are `s`) to `listener`, at `peer`: two
/// pipes, one each way, and the server's end in the listener's queue for
/// `accept`. An internet socket not bound is bound at the address it
/// connects to, as Linux picks the source, and one bound to any address
/// of the same family is from then on bound to the one it reached (Redis
/// lets only loopback peers in). A Unix socket's pipes carry messages, as
/// a socketpair's, so files pass (Python's multiprocessing forkserver
/// passes fds so), and credentials once connected with SO_PASSCRED
/// (`setsockopt`).
fn connect_inside(
    socket: &SocketRef,
    s: &mut Socket,
    listener: &SocketRef,
    peer: Addr,
) -> Result<()> {
    if let Addr::Inet(to) = peer {
        match &mut s.local {
            Local::Unbound => bind_port(socket, s, SocketAddr::new(to.ip(), 0))?,
            Local::Bound(local)
                if local.ip().is_unspecified() && local.is_ipv4() == to.is_ipv4() =>
            {
                local.set_ip(to.ip())
            }
            _ => {}
        }
    }
    let pipe = || if s.family == AF_UNIX { Pipe::socket(false) } else { Pipe::new() };
    let (to_server, to_client) = (pipe(), pipe());
    let mut l = listener.borrow_mut();
    let server_ends = PipeEnd { rx: Some(to_server.clone()), tx: Some(to_client.clone()) };
    let client_address = s.local.addr().unwrap_or(Addr::Unix(Vec::new()));
    let server_state = State::Connected { ends: server_ends, peer: client_address };
    let mut server = Socket::new(s.ty, s.family, server_state);
    server.local = l.local.addr().map_or(Local::Unbound, Local::Named);
    let State::Listening { queue, connections, .. } = &mut l.state else { unreachable!() };
    queue.push_back(Rc::new(RefCell::new(server)));
    *connections += 1;
    let client_ends = PipeEnd { rx: Some(to_client), tx: Some(to_server) };
    s.state = State::Connected { ends: client_ends, peer };
    sched::wake(sched::Key::Object(l.ino));
    Ok(())
}

/// Two Unix sockets connected to each other, each reading what the other
/// writes: SOCK_STREAM, or SOCK_SEQPACKET's messages.
fn pair(ty: u32) -> [Socket; 2] {
    let seqpacket = ty == SOCK_SEQPACKET;
    let (a, b) = (Pipe::socket(seqpacket), Pipe::socket(seqpacket));
    [(a.clone(), b.clone()), (b, a)].map(|(rx, tx)| {
        let ends = PipeEnd { rx: Some(rx), tx: Some(tx) };
        Socket::new(ty, AF_UNIX, State::Connected { ends, peer: Addr::Unix(Vec::new()) })
    })
}

// ## Messages
//
// Messages: sendmsg, sendmmsg, and recvmsg, whose struct msghdr gives the
// buffers (iovecs), the address, and control messages (struct cmsghdr):
// files passed (SCM_RIGHTS) and the sender's credentials
// (SCM_CREDENTIALS).

/// The most of its buffers a send gathers: what a pipe holds, and a byte
/// more, so that a seqpacket message too large for it is still EMSGSIZE
/// (one SEND to the host carries less, `hypercall::MAX_SEND`). Gathered whole,
/// a program's 64 MiB buffer was copied onto the heap at each call.
const MOST_SENT: usize = crate::pipe::CAPACITY + 1;

/// A struct cmsghdr's length, level, and type, before its data.
const CMSG_HEAD: usize = size_of::<cmsghdr>();

/// Control messages start at multiples of this (Linux's CMSG_ALIGN, a
/// long's size): each one's length rounds up to it.
const CMSG_ALIGN: usize = 8;

pub fn sendmsg(fd: u64, msg: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    send_msghdr(&socket, nonblock, &mm::read_struct(msg)?, flags)
}

/// Several sends, each a struct mmsghdr: a struct msghdr, and how much was
/// sent; at most UIO_MAXIOV of them, as Linux cuts the count. glibc's
/// resolver sends its two queries so.
pub fn sendmmsg(fd: u64, msgs: u64, count: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let mut sent = 0;
    for i in 0..count.min(UIO_MAXIOV as u64) {
        let at = msgs + i * size_of::<mmsghdr>() as u64;
        match send_msghdr(&socket, nonblock, &mm::read_struct::<mmsghdr>(at)?.msg_hdr, flags) {
            Ok(n) => mm::write_struct(at + offset_of!(mmsghdr, msg_len) as u64, &(n as u32))?,
            Err(e) if sent == 0 => return Err(e),
            Err(_) => break,
        }
        sent += 1;
    }
    Ok(sent)
}

/// A receive into a struct msghdr, spread over its iovecs, with the
/// sender's address and, as control messages, what came with the bytes:
/// the sender's credentials (SCM_CREDENTIALS, with SO_PASSCRED) and the
/// files passed (SCM_RIGHTS), each given an fd; what doesn't fit in the
/// control buffer is dropped, MSG_CTRUNC. musl's resolver receives so,
/// Rust's spawning, and Chrome's processes from each other.
pub fn recvmsg(fd: u64, msg: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let m: msghdr = mm::read_struct(msg)?;
    let iovs = mm::iovecs(m.msg_iov as u64, m.msg_iovlen, EMSGSIZE)?;
    let bufs: Vec<_> = iovs
        .map(|v| mm::bytes_mut(v.iov_base as u64, v.iov_len as usize))
        .collect::<Result<_>>()?;
    let room = bufs.iter().map(|b| b.len()).sum::<usize>();
    let mut buf = alloc::vec![0; room.min(HYPERCALL_BUF_SIZE)];
    let peek = flags as u32 & MSG_PEEK != 0;
    let Received { len, from, passed } = recv(&socket, &mut buf, nonblock, flags as u32)?;
    let mut full = len as usize == buf.len();
    buf.truncate(len as usize);
    // A host stream may hold more than the buffer took: more while each
    // part comes full, all a read would take (an edge-triggered reader takes
    // a short one as the socket drained). A datagram, at most MAX_RECV,
    // never fills a part with room left.
    while full && buf.len() < room && !peek {
        let State::Host(host) = &mut socket.borrow_mut().state else { break };
        let at = buf.len();
        buf.resize(room.min(at + HYPERCALL_BUF_SIZE), 0);
        let len = host.recv(&mut buf, true, false, at)?.len as usize;
        full = len == buf.len();
        buf.truncate(len);
    }
    // What was copied, or a datagram's whole length, past it (MSG_TRUNC).
    let n = (buf.len() as u64).max(len);
    let mut rest = &buf[..];
    for b in bufs {
        let k = rest.len().min(b.len());
        b[..k].copy_from_slice(&rest[..k]);
        rest = &rest[k..];
    }
    if !m.msg_name.is_null() {
        let name_len = msg + offset_of!(msghdr, msg_namelen) as u64;
        mm::write_with_len(&from, m.msg_name as u64, name_len)?;
    }
    let control = mm::bytes_mut(m.msg_control as u64, m.msg_controllen)?;
    let mut used = 0;
    let mut truncated = false;
    if let Some(cred) = passed.cred {
        let ucred = [cred.pid, cred.uid, cred.gid].map(u32::to_le_bytes).concat();
        truncated |= !put_cmsg(control, &mut used, SCM_CREDENTIALS, &ucred);
    }
    let sent = passed.files.len();
    let fit = (control.len().saturating_sub(used + CMSG_HEAD) / 4).min(sent);
    let cloexec = flags as u32 & MSG_CMSG_CLOEXEC != 0;
    let mut fds = Vec::new();
    for file in passed.files.into_iter().take(fit) {
        // No fd left for one (EMFILE): it and the rest are dropped.
        let Ok(fd) = fd::install(file, 0, cloexec) else { break };
        fds.extend((fd as u32).to_le_bytes());
    }
    if !fds.is_empty() {
        put_cmsg(control, &mut used, SCM_RIGHTS, &fds);
    }
    let msg_flags = if truncated || fds.len() / 4 < sent { MSG_CTRUNC } else { 0 };
    mm::write_struct(msg + offset_of!(msghdr, msg_controllen) as u64, &used)?;
    mm::write_struct(msg + offset_of!(msghdr, msg_flags) as u64, &msg_flags)?;
    Ok(n)
}

/// A send from a struct msghdr `m`: its iovecs, to its address, passing
/// the files its control messages name (SCM_RIGHTS: on a Unix socket; a
/// sender's own credentials go without being sent).
fn send_msghdr(socket: &SocketRef, nonblock: bool, m: &msghdr, flags: u64) -> Result<u64> {
    let control = mm::bytes(m.msg_control as u64, m.msg_controllen)?;
    let mut files = Vec::new();
    let mut at = 0;
    // Each a struct cmsghdr, then its data.
    while at + CMSG_HEAD <= control.len() {
        let head: cmsghdr = mm::read_struct(m.msg_control as u64 + at as u64)?;
        let len = head.cmsg_len;
        if len < CMSG_HEAD || len > control.len() - at {
            return Err(EINVAL);
        }
        if (head.cmsg_level as u32, head.cmsg_type as u32) == (SOL_SOCKET, SCM_RIGHTS) {
            for fd in control[at + CMSG_HEAD..at + len].as_chunks::<4>().0 {
                files.push(fd::get(u32::from_le_bytes(*fd) as u64)?);
            }
        }
        at += len.next_multiple_of(CMSG_ALIGN);
    }
    // Cut, not refused, as Linux's sendmsg does.
    let len = (m.msg_namelen as u32 as usize).min(SOCKADDR_STORAGE);
    let to = mm::read_bytes(m.msg_name as u64, len)?;
    let mut bytes = Vec::new();
    for v in mm::iovecs(m.msg_iov as u64, m.msg_iovlen, EMSGSIZE)? {
        let room = MOST_SENT - bytes.len();
        if room == 0 {
            break;
        }
        let iov = mm::bytes(v.iov_base as u64, v.iov_len as usize)?;
        bytes.extend_from_slice(&iov[..iov.len().min(room)]);
    }
    send(socket, nonblock, &bytes, to, files, flags)
}

/// A control message, at `used` in `control` if it fits (false if not).
fn put_cmsg(control: &mut [u8], used: &mut usize, ty: u32, data: &[u8]) -> bool {
    let len = CMSG_HEAD + data.len();
    let Some(c) = control.get_mut(*used..*used + len) else { return false };
    let mut put = |at: usize, bytes: &[u8]| c[at..at + bytes.len()].copy_from_slice(bytes);
    put(offset_of!(cmsghdr, cmsg_len), &(len as u64).to_le_bytes());
    put(offset_of!(cmsghdr, cmsg_level), &SOL_SOCKET.to_le_bytes());
    put(offset_of!(cmsghdr, cmsg_type), &ty.to_le_bytes());
    put(CMSG_HEAD, data);
    *used = (*used + len.next_multiple_of(CMSG_ALIGN)).min(control.len());
    true
}

// ## Addresses
//
// Socket addresses as programs give and get them: their family, any
// address of one, an internet one's port and IP, a Unix one's path.

/// A socket's own address, or its peer's, read once from the program's
/// sockaddr: a Unix socket's path (empty: unnamed, a socketpair's ends'
/// or an unbound client's), or an internet one (a sockaddr_in6's flow and
/// scope read as 0: the guest's own addresses have none, and a link-local
/// peer's scope is lost, a known gap).
#[derive(Clone, PartialEq)]
enum Addr {
    Unix(Vec<u8>),
    Inet(SocketAddr),
    /// The kernel's, port id 0: a netlink socket's peer, and its own name.
    Netlink,
}

impl Addr {
    /// As a sockaddr: a sockaddr_un (the family alone, unnamed), a
    /// sockaddr_in, or a sockaddr_in6.
    fn bytes(&self) -> Vec<u8> {
        match self {
            Addr::Unix(path) if path.is_empty() => UNNAMED_UNIX.to_vec(),
            Addr::Unix(path) => [&UNNAMED_UNIX[..], path, b"\0"].concat(),
            Addr::Inet(at) => sockaddr(*at),
            // struct sockaddr_nl: family, padding, port id, groups.
            Addr::Netlink => [&(AF_NETLINK as u16).to_le_bytes()[..], &[0; 10]].concat(),
        }
    }
}

/// The longest sockaddr Linux takes (a struct sockaddr_storage).
const SOCKADDR_STORAGE: usize = 128;

/// The sockaddr a program gives bind, connect, or sendto: EINVAL if longer
/// than SOCKADDR_STORAGE, as Linux's, so none past it is copied.
fn user_sockaddr(addr: u64, len: u64) -> Result<&'static [u8]> {
    let len = len as u32 as usize; // a socklen_t
    if len > SOCKADDR_STORAGE {
        return Err(EINVAL);
    }
    mm::read_bytes(addr, len)
}

/// Every sockaddr starts with its family, in this many bytes.
const FAMILY_LEN: usize = 2;

/// Where an internet sockaddr's port is (big-endian), the same in both,
/// and each one's address.
const SIN_PORT: usize = offset_of!(sockaddr_in, sin_port);
const SIN_ADDR: usize = offset_of!(sockaddr_in, sin_addr);
const SIN6_ADDR: usize = offset_of!(sockaddr_in6, sin6_addr);

/// What a sockaddr_in or sockaddr_in6 says, or None (another family, or
/// shorter than Linux takes: a sockaddr_in6 may leave out its scope id).
pub(crate) fn inet_addr(sa: &[u8]) -> Option<SocketAddr> {
    let port = u16::from_be_bytes(*sa.get(SIN_PORT..)?.first_chunk()?);
    let ip = match u16::from_le_bytes(*sa.first_chunk()?) as u32 {
        AF_INET if sa.len() >= size_of::<sockaddr_in>() => {
            IpAddr::from(*sa.get(SIN_ADDR..)?.first_chunk::<4>()?)
        }
        AF_INET6 => IpAddr::from(*sa.get(SIN6_ADDR..)?.first_chunk::<16>()?),
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// `at` as a sockaddr_in or a sockaddr_in6 (flow and scope 0).
pub(crate) fn sockaddr(at: SocketAddr) -> Vec<u8> {
    let head = |family: u32| [(family as u16).to_le_bytes(), at.port().to_be_bytes()].concat();
    match at.ip() {
        IpAddr::V4(ip) => [&head(AF_INET)[..], &ip.octets(), &[0; 8]].concat(),
        IpAddr::V6(ip) => [&head(AF_INET6)[..], &[0; 4], &ip.octets(), &[0; 4]].concat(),
    }
}

/// A sockaddr_un's family: all of an unnamed one's address.
const UNNAMED_UNIX: [u8; 2] = (AF_UNIX as u16).to_le_bytes();

/// Whether `addr` is of `family` (AF_*).
fn is_family(addr: &[u8], family: u32) -> bool {
    addr.get(..FAMILY_LEN) == Some(&(family as u16).to_le_bytes())
}

/// Whether `at` is the guest's own address: a loopback address, or any
/// address.
fn is_own_addr(at: SocketAddr) -> bool {
    let ip = at.ip().to_canonical();
    ip.is_loopback() || ip.is_unspecified() || ip == GUEST_IP
}

/// The host's loopback in `at`'s form, at its port: 127.0.0.1 (IPv4, or
/// IPv4-mapped), or ::1.
fn host_loopback(at: SocketAddr) -> SocketAddr {
    let ip: IpAddr = match at {
        SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
        SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_some() => {
            Ipv4Addr::LOCALHOST.to_ipv6_mapped().into()
        }
        SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
    };
    SocketAddr::new(ip, at.port())
}

/// Any internet address of `family`, port 0.
fn any_ip(family: u32) -> SocketAddr {
    SocketAddr::new(if family == AF_INET { [0; 4].into() } else { [0; 16].into() }, 0)
}

/// The name of a socket of `family` not bound (the host's business): any
/// address, port 0 (a Unix socket's: unnamed), in the form of its peer's,
/// if any: an IPv6 socket connected to an IPv4 address (a sockaddr_in, or
/// a mapped one) has an IPv4-mapped one (glibc's getaddrinfo asserts it,
/// sorting addresses).
fn unbound_name(family: u32, peer: Option<Addr>) -> Addr {
    let v4_peer = matches!(peer, Some(Addr::Inet(at)) if at.ip().to_canonical().is_ipv4());
    match family {
        AF_UNIX => Addr::Unix(Vec::new()),
        AF_NETLINK => Addr::Netlink,
        AF_INET6 if v4_peer => Addr::Inet((Ipv4Addr::UNSPECIFIED.to_ipv6_mapped(), 0).into()),
        _ => Addr::Inet(any_ip(family)),
    }
}

/// Where a sockaddr_un's path starts (right after the family).
const SUN_PATH: usize = offset_of!(sockaddr_un, sun_path);

/// A sockaddr_un's path; ECONNREFUSED for an abstract name (a NUL, then
/// the name), which there are none of, logged as missing: a connect to one
/// is refused, a bind fails (EINVAL, `bind_path`).
fn unix_path(addr: &[u8]) -> Result<&[u8]> {
    if addr.len() > size_of::<sockaddr_un>() || !is_family(addr, AF_UNIX) {
        return Err(EINVAL);
    }
    let path = &addr[SUN_PATH..];
    let path = &path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())];
    let abstract_name = path.is_empty() && addr.len() > SUN_PATH + 1;
    if abstract_name {
        crate::missing!("abstract Unix socket names");
        return Err(ECONNREFUSED);
    }
    if path.is_empty() { Err(EINVAL) } else { Ok(path) }
}

/// The guest's own address beside loopback: a container's on Docker's
/// network, its eth0's.
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(172, 17, 0, 2);

// ## Route netlink

/// A route netlink socket's dumps, as a container on Docker's network has
/// them (Docker 29, Linux 7.0, on 2026-11-12): lo (127.0.0.1/8, index 1) and eth0
/// (172.17.0.2/16, index 2), each dump's messages then NLMSG_DONE.
/// Captured by running, in kernook-kernel/src, inside the first
/// container on docker0 (the one given 172.17.0.2):
///
/// ```sh
/// docker run --rm python:3-slim python3 -c '
/// import socket, struct, sys
/// s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW)
/// s.send(struct.pack("=IHHIIB3x", 20, int(sys.argv[1]), 0x301, 0, 0, int(sys.argv[2])))
/// out = b""
/// while out[-20:-14] != b"\x14\0\0\0\3\0":
///     out += s.recv(65536)
/// sys.stdout.buffer.write(out)' 18 17 > rtm_getlink.bin
/// ```
///
/// for RTM_GETLINK (of AF_PACKET, as glibc asks; 0x301 is NLM_F_REQUEST
/// and NLM_F_DUMP, and the loop reads up to NLMSG_DONE), and the same
/// ending in `22 2 > rtm_getaddr.bin` for RTM_GETADDR of IPv4 alone, and
/// `26 2 > rtm_getroute.bin` for RTM_GETROUTE of IPv4 (`ip route`). Docker's lo
/// also has ::1; it is left out because the guest has no IPv6. (If
/// another container holds 172.17.0.2, add `--network container:<it>` to
/// share its network.)
const LINKS: &[u8] = include_bytes!("rtm_getlink.bin");
const ADDRS: &[u8] = include_bytes!("rtm_getaddr.bin");
const ROUTES: &[u8] = include_bytes!("rtm_getroute.bin");

/// struct nlmsghdr's size.
const NLMSG_HDRLEN: usize = 16;
/// struct nlmsghdr's flags, sequence number, and port id.
const NLMSG_FLAGS: Range<usize> = 6..8;
const NLMSG_SEQ: Range<usize> = 8..12;
const NLMSG_PORT: Range<usize> = 12..16;
/// NLMSG_DONE's message: a header and an error code, 0.
const DONE_LEN: usize = NLMSG_HDRLEN + 4;

/// A route netlink socket's answer to the request sent (a struct
/// nlmsghdr, then its body): a dump of the interfaces (RTM_GETLINK), or of
/// their IPv4 addresses (RTM_GETADDR) or routes (RTM_GETROUTE; none for
/// IPv6), or one interface by its index (`link`); any other an error,
/// EOPNOTSUPP, logged as missing. As Linux's,
/// nothing for a message whose length is wrong or without NLM_F_REQUEST,
/// and each message carries the request's sequence number and the
/// socket's own port id, 0, whatever port id the request put. glibc sends
/// one message at a time: those after it are logged and dropped.
fn route(sent: &[u8]) -> Vec<u8> {
    let len = sent.get(..4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if len < NLMSG_HDRLEN || len > sent.len() {
        return Vec::new();
    }
    if sent.len() > len.next_multiple_of(4) {
        crate::missing!("netlink messages after a send's first");
    }
    let request = &sent[..len];
    let ty = u16::from_le_bytes([request[4], request[5]]) as u32;
    let flags = u16::from_le_bytes([request[6], request[7]]) as u32;
    if flags & NLM_F_REQUEST == 0 {
        return Vec::new();
    }
    let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
    // rtgenmsg's family (rtmsg's too): IPv6 has no addresses or routes
    // here, so NLMSG_DONE alone.
    let ipv6 = request.get(NLMSG_HDRLEN) == Some(&(AF_INET6 as u8));
    let of_family = |dump: &[u8]| {
        let done = &dump[dump.len() - DONE_LEN..];
        if ipv6 { done.to_vec() } else { dump.to_vec() }
    };
    let mut answer = if dump && ty == RTM_GETLINK as u32 {
        LINKS.to_vec()
    } else if dump && ty == RTM_GETADDR as u32 {
        of_family(ADDRS)
    } else if dump && ty == RTM_GETROUTE as u32 {
        of_family(ROUTES)
    } else if let Some(one) = link(request).filter(|_| !dump && ty == RTM_GETLINK as u32) {
        one
    } else {
        crate::missing!("netlink route request {ty}, flags {flags:#x}");
        // struct nlmsghdr (no flags; the sequence and port set below), then
        // struct nlmsgerr: the error and the request echoed.
        let error = (-(EOPNOTSUPP as i32)).to_le_bytes();
        let len = (NLMSG_HDRLEN + error.len() + len) as u32;
        let ty = (NLMSG_ERROR as u16).to_le_bytes();
        [&len.to_le_bytes()[..], &ty, &[0; 10], &error, request].concat()
    };
    let mut at = 0;
    while at < answer.len() {
        let message = &mut answer[at..];
        message[NLMSG_SEQ].copy_from_slice(&request[NLMSG_SEQ]);
        message[NLMSG_PORT].fill(0);
        at += u32::from_le_bytes(message[..4].try_into().unwrap()) as usize;
    }
    answer
}

/// struct ifinfomsg's index, after its family, padding, and type.
const IFI_INDEX: Range<usize> = NLMSG_HDRLEN + 4..NLMSG_HDRLEN + 8;

/// The interface a request's struct ifinfomsg names by its index
/// (iproute2's `ip route` names a route's device so): its message of the
/// dump, flags 0 (not one of many), or None if there is none.
fn link(request: &[u8]) -> Option<Vec<u8>> {
    let index = request.get(IFI_INDEX)?;
    let mut at = 0;
    while at < LINKS.len() - DONE_LEN {
        let len = u32::from_le_bytes(LINKS[at..at + 4].try_into().unwrap()) as usize;
        let message = &LINKS[at..at + len];
        if &message[IFI_INDEX] == index {
            let mut one = message.to_vec();
            one[NLMSG_FLAGS].fill(0);
            return Some(one);
        }
        at += len;
    }
    None
}
