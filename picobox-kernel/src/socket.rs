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
//! `State`.
//!
//! Sections, in order:
//! - Sockets: `Socket` and its `State`.
//! - The socket syscalls.
//! - Sockets as files: send, receive, readiness.
//! - Connections inside the guest: loopback, Unix sockets, socketpairs.
//! - Route netlink: a container's answers, canned.
//! - Messages: `sendmsg`, `sendmmsg`, `recvmsg`, and control messages.
//! - Addresses: socket addresses read and written back.
use crate::file::{Backing, OpenFileRef};
use crate::fs::{self, Body};
use crate::net::{self, HostChannel, Inet};
use crate::pipe::{self, Pipe, PipeEnds, PipeRef, Received};
use crate::wait::{self, would_block};
use crate::{OneCpu, Result, Unchecked, fd, user};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::mem::offset_of;
use core::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::*;
use linux_raw_sys::net::*;
use linux_raw_sys::netlink::*;
use picobox_abi::*;

// ## Sockets

pub struct Socket {
    /// SOCK_STREAM, SOCK_DGRAM, or SOCK_SEQPACKET (a socketpair's).
    ty: u32,
    family: u32,
    /// Its own address, once bound or accepted: a Unix socket's path, which
    /// its file there holds (`fs::Body::Socket`); a port or an abstract
    /// name, which `NAMES` holds until the socket drops; or, for an accepted
    /// socket, its listener's address.
    local: Option<Addr>,
    state: State,
    /// Options set, by level and name: they change nothing here, but read
    /// back as set (gRPC checks TCP_NODELAY so).
    options: BTreeMap<(u32, u32), u32>,
    /// Its number, which its fstat gives (`fs::new_ino`).
    pub ino: u64,
}

enum State {
    /// Inside the guest, neither listening nor connected: where a Unix
    /// socket starts.
    Unconnected,
    /// Connections from inside the guest waiting for `accept`, how many
    /// ever came, and listen's backlog (past it a connect waits: see
    /// `connect_inside`); and an internet socket's listener on the host's
    /// loopback, whose connections `accept` takes once the queue is empty.
    /// The host listener is none for an environment started with
    /// `--no-publish`, when the host's port is taken, or when a branch of a
    /// restored or replayed snapshot lost it. `cred`, the listening
    /// process's credentials, is what a connection's client reads by
    /// SO_PEERCRED.
    Listening {
        queue: VecDeque<SocketRef>,
        connections: u64,
        backlog: usize,
        host: Option<HostChannel>,
        cred: ucred,
    },
    /// A stream connected inside the guest (below) to `peer`, where `cred`
    /// is the peer process's credentials as it connected or listened
    /// (SO_PEERCRED); or a route netlink socket (`peer` `Addr::Netlink`),
    /// whose answers (`route`) wait in a pipe of its own, one message for
    /// each request.
    Connected { ends: PipeEnds, peer: Addr, cred: ucred },
    /// A Unix datagram socket. Its pipe is its own queue of datagrams; a
    /// send puts its datagram in the queue of the socket bound at the
    /// address given (`unix_datagram`), or at the `peer` it connected to.
    /// Its write half only says whether it may send.
    Datagram { ends: PipeEnds, peer: Option<Addr> },
    /// A fixed VMM channel (`boot_channel`), written as output is, with all
    /// bytes taken. It is CONTROL, our init's fd 0 (a run's program's
    /// stdin), which is also read as a host socket is, its first message
    /// coming from the boot (`net::read_control`); or STDOUT or STDERR.
    Fixed(Channel),
    /// The VMM's: where an internet socket starts, its connection a
    /// channel the VMM dials. It is hung up once the socket listens or
    /// connects inside the guest instead.
    Host(Inet),
}

pub type SocketRef = Rc<RefCell<Socket>>;

/// The type's bits in `socket`'s and `socketpair`'s type argument; the
/// rest are SOCK_NONBLOCK and SOCK_CLOEXEC.
const TYPE_MASK: u32 = 0xf;

impl Socket {
    /// A socket numbered `ino` (`fs::new_ino`'s).
    fn new(ty: u32, family: u32, state: State, ino: u64) -> Socket {
        Socket { ty, family, local: None, state, options: BTreeMap::new(), ino }
    }

    /// The peer's address, once connected (or connecting).
    fn peer(&self) -> Option<Addr> {
        match &self.state {
            State::Connected { peer, .. } => Some(peer.clone()),
            State::Datagram { peer, .. } => peer.clone(),
            State::Fixed(_) => Some(Addr::Unnamed),
            State::Host(Inet::Connecting(_, peer) | Inet::Connected(_, peer)) => {
                Some(Addr::Inet(*peer))
            }
            State::Host(Inet::Datagram { peer, .. }) => peer.map(Addr::Inet),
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
    // Its number first: a Unix datagram socket's pipe takes the next.
    let ino = crate::fs::new_ino();
    let state = match (family, ty) {
        // A Unix socket stays in the guest; a stream is all programs needed.
        (AF_UNIX, SOCK_STREAM) => State::Unconnected,
        (AF_UNIX, SOCK_DGRAM) => {
            let pipe = Pipe::datagram();
            State::Datagram { ends: PipeEnds::open(Some(&pipe), Some(&pipe)), peer: None }
        }
        (AF_INET | AF_INET6, SOCK_STREAM | SOCK_DGRAM)
            if protocol == 0 || protocol == own || ping =>
        {
            State::Host(Inet::new(ty, ping))
        }
        (AF_NETLINK, SOCK_RAW | SOCK_DGRAM) if protocol as u32 == NETLINK_ROUTE => {
            let pipe = Pipe::packets();
            let ends = PipeEnds::open(Some(&pipe), Some(&pipe));
            State::Connected { ends, peer: Addr::Netlink, cred: crate::task::ucred() }
        }
        // Anything else: another netlink protocol (audit, sock_diag) as one
        // not built in, which libaudit takes for no audit; and raw sockets,
        // other internet protocols, and other families, as no family.
        _ => {
            let e = if family == AF_NETLINK { EPROTONOSUPPORT } else { EAFNOSUPPORT };
            return Err(missing!(e, "socket({family}, {ty}, {protocol})"));
        }
    };
    install(Rc::new(RefCell::new(Socket::new(ty, family, state, ino))), flags)
}

/// Two connected Unix sockets: SOCK_STREAM (node uses them for its
/// children's stdio) or SOCK_SEQPACKET (Rust's spawning).
pub fn socketpair(domain: u64, type_and_flags: u64, sv: u64) -> Result<u64> {
    let flags = type_and_flags as u32;
    let ty = flags & TYPE_MASK;
    if domain as u32 != AF_UNIX || !matches!(ty, SOCK_STREAM | SOCK_SEQPACKET) {
        return Err(missing!(EOPNOTSUPP, "socketpair({domain}, {ty})"));
    }
    fd::install_pair(sv, pair(ty), |end| install(Rc::new(RefCell::new(end)), flags))
}

/// Bind to one of the guest's own addresses, which is kept here. A host
/// socket's bind never reaches the VMM (binding to any address and port 0,
/// as resolvers do before sending, is what the host does anyway).
pub fn bind(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if let State::Connected { peer: Addr::Netlink, .. } = s.state {
        // Port id 0, the kernel's, which its answers carry too: its name
        // bound or not (`unbound_name`).
        return Ok(0);
    }
    if s.local.is_some() {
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
            missing!("a datagram socket's bind (datagrams to it are lost)");
        }
        bind_port(&socket, &mut s, inet_addr(addr).ok_or(EAFNOSUPPORT)?)?;
    }
    Ok(0)
}

/// Listening is inside the guest, and for an internet socket also on the
/// host's 127.0.0.1, at the same port; a host socket is closed. Listening
/// again keeps the queue, with the new backlog.
pub fn listen(fd: u64, backlog: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    if s.ty != SOCK_STREAM {
        return Err(EOPNOTSUPP);
    }
    // At most somaxconn, as on Linux; a negative backlog, read as unsigned,
    // is cut to it too.
    let backlog = (backlog as u32).min(SOMAXCONN) as usize;
    match &mut s.state {
        State::Listening { backlog: old, .. } => {
            *old = backlog;
            return Ok(0);
        }
        State::Unconnected | State::Host(_) => {}
        _ => return Err(EINVAL),
    }
    // A free port, which connects find the listener by.
    if s.local.is_none() && s.family != AF_UNIX {
        let any = any_ip(s.family);
        bind_port(&socket, &mut s, any)?;
    }
    // Replacing a host socket closes it.
    let host = match &s.local {
        Some(Addr::Inet(at)) => net::listen(at.port())?,
        _ => None,
    };
    let cred = crate::task::ucred();
    s.state = State::Listening { queue: VecDeque::new(), connections: 0, backlog, host, cred };
    Ok(0)
}

/// Flags other than SOCK_NONBLOCK and SOCK_CLOEXEC are EINVAL, before the
/// fd is looked at, as on Linux (stress-ng's sock passes ~0, and blocked a
/// day).
pub fn accept4(fd: u64, addr: u64, addr_len: u64, flags: u64) -> Result<u64> {
    if flags & !((O_NONBLOCK | O_CLOEXEC) as u64) != 0 {
        return Err(EINVAL);
    }
    let (socket, nonblock) = socket_of(fd, 0)?;
    let s = &mut *socket.borrow_mut();
    let State::Listening { queue, host, .. } = &mut s.state else { return Err(EINVAL) };
    wait::wait_on(wait::Key::Ino(s.ino)); // a connect wakes it
    let conn = if let Some(conn) = queue.pop_front() {
        conn
    } else {
        let accepted = host.as_ref().ok_or(would_block(nonblock))?.accept();
        // A branch's copy: the host's listener is gone, the guest's stays.
        if matches!(accepted, Err(ECONNRESET)) {
            *host = None;
        }
        let none_yet = |e| if matches!(e, EAGAIN | ECONNRESET) { would_block(nonblock) } else { e };
        let (channel, peer) = accepted.map_err(none_yet)?;
        // An IPv6 socket's IPv4 peer is IPv4-mapped, as Linux gives it.
        let peer = match peer {
            SocketAddr::V4(v4) if s.family == AF_INET6 => {
                SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
            }
            _ => peer,
        };
        let state = State::Host(Inet::Connected(channel, peer));
        let mut conn = Socket::new(s.ty, s.family, state, crate::fs::new_ino());
        conn.local = s.local.clone();
        Rc::new(RefCell::new(conn))
    };
    wait::wake(wait::Key::Room(s.ino)); // room for a connect
    if addr != 0 {
        user::write_with_len(&conn.borrow().peer().unwrap().bytes(), addr, addr_len)?;
    }
    // With no fd for it, the connection is dropped, where Linux's stays
    // queued: left queued, the listener would be readable again at once,
    // and a server's poll loop would spin.
    let dropped = || missing!("an accepted connection with no fd for it, dropped");
    install(conn, flags as u32).inspect_err(|_| dropped())
}

/// Connecting inside the guest is done at once, to a listener's queue;
/// outside, the VMM connects (`Inet::connect`). A stream to our own
/// address with no listener on the port is refused: the guest's loopback
/// is its own, as a container's, never the host's.
pub fn connect(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, 0)?;
    let s = &mut *socket.borrow_mut();
    let addr = user_sockaddr(addr, len)?;
    if is_family(addr, AF_UNSPEC) && matches!(s.state, State::Host(_)) {
        // Dissolving the association (glibc's getaddrinfo does, to reuse a
        // socket), its channel hung up; the next connect makes a new one.
        let ping = matches!(s.state, State::Host(Inet::Datagram { ping: true, .. }));
        s.state = State::Host(Inet::new(s.ty, ping));
        return Ok(0);
    }
    if let State::Datagram { ends, peer } = &mut s.state {
        // Connecting only names the peer.
        unix_datagram(&socket, ends, addr)?;
        *peer = Some(Addr::Unix(unix_path(addr)?.to_vec()));
        return Ok(0);
    }
    match &s.state {
        // A stream connects once, where a datagram socket may connect
        // again, to another peer.
        State::Connected { .. } | State::Fixed(_) => return Err(EISCONN),
        State::Host(Inet::Connected(..)) => return Err(EISCONN),
        State::Listening { .. } => return Err(EINVAL),
        _ => {}
    }
    if s.family == AF_UNIX {
        // ENOENT with no file there, ECONNREFUSED with no listener (an
        // abstract name no one bound too, after which libxcb tries the X
        // server's path).
        let listener = unix_bound(addr)?.filter(|l| can_accept(&socket, l)).ok_or(ECONNREFUSED)?;
        let peer = Addr::Unix(unix_path(addr)?.to_vec());
        connect_inside(&socket, s, &listener, peer, nonblock)?;
        return Ok(0);
    }
    let mut at = inet_addr(addr).ok_or(EAFNOSUPPORT)?;
    // Any address (0.0.0.0, ::) means loopback to reach, as on Linux, and
    // so do the peer and the source the listener sees.
    match &mut at {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => v4.set_ip(Ipv4Addr::LOCALHOST),
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => v6.set_ip(Ipv6Addr::LOCALHOST),
        _ => {}
    }
    // Only a stream has a listener to reach (a datagram's send refuses it:
    // `Inet::send`).
    if is_own_addr(at) && s.ty == SOCK_STREAM {
        let listener = port_listener(&socket, at).ok_or(ECONNREFUSED)?;
        connect_inside(&socket, s, &listener, Addr::Inet(at), nonblock)?;
        return Ok(0);
    }
    let State::Host(host) = &mut s.state else { unreachable!("an internet socket not the host's") };
    host.connect(s.family, at, nonblock)
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u32, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let bytes = user::bytes(buf, len as usize)?;
    let to = user_sockaddr(addr, addr_len)?;
    send(&socket, nonblock, bytes, to, Vec::new(), flags)
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u32, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let received = recv(&socket, user::bytes_mut(buf, len as usize)?, nonblock, flags)?;
    if addr != 0 {
        user::write_with_len(&received.from, addr, addr_len)?;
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
        // Closing a direction drops that half of the connection, held as
        // `PipeEnds` of its own, whose drop counts that end closed.
        State::Connected { ends, .. } | State::Datagram { ends, .. } => {
            let rx = ends.rx.take_if(|_| how != SHUT_WR);
            let tx = ends.tx.take_if(|_| how != SHUT_RD);
            drop(PipeEnds { rx, tx });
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
    let name = s.local.clone().unwrap_or_else(|| unbound_name(s.family, s.peer().as_ref()));
    user::write_with_len(&name.bytes(), addr, addr_len)?;
    Ok(0)
}

pub fn getpeername(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let name = match &s.state {
        // Connecting isn't connected, as Linux's SYN_SENT.
        State::Host(Inet::Connecting(..)) => None,
        _ => s.peer(),
    };
    user::write_with_len(&name.ok_or(ENOTCONN)?.bytes(), addr, addr_len)?;
    Ok(0)
}

/// Options are kept for getsockopt to read back, and change nothing (the
/// host socket keeps its defaults) except SO_PASSCRED on a Unix socket,
/// whose reads then come with the sender's credentials (`recv`; Chrome
/// sets it on a socketpair, and finds a zygote child's pid that way). Each
/// is logged as missing, once, except those that are harmless to leave.
pub fn setsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let key = (level as u32, name as u32);
    match key {
        // Harmless: Nagle is off on the host's streams always (live.rs),
        // a binding is the guest's own whatever SO_REUSEADDR and V6ONLY
        // say (SO_REUSEPORT's shared port isn't there: logged), the host's
        // buffers size themselves, IP_TOS only marks, and SO_PASSCRED is
        // taken (on a Unix socket, its meaning).
        (SOL_SOCKET, SO_REUSEADDR | SO_RCVBUF | SO_SNDBUF | SO_PASSCRED) => {}
        (SOL_TCP, TCP_NODELAY) | (SOL_IPV6, IPV6_V6ONLY) | (SOL_IP, IP_TOS) => {}
        _ => missing!("setsockopt({level}, {name})"),
    }
    let mut s = socket.borrow_mut();
    if len >= 4 {
        s.options.insert(key, user::read_struct::<u32>(val)?);
    }
    Ok(0)
}

/// SO_TYPE is the type; SO_ERROR tells how a non-blocking connect went
/// (else no error); SO_SNDBUF, never set, is a connection's room
/// (Thunderbird's IPC aborts on 0). Any other option reads as set, or else
/// as 0, logged as missing, because Linux has its own (iperf3 reads
/// TCP_MAXSEG's 0 as "nonsense").
pub fn getsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let mut s = socket.borrow_mut();
    let key = (level as u32, name as u32);
    let set = s.options.get(&key).copied();
    let int = |value: u32| value.to_le_bytes().to_vec();
    let value = match key {
        // How a connect that went on went: 0 if done or going on, else its
        // error (and then not connected).
        (SOL_SOCKET, SO_ERROR) => int(match &mut s.state {
            State::Host(host @ Inet::Connecting(..)) => host.advance_connect().err().unwrap_or(0),
            _ => 0,
        }),
        // The peer's credentials (dbus-daemon reads its client's pid and
        // uid by them); for a socket not connected inside the guest, the
        // caller's own.
        (SOL_SOCKET, SO_PEERCRED) => ucred_bytes(match &s.state {
            State::Connected { cred, .. } => *cred,
            _ => crate::task::ucred(),
        }),
        (SOL_SOCKET, SO_TYPE) => int(s.ty),
        (SOL_SOCKET, SO_SNDBUF) => int(set.unwrap_or(pipe::CAPACITY as u32)),
        // None, because sshd reads the connection's IP options and refuses
        // any it finds (a source route), even 8 zero bytes.
        (SOL_IP, IP_OPTIONS) => Vec::new(),
        _ => int(set.unwrap_or_else(|| {
            missing!("getsockopt({level}, {name})");
            0
        })),
    };
    user::write_with_len(&value, val, len)?;
    Ok(0)
}

/// An open file of the VMM's `channel` from boot, a Unix stream socket's
/// (CONTROL, STDOUT, or STDERR: pid 1's, `fd::init`).
pub fn boot_channel(channel: Channel) -> OpenFileRef {
    let state = State::Fixed(channel);
    let socket = Socket::new(SOCK_STREAM, AF_UNIX, state, crate::fs::new_ino());
    crate::file::open_file(Backing::Socket(Rc::new(RefCell::new(socket))), O_RDWR)
}

/// Whether /proc/self/fd/N of `socket` opens it again: a VMM channel's
/// (`/dev/stdin`, `/dev/stdout`, which scripts use); no other socket, as
/// Linux's. (/proc/<pid>/fd is the caller's alone, so no command reaches
/// init's CONTROL.)
pub fn is_reopenable(socket: &SocketRef) -> bool {
    matches!(socket.borrow().state, State::Fixed(_))
}

/// An fd for `socket`; `flags` may have SOCK_NONBLOCK and SOCK_CLOEXEC.
fn install(socket: SocketRef, flags: u32) -> Result<u64> {
    fd::install_backing(Backing::Socket(socket), O_RDWR, flags)
}

/// An fd's socket, and whether a call on it that would block fails
/// instead (O_NONBLOCK, or `flags`' MSG_DONTWAIT).
fn socket_of(fd: u64, flags: u32) -> Result<(SocketRef, bool)> {
    let file = fd::hold(fd)?;
    let open = file.borrow();
    let nonblock = open.nonblock() || flags & MSG_DONTWAIT != 0;
    let Backing::Socket(socket) = &open.backing else { return Err(ENOTSOCK) };
    Ok((socket.clone(), nonblock))
}

// ## Sockets as files
//
// What the file calls (`file.rs`, `fd.rs`, `poll.rs`) use: sockets as
// files.

/// A send, to `to` if not empty, or else to the peer, and SIGPIPE if the
/// reader is gone, unless `flags` has MSG_NOSIGNAL.
pub fn send(
    socket: &SocketRef,
    nonblock: bool,
    bytes: &[u8],
    to: &[u8],
    files: Vec<OpenFileRef>,
    flags: u32,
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
            if s.local.is_some() {
                missing!("a Unix datagram's sender (received as unnamed)");
            }
            // A receiver shut for reading is refused (Linux's EPIPE).
            let queue = unix_datagram(socket, ends, &to)?.ok_or(ECONNREFUSED)?;
            return pipe::write(&queue, bytes, files, nonblock).map(|n| n as u64);
        }
        // A request's answer, into the socket's own pipe; files passed go
        // nowhere.
        State::Connected { ends, peer: Addr::Netlink, .. } => {
            // A bound on the heap: an error's answer echoes the request.
            // Linux's limit is its send buffer's, 208 KiB, and no request
            // is near.
            if bytes.len() >= MAX_SEND {
                return Err(EMSGSIZE);
            }
            // An answer with no room is the pipe's EAGAIN (Linux's ENOBUFS).
            let answer = route(bytes);
            ends.send(&answer, Vec::new(), true).map(|_| bytes.len() as u64)
        }
        State::Connected { ends, .. } => ends.send(bytes, files, nonblock).map(|n| n as u64),
        State::Host(host) => host.send(s.family, bytes, to, nonblock, s.ino),
        State::Fixed(channel) => Ok(output(*channel, bytes)),
        _ => Err(if to.is_empty() { ENOTCONN } else { ENETUNREACH }),
    };
    if flags & MSG_NOSIGNAL != 0 { sent } else { crate::signal::sigpipe(sent) }
}

/// Send bytes out on a VMM channel from boot, all of them taken, a SEND at
/// a time, with none after a SEND that absorbed a fault (a huge buffer
/// over a gap would go out as zeros without end).
fn output(channel: Channel, bytes: &[u8]) -> u64 {
    for chunk in bytes.chunks(MAX_SEND).take_while(|_| !user::absorbed()) {
        crate::hypercall::output(channel, chunk);
    }
    bytes.len() as u64
}

/// A receive: the bytes, who sent them, and what came with them. A peek
/// (MSG_PEEK in `flags`) leaves the bytes for the next receive: wget reads
/// a response's head that way, and Chromium and chromedriver peek over
/// loopback. A datagram's receive in the guest with MSG_TRUNC returns its
/// whole length (`pipe::PipeEnds::recv`).
pub fn recv(socket: &SocketRef, out: &mut [u8], nonblock: bool, flags: u32) -> Result<Received> {
    if flags & (MSG_WAITALL | MSG_OOB | MSG_ERRQUEUE) != 0 {
        missing!("recv's flags {flags:#x} (MSG_WAITALL, MSG_OOB, MSG_ERRQUEUE ignored)");
    }
    let s = &mut *socket.borrow_mut();
    let passcred = s.options.get(&(SOL_SOCKET, SO_PASSCRED)).is_some_and(|&on| on != 0);
    let (ends, from) = match &mut s.state {
        // An unnamed sender's address is empty, as Linux gives it.
        State::Connected { ends, peer, .. } if *peer == Addr::Unnamed => (ends, Vec::new()),
        State::Connected { ends, peer, .. } => (ends, peer.bytes()),
        // A datagram's sender is not kept: unnamed too.
        State::Datagram { ends, .. } => (ends, Vec::new()),
        State::Host(host) => return host.recv(out, nonblock, flags, 0, s.ino),
        State::Fixed(Channel::CONTROL) => {
            let len = net::read_control(out, nonblock)? as u64;
            return Ok(Received { len, ..Default::default() });
        }
        _ => return Err(ENOTCONN),
    };
    Ok(Received { from, ..ends.recv(out, nonblock, flags, passcred)? })
}

/// What a read would get now (FIONREAD), from a socket connected inside
/// the guest; None for any other.
pub fn unread(socket: &SocketRef) -> Option<usize> {
    match &socket.borrow().state {
        State::Connected { ends, .. } | State::Datagram { ends, .. } => Some(ends.unread()),
        _ => None,
    }
}

/// How much a send may put in now: the in-guest stream's room, or EPIPE
/// if its send must fail so (shut for writing, or no reader left); no
/// limit for any other (a Unix datagram socket sends into others' pipes,
/// not its own).
pub fn room(socket: &SocketRef) -> Result<usize> {
    match &socket.borrow().state {
        State::Connected { ends, .. } if ends.tx.is_none() => Err(EPIPE),
        State::Connected { ends, .. } => ends.room(),
        _ => Ok(usize::MAX),
    }
}

/// Whether `socket` can be read (or accepted from), and written, now, as
/// POLL bits; and POLLHUP for a stream never connected, which is then writable, as on
/// Linux (its receive is ENOTCONN, and a host stream's send EPIPE), or a
/// host socket's error or hangup. A listener whose host channel is lost
/// lets the channel go.
pub fn ready(socket: &SocketRef) -> u32 {
    let s = &mut *socket.borrow_mut();
    match &mut s.state {
        // Writable always, sending into others' pipes (not as Linux's,
        // which asks the connected peer's).
        State::Datagram { ends, .. } => (ends.ready() & POLLIN) | POLLOUT,
        // Once its peer's writing is shut, it reads to the end: POLLIN and
        // POLLRDHUP; shut both ways, POLLHUP too, as on Linux.
        State::Connected { ends, .. } => {
            let ended = ends.ended();
            let rdhup = if ended { POLLIN | POLLRDHUP } else { 0 };
            let hup = if ended && ends.room() == Err(EPIPE) { POLLHUP } else { 0 };
            ends.ready() | rdhup | hup
        }
        State::Listening { queue, host, .. } => {
            wait::wait_on(wait::Key::Ino(s.ino)); // a connect wakes it
            // A branch's copy: the host's listener is gone, the guest's
            // stays, readable for its queue alone (as accept4 finds it).
            if host.as_ref().is_some_and(HostChannel::is_lost) {
                *host = None;
            }
            let waiting = !queue.is_empty() || host.as_ref().is_some_and(HostChannel::can_accept);
            if waiting { POLLIN } else { 0 }
        }
        State::Unconnected | State::Host(Inet::Unconnected) => POLLOUT | POLLHUP,
        State::Host(host) => host.ready(s.ino),
        State::Fixed(Channel::CONTROL) if net::control_ready() => POLLIN | POLLOUT,
        State::Fixed(_) => POLLOUT,
    }
}

/// The events that ever came to `socket` (`OpenFile::events`).
pub fn events(socket: &SocketRef) -> u64 {
    let connections = match &socket.borrow().state {
        State::Connected { ends, .. } | State::Datagram { ends, .. } => {
            return ends.events();
        }
        State::Listening { connections, .. } => *connections,
        _ => 0,
    };
    connections + channel(socket).map_or(0, net::edges)
}

/// The host channel a poll of `socket` asks about (`net::poll_ready`), if any.
pub fn channel(socket: &SocketRef) -> Option<Channel> {
    match &socket.borrow().state {
        State::Host(host) => host.channel().map(|c| c.id),
        State::Listening { host, .. } => host.as_ref().map(|c| c.id),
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
// pipes (`PipeEnds`), one each way.

/// The guest's sockets bound to a name, each until it drops; a Unix
/// socket bound at a path is held by its file there instead (`bind_path`).
static NAMES: Unchecked<BTreeMap<Name, Weak<RefCell<Socket>>>> = Unchecked::new(BTreeMap::new());

/// A bound socket's key in `NAMES`.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Name {
    /// Its family, type, and port, as each protocol has its own ports.
    Port(u32, u32, u16),
    /// A Unix socket's abstract name (its leading NUL kept): Linux's
    /// abstract namespace, of all types.
    Abstract(Vec<u8>),
}

/// A socket bound to a name lets the name go as it drops. The name's entry
/// is its own if it is dead now (an `Rc`'s count is 0 while its value
/// drops, and only a dropping socket's entry can be dead), whereas an
/// accepted socket's entry (named as its listener) is the listener's, alive.
impl Drop for Socket {
    fn drop(&mut self) {
        // A connect waiting for room finds no listener now: refused.
        if matches!(self.state, State::Listening { .. }) {
            wait::wake(wait::Key::Room(self.ino));
        }
        let name = match &self.local {
            Some(Addr::Inet(at)) => Name::Port(self.family, self.ty, at.port()),
            Some(Addr::Unix(path)) if is_abstract(path) => Name::Abstract(path.clone()),
            _ => return,
        };
        let names = NAMES.get();
        if names.get(&name).is_some_and(|entry| entry.strong_count() == 0) {
            names.remove(&name);
        }
    }
}

/// The most a listen's backlog may be, Linux's net.core.somaxconn.
const SOMAXCONN: u32 = 4096;

/// Linux's ephemeral ports, which a bind to port 0 picks from.
const EPHEMERAL: Range<u16> = 32768..61000;
/// Where `free_port`'s next search starts.
static NEXT_PORT: OneCpu<Cell<u16>> = OneCpu(Cell::new(EPHEMERAL.start));

/// Bind `socket` (whose fields are `s`) to a Unix socket's `addr`: a name
/// at the path, or an abstract one in `NAMES` (systemd 245's NSS module
/// binds one as a lock in a group lookup, and glibc aborts useradd if that
/// bind fails). The name holds the socket (weakly), and connects follow it.
fn bind_path(socket: &SocketRef, s: &mut Socket, addr: &[u8]) -> Result<()> {
    let path = unix_path(addr)?;
    if is_abstract(path) {
        let name = Name::Abstract(path.to_vec());
        let names = NAMES.get();
        if names.contains_key(&name) {
            return Err(EADDRINUSE);
        }
        names.insert(name, Rc::downgrade(socket));
    } else {
        let mode = S_IFSOCK | fd::umasked(0o777);
        fs::walk_to(AT_FDCWD as u64, path)
            .and_then(|w| fs::create(&w, mode, Body::Socket(Rc::downgrade(socket))))
            .map_err(|e| if e == EEXIST { EADDRINUSE } else { e })?;
    }
    s.local = Some(Addr::Unix(path.to_vec()));
    Ok(())
}

/// Bind `socket` (whose fields are `s`) to a port at one of the guest's
/// own addresses, `at`; port 0 picks a free one.
fn bind_port(socket: &SocketRef, s: &mut Socket, at: SocketAddr) -> Result<()> {
    if !is_own_addr(at) {
        return Err(EADDRNOTAVAIL);
    }
    // Ports are kept per family, as Linux keeps them when IPv6 is IPv6 only
    // (Redis binds 0.0.0.0 and [::] to one port), and per type.
    let names = NAMES.get();
    let taken = |port| names.contains_key(&Name::Port(s.family, s.ty, port));
    let port = match at.port() {
        0 => free_port(taken)?,
        p if taken(p) => return Err(EADDRINUSE),
        p => p,
    };
    names.insert(Name::Port(s.family, s.ty, port), Rc::downgrade(socket));
    s.local = Some(Addr::Inet(SocketAddr::new(at.ip(), port)));
    Ok(())
}

/// An ephemeral port not `taken`, for a bind to port 0: the next after the
/// last one picked, not the lowest, so a port bound and closed isn't picked
/// again at once (Jupyter finds free ports so, and wants each different).
fn free_port(taken: impl Fn(u16) -> bool) -> Result<u16> {
    let next = NEXT_PORT.get();
    let mut search = (next..EPHEMERAL.end).chain(EPHEMERAL.start..next);
    let port = search.find(|&p| !taken(p)).ok_or(EADDRINUSE)?;
    NEXT_PORT.set(if port + 1 == EPHEMERAL.end { EPHEMERAL.start } else { port + 1 });
    Ok(port)
}

/// Whether `socket` can connect to `listener`: it listens, and is another.
fn can_accept(socket: &SocketRef, listener: &SocketRef) -> bool {
    !Rc::ptr_eq(listener, socket) && matches!(listener.borrow().state, State::Listening { .. })
}

/// The queue of the Unix datagram socket bound at a path (None if it is
/// shut for reading), found as connect finds a listener: `EPROTOTYPE` if
/// the socket there is a stream; `own`'s queue if it is `socket` itself,
/// whose state the caller holds.
fn unix_datagram(socket: &SocketRef, own: &PipeEnds, addr: &[u8]) -> Result<Option<PipeRef>> {
    let bound = unix_bound(addr)?.ok_or(ECONNREFUSED)?;
    if Rc::ptr_eq(&bound, socket) {
        return Ok(own.rx.clone());
    }
    match &bound.borrow().state {
        State::Datagram { ends, .. } => Ok(ends.rx.clone()),
        _ => Err(EPROTOTYPE),
    }
}

/// The socket bound at a Unix address's path, if any: ENOENT with no file
/// there; or the one bound to its abstract name.
fn unix_bound(addr: &[u8]) -> Result<Option<SocketRef>> {
    let path = unix_path(addr)?;
    if is_abstract(path) {
        let name = Name::Abstract(path.to_vec());
        return Ok(NAMES.get().get(&name).and_then(Weak::upgrade));
    }
    let vnode = fs::lookup_at(AT_FDCWD as u64, path, true)?;
    let Body::Socket(socket) = &vnode.borrow().body else { return Ok(None) };
    Ok(socket.upgrade())
}

/// The listener on `at`'s port, `at` being one of the guest's own
/// addresses.
fn port_listener(socket: &SocketRef, at: SocketAddr) -> Option<SocketRef> {
    // An IPv6 listener takes IPv4 connections too, as Linux's do unless
    // IPv6 only.
    let families: &[u32] = if at.is_ipv4() { &[AF_INET, AF_INET6] } else { &[AF_INET6] };
    let names = NAMES.get();
    families
        .iter()
        .filter_map(|&family| names.get(&Name::Port(family, SOCK_STREAM, at.port()))?.upgrade())
        .find(|listener| can_accept(socket, listener))
}

/// Connect `socket` (whose fields are `s`) to `listener`, at `peer`: two
/// pipes, one each way, with the server's end in the listener's queue for
/// `accept`. An internet socket not bound is bound at the address it
/// connects to, as Linux picks the source, and one bound to any address of
/// the same family is from then on bound to the one it reached (Redis lets
/// only loopback peers in). A Unix socket's pipes carry messages, as a
/// socketpair's do, so files pass (Python's multiprocessing forkserver
/// passes fds this way), and so do credentials once connected with
/// SO_PASSCRED (`setsockopt`). A full queue (`network.md`) takes no more,
/// except a non-blocking TCP connect: Linux's is EINPROGRESS until there is
/// room, a state not kept here.
fn connect_inside(
    socket: &SocketRef,
    s: &mut Socket,
    listener: &SocketRef,
    peer: Addr,
    nonblock: bool,
) -> Result<()> {
    let l = &mut *listener.borrow_mut();
    let State::Listening { queue, connections, backlog, cred, .. } = &mut l.state else {
        unreachable!()
    };
    let bounded = s.family == AF_UNIX || !nonblock;
    if bounded && queue.len() > *backlog {
        wait::wait_on(wait::Key::Room(l.ino));
        return Err(would_block(nonblock));
    }
    if let Addr::Inet(to) = peer {
        match &mut s.local {
            None => bind_port(socket, s, SocketAddr::new(to.ip(), 0))?,
            Some(Addr::Inet(local))
                if local.ip().is_unspecified() && local.is_ipv4() == to.is_ipv4() =>
            {
                local.set_ip(to.ip());
            }
            _ => {}
        }
    }
    let pipe = || if s.family == AF_UNIX { Pipe::stream() } else { Pipe::new() };
    let (to_server, to_client) = (pipe(), pipe());
    let server_ends = PipeEnds::open(Some(&to_server), Some(&to_client));
    let client_address = s.local.clone().unwrap_or(Addr::Unnamed);
    let client = crate::task::ucred();
    let server_state = State::Connected { ends: server_ends, peer: client_address, cred: client };
    let mut server = Socket::new(s.ty, s.family, server_state, crate::fs::new_ino());
    server.local = l.local.clone();
    queue.push_back(Rc::new(RefCell::new(server)));
    *connections += 1;
    let client_ends = PipeEnds::open(Some(&to_client), Some(&to_server));
    s.state = State::Connected { ends: client_ends, peer, cred: *cred };
    wait::wake(wait::Key::Ino(l.ino));
    Ok(())
}

/// Two Unix sockets connected to each other, each reading what the other
/// writes: SOCK_STREAM, or SOCK_SEQPACKET's messages.
fn pair(ty: u32) -> [Socket; 2] {
    let pipe = if ty == SOCK_SEQPACKET { Pipe::packets } else { Pipe::stream };
    let (a, b) = (pipe(), pipe());
    [(&a, &b), (&b, &a)].map(|(rx, tx)| {
        let ends = PipeEnds::open(Some(rx), Some(tx));
        let state = State::Connected { ends, peer: Addr::Unnamed, cred: crate::task::ucred() };
        Socket::new(ty, AF_UNIX, state, crate::fs::new_ino())
    })
}

// ## Route netlink
//
// A route netlink socket's answers, which a send puts in the socket's own
// pipe: a container's, canned in data/.

/// A route netlink socket's dumps, as a container on Docker's network has
/// them (Docker 29, Linux 7.0,): lo (127.0.0.1/8, index 1) and
/// eth0 (172.17.0.2/16, index 2), each dump's messages then NLMSG_DONE:
/// RTM_GETLINK's, and RTM_GETADDR's and RTM_GETROUTE's of IPv4 alone (the
/// guest has no IPv6). Made by data/make.sh.
const LINKS: &[u8] = include_bytes!("../data/rtm_getlink.bin");
/// The dump's two links, lo's and eth0's, each alone: NLM_F_MULTI cleared,
/// as `link` answers. Made by data/make.sh, from the dump.
const LINK_1: &[u8] = include_bytes!("../data/rtm_getlink_1.bin");
const LINK_2: &[u8] = include_bytes!("../data/rtm_getlink_2.bin");
const ADDRS: &[u8] = include_bytes!("../data/rtm_getaddr.bin");
const ROUTES: &[u8] = include_bytes!("../data/rtm_getroute.bin");

/// struct nlmsghdr's size.
const NLMSG_HDRLEN: usize = 16;
/// struct nlmsghdr's length, type, flags, sequence number, and port id.
const NLMSG_LEN: Range<usize> = 0..4;
const NLMSG_TYPE: Range<usize> = 4..6;
const NLMSG_FLAGS: Range<usize> = 6..8;
const NLMSG_SEQ: Range<usize> = 8..12;
const NLMSG_PORT: Range<usize> = 12..16;
/// NLMSG_DONE's message: a header and an error code, 0.
const DONE_LEN: usize = NLMSG_HDRLEN + 4;

/// A route netlink socket's answer to the request sent (a struct nlmsghdr,
/// then its body): a dump of the interfaces (RTM_GETLINK), or of their
/// IPv4 addresses (RTM_GETADDR) or routes (RTM_GETROUTE; none for IPv6), or
/// one interface by its index (`link`). Any other request gets an error,
/// EOPNOTSUPP, logged as missing. As on Linux, a message whose length is
/// wrong or that lacks NLM_F_REQUEST gets nothing, and each message
/// carries the request's sequence number and the socket's own port id, 0,
/// whatever port id the request put. glibc sends one message at a time, so
/// those after it are logged and dropped.
pub fn route(sent: &[u8]) -> Vec<u8> {
    let len = sent.get(NLMSG_LEN).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if len < NLMSG_HDRLEN || len > sent.len() {
        return Vec::new();
    }
    if sent.len() > len.next_multiple_of(4) {
        missing!("netlink messages after a send's first");
    }
    let request = &sent[..len];
    let ty = u16::from_le_bytes(request[NLMSG_TYPE].try_into().unwrap()) as u32;
    let flags = u16::from_le_bytes(request[NLMSG_FLAGS].try_into().unwrap()) as u32;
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
        one.to_vec()
    } else {
        missing!("netlink route request {ty}, flags {flags:#x}");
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
        at += u32::from_le_bytes(message[NLMSG_LEN].try_into().unwrap()) as usize;
    }
    answer
}

/// struct ifinfomsg's index, after its family, padding, and type.
const IFI_INDEX: Range<usize> = NLMSG_HDRLEN + 4..NLMSG_HDRLEN + 8;

/// The interface a request's struct ifinfomsg names by its index, lo's
/// 1 or eth0's 2: its message, or None if there is none.
fn link(request: &[u8]) -> Option<&'static [u8]> {
    match request.get(IFI_INDEX)? {
        [1, 0, 0, 0] => Some(LINK_1),
        [2, 0, 0, 0] => Some(LINK_2),
        _ => None,
    }
}

// ## Devices' ioctls
//
// A socket's ioctls of network devices (<linux/sockios.h>), those the
// JDK's NetworkInterface asks (Gradle stops without them): canned, for
// the netlink dumps' two interfaces, lo (127.0.0.1/8, index 1) and eth0
// (172.17.0.2/16, index 2).

/// struct ifreq: a name of IFNAMSIZ bytes (NUL-terminated), then a union
/// of 24 (an address, the flags, the index; struct ifmap the largest), not
/// linux-raw-sys's, whose struct sockaddr is a sockaddr_storage.
const IFR_NAME_SIZE: usize = IFNAMSIZ as usize;
const IFREQ_SIZE: usize = IFR_NAME_SIZE + 24;

const DEVICE_NAMES: [&[u8]; 2] = [b"lo", b"eth0"];
/// eth0's netmask and broadcast address, of GUEST_IP and GUEST_PREFIX.
const GUEST_MASK: u32 = !0 << (32 - GUEST_PREFIX);
const GUEST_BROADCAST: u32 = GUEST_IP.to_bits() | !GUEST_MASK;

/// SIOCGIFCONF's list: lo's and eth0's struct ifreq, each its name and
/// its IPv4 address.
const IFREQS: [[u8; IFREQ_SIZE]; 2] =
    [ifreq(DEVICE_NAMES[0], [127, 0, 0, 1]), ifreq(DEVICE_NAMES[1], GUEST_IP.octets())];

/// A socket's device ioctl, `req` (with the socket type byte, 0x89): the
/// list (SIOCGIFCONF), or the answer for the interface a struct ifreq
/// names (ENODEV if none), written at the ifreq's union, with the ifreq
/// written back, as Linux writes it.
pub fn device_ioctl(req: u32, arg: u64) -> Result<u64> {
    // lo's, then eth0's: netlink's flags (except IFF_LOWER_UP, which is past
    // ifr_flags' short), the index, the netmask, and the broadcast address
    // (lo's 0.0.0.0, as Linux answers).
    let answers: [&[u8]; 2] = match req {
        SIOCGIFCONF => return ifconf(arg),
        // lo up, loopback, running; eth0 up, broadcast, running, multicast.
        SIOCGIFFLAGS => [&0x49u16.to_le_bytes(), &0x1043u16.to_le_bytes()],
        SIOCGIFINDEX => [&1i32.to_le_bytes(), &2i32.to_le_bytes()],
        SIOCGIFNETMASK => [&sockaddr_in([255, 0, 0, 0]), &sockaddr_in(GUEST_MASK.to_be_bytes())],
        SIOCGIFBRDADDR => [&sockaddr_in([0, 0, 0, 0]), &sockaddr_in(GUEST_BROADCAST.to_be_bytes())],
        _ => return Err(missing!(ENOTTY, "ioctl {req:#x} on a socket")),
    };
    let mut ifreq = user::read_struct::<[u8; IFREQ_SIZE]>(arg)?;
    ifreq[IFR_NAME_SIZE - 1] = 0; // as Linux ends the name
    let name = ifreq.split(|&b| b == 0).next().unwrap();
    let at = DEVICE_NAMES.iter().position(|&n| n == name).ok_or(ENODEV)?;
    ifreq[IFR_NAME_SIZE..][..answers[at].len()].copy_from_slice(answers[at]);
    user::write_struct(arg, &ifreq)?;
    Ok(0)
}

/// SIOCGIFCONF: write as many of IFREQS as fit whole in the struct
/// ifconf's buffer, and set its length to the bytes written; with no buffer
/// (NULL), set it to the bytes all would take.
fn ifconf(arg: u64) -> Result<u64> {
    // struct ifconf: an int, the buffer's length, then (at 8) its address.
    let [len, buf] = user::read_struct::<[u64; 2]>(arg)?;
    let room = (len as u32 as i32).max(0) as usize; // negative: none
    let listed = if buf == 0 { IFREQS.len() } else { IFREQS.len().min(room / IFREQ_SIZE) };
    if buf != 0 {
        user::write_struct(buf, IFREQS[..listed].as_flattened())?;
    }
    user::write_struct(arg, &((listed * IFREQ_SIZE) as i32))?;
    Ok(0)
}

/// A struct sockaddr_in of `addr`, port 0.
const fn sockaddr_in(addr: [u8; 4]) -> [u8; 16] {
    let [a, b, c, d] = addr;
    [AF_INET as u8, 0, 0, 0, a, b, c, d, 0, 0, 0, 0, 0, 0, 0, 0]
}

/// A struct ifreq of `name` and the sockaddr_in of `addr`.
const fn ifreq(name: &[u8], addr: [u8; 4]) -> [u8; IFREQ_SIZE] {
    let mut ifreq = [0; IFREQ_SIZE];
    let (name_bytes, union) = ifreq.split_at_mut(IFR_NAME_SIZE);
    name_bytes.split_at_mut(name.len()).0.copy_from_slice(name);
    union.split_at_mut(16).0.copy_from_slice(&sockaddr_in(addr));
    ifreq
}

// ## Messages
//
// Messages: sendmsg, sendmmsg, and recvmsg, whose struct msghdr gives the
// buffers (iovecs), the address, and control messages (struct cmsghdr):
// files passed (SCM_RIGHTS) and the sender's credentials
// (SCM_CREDENTIALS).

// A send gathers at most what one SEND to the host carries, `MAX_SEND`,
// from its buffers. That is more than a pipe holds, so that a seqpacket
// message too large for a pipe is still EMSGSIZE. Gathered whole, a
// program's 64 MiB buffer was copied onto the heap at each call.
const _: () = assert!(MAX_SEND > crate::pipe::CAPACITY);

/// A struct cmsghdr's length, level, and type, before its data.
const CMSG_HEAD: usize = size_of::<cmsghdr>();
/// An fd in SCM_RIGHTS' data: an int.
const FD_SIZE: usize = size_of::<i32>();
/// The most files one send passes, over all its SCM_RIGHTS messages
/// (Linux's SCM_MAX_FD); one more is EINVAL. Each is a reference kept on
/// the heap, and with no cap, a control buffer over a gap would read as fd
/// 0 any number of times.
const MAX_PASSED: usize = 253;

/// Control messages start at multiples of this (Linux's CMSG_ALIGN, a
/// long's size): each one's length rounds up to it.
const CMSG_ALIGN: usize = 8;

pub fn sendmsg(fd: u64, msg: u64, flags: u32) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    send_msghdr(&socket, nonblock, &user::read_struct(msg)?, flags)
}

/// Several sends, each a struct mmsghdr: a struct msghdr, and how much was
/// sent. There are at most UIO_MAXIOV of them, as Linux cuts the count (an
/// int, so its register's upper half is ignored). glibc's resolver sends
/// its two queries this way.
pub fn sendmmsg(fd: u64, msgs: u64, count: u32, flags: u32) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let mut sent = 0;
    for i in 0..count.min(UIO_MAXIOV) as u64 {
        let at = msgs + i * size_of::<mmsghdr>() as u64;
        match send_msghdr(&socket, nonblock, &user::read_struct::<mmsghdr>(at)?.msg_hdr, flags) {
            Ok(n) => user::write_struct(at + offset_of!(mmsghdr, msg_len) as u64, &(n as u32))?,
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
/// files passed (SCM_RIGHTS), each given an fd. What doesn't fit in the
/// control buffer is dropped, with MSG_CTRUNC. musl's resolver receives
/// this way, as do Rust's spawning and Chrome's processes from each other.
pub fn recvmsg(fd: u64, msg: u64, flags: u32) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let m: msghdr = user::read_struct(msg)?;
    let iovs = user::iovecs(m.msg_iov as u64, m.msg_iovlen, EMSGSIZE)?;
    let bufs: Vec<_> = iovs
        .map(|v| user::bytes_mut(v.iov_base as u64, v.iov_len as usize))
        .collect::<Result<_>>()?;
    let room = bufs.iter().map(|b| b.len()).sum::<usize>();
    let mut buf = alloc::vec![0; room.min(MAX_RECV)];
    let peek = flags & MSG_PEEK != 0;
    // Asked with MSG_TRUNC, a datagram's whole length, for msg_flags.
    let whole = flags | MSG_TRUNC;
    let Received { len, from, files, cred } = recv(&socket, &mut buf, nonblock, whole)?;
    let cut = len as usize > buf.len();
    let mut full = len as usize == buf.len();
    buf.truncate(len as usize);
    // A host stream may hold more than the buffer took, so receive more
    // while each part comes back full, up to all a read would take: an
    // edge-triggered reader (tokio) takes a short read as the socket
    // drained, and with bytes left and no edge to come it would wait
    // forever. A datagram is one RECV's: one of MAX_RECV or more fills the
    // part, and receiving more would take the next datagram.
    let stream = socket.borrow().ty == SOCK_STREAM;
    let ino = socket.borrow().ino;
    while full && buf.len() < room && !peek && stream {
        let State::Host(host) = &mut socket.borrow_mut().state else { break };
        let at = buf.len();
        buf.resize(room.min(at + MAX_RECV), 0);
        // Non-blocking: only what is there now.
        let len = host.recv(&mut buf, true, 0, at, ino)?.len as usize;
        full = len == buf.len();
        buf.truncate(len);
    }
    // What was copied, or a datagram's whole length, past it (MSG_TRUNC).
    let n = if flags & MSG_TRUNC != 0 { (buf.len() as u64).max(len) } else { buf.len() as u64 };
    let mut rest = &buf[..];
    for b in bufs {
        let k = rest.len().min(b.len());
        b[..k].copy_from_slice(&rest[..k]);
        rest = &rest[k..];
    }
    if !m.msg_name.is_null() {
        let name_len = msg + offset_of!(msghdr, msg_namelen) as u64;
        user::write_with_len(&from, m.msg_name as u64, name_len)?;
    }
    let control = user::bytes_mut(m.msg_control as u64, m.msg_controllen)?;
    let cloexec = flags & MSG_CMSG_CLOEXEC != 0;
    let (used, control_cut) = put_control(control, cred, files, cloexec);
    let msg_flags = control_cut | if cut { MSG_TRUNC } else { 0 };
    user::write_struct(msg + offset_of!(msghdr, msg_controllen) as u64, &used)?;
    user::write_struct(msg + offset_of!(msghdr, msg_flags) as u64, &msg_flags)?;
    Ok(n)
}

/// What came with a receive's bytes as control messages in `control`: the
/// sender's credentials `cred`, then `files`, each given an fd (with
/// `cloexec`). Returns the length used, and MSG_CTRUNC if any was dropped
/// (it didn't fit, or no fd was left for it), else 0.
fn put_control(
    control: &mut [u8],
    cred: Option<ucred>,
    files: Vec<OpenFileRef>,
    cloexec: bool,
) -> (usize, u32) {
    let mut used = 0;
    let mut truncated = false;
    if let Some(cred) = cred {
        truncated |= !put_cmsg(control, &mut used, SCM_CREDENTIALS, &ucred_bytes(cred));
    }
    let sent = files.len();
    let fit = (control.len().saturating_sub(used + CMSG_HEAD) / FD_SIZE).min(sent);
    let mut fds = Vec::new();
    for file in files.into_iter().take(fit) {
        // No fd left for one (EMFILE): it and the rest are dropped.
        let Ok(fd) = fd::install(file, 0, cloexec) else { break };
        fds.extend((fd as u32).to_le_bytes());
    }
    if !fds.is_empty() {
        put_cmsg(control, &mut used, SCM_RIGHTS, &fds);
    }
    let control_cut = if truncated || fds.len() / FD_SIZE < sent { MSG_CTRUNC } else { 0 };
    (used, control_cut)
}

/// A send from a struct msghdr `m`: its iovecs, to its address, passing
/// the files its control messages name (SCM_RIGHTS: on a Unix socket; a
/// sender's own credentials go without being sent).
fn send_msghdr(socket: &SocketRef, nonblock: bool, m: &msghdr, flags: u32) -> Result<u64> {
    let control = user::bytes(m.msg_control as u64, m.msg_controllen)?;
    let mut files = Vec::new();
    let mut at = 0;
    // Each a struct cmsghdr, then its data.
    while at + CMSG_HEAD <= control.len() {
        let head: cmsghdr = user::read_struct(m.msg_control as u64 + at as u64)?;
        let len = head.cmsg_len;
        if len < CMSG_HEAD || len > control.len() - at {
            return Err(EINVAL);
        }
        if (head.cmsg_level as u32, head.cmsg_type as u32) == (SOL_SOCKET, SCM_RIGHTS) {
            let fds = control[at + CMSG_HEAD..at + len].as_chunks::<FD_SIZE>().0;
            // Counted before any is looked up, as Linux's: EINVAL before EBADF.
            if files.len() + fds.len() > MAX_PASSED {
                return Err(EINVAL);
            }
            for fd in fds {
                files.push(fd::hold(u32::from_le_bytes(*fd) as u64)?);
            }
        }
        at += len.next_multiple_of(CMSG_ALIGN);
    }
    // Cut, not refused, as Linux's sendmsg does.
    let len = (m.msg_namelen as u32 as usize).min(SOCKADDR_STORAGE);
    let to = user::read_bytes(m.msg_name as u64, len)?;
    let mut bytes = Vec::new();
    for v in user::iovecs(m.msg_iov as u64, m.msg_iovlen, EMSGSIZE)? {
        let room = MAX_SEND - bytes.len();
        if room == 0 {
            break;
        }
        let iov = user::bytes(v.iov_base as u64, v.iov_len as usize)?;
        bytes.extend_from_slice(&iov[..iov.len().min(room)]);
    }
    send(socket, nonblock, &bytes, to, files, flags)
}

/// A struct ucred's bytes: pid, uid, gid.
fn ucred_bytes(c: ucred) -> Vec<u8> {
    [c.pid, c.uid, c.gid].map(u32::to_le_bytes).concat()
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

/// Every sockaddr starts with its family, in this many bytes.
pub const FAMILY_LEN: usize = 2;

/// Whether `addr` is of `family` (AF_*).
fn is_family(addr: &[u8], family: u32) -> bool {
    addr.get(..FAMILY_LEN) == Some(&(family as u16).to_le_bytes())
}

/// Whether `at` is the guest's own address: a loopback address, any
/// address, or its address on Docker's network (`GUEST_IP`).
pub fn is_own_addr(at: SocketAddr) -> bool {
    let ip = at.ip().to_canonical();
    ip.is_loopback() || ip.is_unspecified() || ip == GUEST_IP
}

/// The guest's own address beside loopback: a container's on Docker's
/// network, its eth0's. The same address is written in
/// picobox-host/src/oci/import.rs (/etc/hosts, /proc/net/route) and in
/// the netlink answers in data/*.bin, which change with it.
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(172, 17, 0, 2);
/// Its network's prefix length, Docker's /16, from which eth0's netmask
/// and broadcast address follow.
const GUEST_PREFIX: u32 = 16;

/// A socket's own address, or its peer's, read once from the program's
/// sockaddr: a Unix socket's path or none, or an internet address (a
/// sockaddr_in6's flow and scope read as 0, because the guest's own
/// addresses have none, and a link-local peer's scope is lost).
#[derive(Clone, PartialEq)]
enum Addr {
    /// A Unix socket's path, never empty.
    Unix(Vec<u8>),
    /// An unnamed Unix socket's: a socketpair's ends', an unbound client's.
    Unnamed,
    Inet(SocketAddr),
    /// The kernel's, port id 0: a netlink socket's peer, and its own name.
    Netlink,
}

impl Addr {
    /// As a sockaddr: a sockaddr_un (the family alone, unnamed), a
    /// sockaddr_in, or a sockaddr_in6.
    fn bytes(&self) -> Vec<u8> {
        match self {
            Addr::Unnamed => UNNAMED_UNIX.to_vec(),
            // An abstract name has no NUL after it: its length is the name's.
            Addr::Unix(name) if is_abstract(name) => [&UNNAMED_UNIX[..], name].concat(),
            Addr::Unix(path) => [&UNNAMED_UNIX[..], path, b"\0"].concat(),
            Addr::Inet(at) => {
                let (sa, len) = sockaddr(*at);
                sa[..len].to_vec()
            }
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
    user::read_bytes(addr, len)
}

/// A sockaddr_un's family: all of an unnamed one's address.
const UNNAMED_UNIX: [u8; 2] = (AF_UNIX as u16).to_le_bytes();

/// Any internet address of `family`, port 0.
fn any_ip(family: u32) -> SocketAddr {
    SocketAddr::new(if family == AF_INET { [0; 4].into() } else { [0; 16].into() }, 0)
}

/// The name of a socket of `family` that isn't bound (the host's
/// business): any address, port 0 (for a Unix socket, unnamed), in the
/// form of its peer's address, if any. So an IPv6 socket connected to an
/// IPv4 address (a sockaddr_in, or a mapped one) has an IPv4-mapped name
/// (glibc's getaddrinfo asserts it, sorting addresses).
fn unbound_name(family: u32, peer: Option<&Addr>) -> Addr {
    let v4_peer = matches!(peer, Some(Addr::Inet(at)) if at.ip().to_canonical().is_ipv4());
    match family {
        AF_UNIX => Addr::Unnamed,
        AF_NETLINK => Addr::Netlink,
        AF_INET6 if v4_peer => Addr::Inet((Ipv4Addr::UNSPECIFIED.to_ipv6_mapped(), 0).into()),
        _ => Addr::Inet(any_ip(family)),
    }
}

/// Where a sockaddr_un's path starts (right after the family).
const SUN_PATH: usize = offset_of!(sockaddr_un, sun_path);

/// A sockaddr_un's path, or its abstract name (a NUL, then the name, as
/// long as the address says: `is_abstract`).
fn unix_path(addr: &[u8]) -> Result<&[u8]> {
    if addr.len() > size_of::<sockaddr_un>() || !is_family(addr, AF_UNIX) {
        return Err(EINVAL);
    }
    let path = &addr[SUN_PATH..];
    if is_abstract(path) && path.len() > 1 {
        return Ok(path);
    }
    let path = &path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())];
    if path.is_empty() { Err(EINVAL) } else { Ok(path) }
}

/// Whether a Unix name (`unix_path`'s) is abstract: it starts with a NUL.
fn is_abstract(name: &[u8]) -> bool {
    name.first() == Some(&0)
}
