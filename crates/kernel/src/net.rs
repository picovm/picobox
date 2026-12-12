//! Sockets. The guest has no network stack: an internet socket is a host
//! socket the VMM holds, and the host's TCP/IP does the protocol
//! (`net/host.rs`). A stream's connection to a listener at the guest's own
//! address stays inside it, as a container's localhost does, and so do
//! Unix sockets and socketpairs (`local.rs`): each such connection is a
//! pair of pipes.
//! We keep what programs see (the fd, the addresses, readiness), so poll
//! and epoll work as for any file.
//!
//! Each syscall here takes its arguments, then matches on the socket's
//! `State`; then the calls that take a struct msghdr, and the addresses'
//! reading and writing.

pub mod host;
mod local;

use crate::file::FileRef;
use crate::fs::{self, Kind};
use crate::pipe::Stream;
use crate::{Result, fd, user, would_block};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::mem::offset_of;
use core::net::SocketAddr;
use host::HostSocket;
use kernook_abi::{IO_BUF_SIZE, SIN_ADDR, SIN_PORT, SIN6_ADDR, socket_addr};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, AF_UNSPEC, MSG_CMSG_CLOEXEC, MSG_CTRUNC, MSG_DONTWAIT,
    MSG_NOSIGNAL, MSG_PEEK, SCM_CREDENTIALS, SCM_RIGHTS, SHUT_RD, SHUT_RDWR, SHUT_WR, SO_ERROR,
    SO_PASSCRED, SO_PEERCRED, SO_TYPE, SOCK_DGRAM, SOCK_SEQPACKET, SOCK_STREAM, SOL_SOCKET,
    cmsghdr, in_addr, in6_addr, mmsghdr, msghdr, sockaddr_in, sockaddr_in6, sockaddr_un,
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
            State::Host(host) => host.peer.as_deref(),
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
            crate::vmm::missing(format_args!("socket({family}, {ty}, {protocol}) (errno {e})"));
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
        let any = any_addr(s.family);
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
        user::write_with_len(conn.borrow().peer().unwrap_or_default(), addr, addr_len)?;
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
        // A stream connects once, where a datagram socket may connect
        // again, to another peer.
        State::Host(host) if host.stream && host.peer.is_some() && !host.connecting => {
            return Err(EISCONN);
        }
        State::Listening(_) => return Err(EINVAL),
        _ => {}
    }
    let addr = user::bytes(addr, len as usize)?;
    if is_family(addr, AF_UNSPEC) {
        // Dissolving the association (glibc's getaddrinfo does, to reuse a
        // socket); the next connect makes a new one.
        if let State::Host(host) = &mut s.state {
            host.peer = None;
            host.connecting = false;
        }
        return Ok(0);
    }
    if s.family == AF_UNIX {
        let listener = local::unix_listener(&socket, addr)?;
        local::connect(&socket, &mut s, &listener, addr)?;
        return Ok(0);
    }
    let at = parse_addr(addr)?;
    let own = is_own_addr(at);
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
        user::write_with_len(&received.from, addr, addr_len)?;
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

/// Where bound, or else any address (`unbound_name`).
pub fn getsockname(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let name = s.local.clone().unwrap_or_else(|| unbound_name(s.family, s.peer()));
    user::write_with_len(&name, addr, addr_len)?;
    Ok(0)
}

pub fn getpeername(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd, 0)?;
    let s = socket.borrow();
    let name = match &s.state {
        State::Connected { peer, .. } => Some(&peer[..]),
        // Connecting isn't connected, as Linux's SYN_SENT.
        State::Host(host) if host.connecting => None,
        State::Host(host) => host.peer.as_deref(),
        _ => None,
    };
    user::write_with_len(name.ok_or(ENOTCONN)?, addr, addr_len)?;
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
                crate::vmm::missing(format_args!("SO_PASSCRED before connecting (no effect)"));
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
            user::write_with_len(&[c.pid, c.uid, c.gid].map(u32::to_le_bytes).concat(), val, len)?;
            return Ok(0);
        }
        (SOL_SOCKET, SO_TYPE) => s.ty,
        _ => s.options.get(&key).copied().unwrap_or(0),
    };
    user::write_with_len(&value.to_le_bytes(), val, len)?;
    Ok(0)
}

// What the file calls (`file.rs`, `fd.rs`, `poll.rs`) use: sockets as
// files.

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
            let from = if *peer == UNNAMED_UNIX { Vec::new() } else { peer.clone() };
            let (n, passed) = stream.recv(out, nonblock, peek)?;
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
    passed: crate::pipe::Passed,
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

// Messages: sendmsg, sendmmsg, and recvmsg, whose struct msghdr gives the
// buffers (iovecs), the address, and control messages (struct cmsghdr):
// files passed (SCM_RIGHTS) and the sender's credentials
// (SCM_CREDENTIALS).

/// The buffers of a struct msghdr `m` (its iovecs), to receive into.
fn msg_buffers(m: &msghdr) -> Result<Vec<&'static mut [u8]>> {
    let iovs = user::iovecs(m.msg_iov as u64, m.msg_iovlen)?;
    iovs.map(|v| user::bytes_mut(v.iov_base as u64, v.iov_len as usize)).collect()
}

/// A send from a struct msghdr `m`: its iovecs, to its address, passing
/// the files its control messages name (SCM_RIGHTS: on a Unix socket; a
/// sender's own credentials go without being sent).
fn send_msg(socket: &SocketRef, nonblock: bool, m: &msghdr, flags: u64) -> Result<u64> {
    let control = user::bytes(m.msg_control as u64, m.msg_controllen)?;
    let mut files = Vec::new();
    let mut at = 0;
    // Each a struct cmsghdr, then its data.
    while at + CMSG_HEAD <= control.len() {
        let head: cmsghdr = user::read_struct(control[at..].as_ptr() as u64)?;
        let len = head.cmsg_len;
        if len < CMSG_HEAD || len > control.len() - at {
            return Err(EINVAL);
        }
        if (head.cmsg_level as u32, head.cmsg_type as u32) == (SOL_SOCKET, SCM_RIGHTS) {
            for fd in control[at + CMSG_HEAD..at + len].as_chunks::<4>().0 {
                files.push(fd::get(u32::from_le_bytes(*fd) as u64)?);
            }
        }
        at += len.next_multiple_of(8);
    }
    let to = user::bytes(m.msg_name as u64, m.msg_namelen as u32 as usize)?;
    let mut bytes = Vec::new();
    for v in user::iovecs(m.msg_iov as u64, m.msg_iovlen)? {
        bytes.extend_from_slice(user::bytes(v.iov_base as u64, v.iov_len as usize)?);
    }
    send_to(socket, nonblock, &bytes, to, files, flags)
}

/// A struct cmsghdr's length, level, and type, before its data.
const CMSG_HEAD: usize = size_of::<cmsghdr>();

pub fn sendmsg(fd: u64, msg: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    send_msg(&socket, nonblock, &user::read_struct(msg)?, flags)
}

/// Several sends, each a struct mmsghdr: a struct msghdr, and how much was
/// sent. glibc's resolver sends its two queries so.
pub fn sendmmsg(fd: u64, msgs: u64, count: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let mut sent = 0;
    for i in 0..count {
        let at = msgs + i * size_of::<mmsghdr>() as u64;
        match send_msg(&socket, nonblock, &user::read_struct::<mmsghdr>(at)?.msg_hdr, flags) {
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
/// files passed (SCM_RIGHTS), each given an fd; what doesn't fit in the
/// control buffer is dropped, MSG_CTRUNC. musl's resolver receives so,
/// Rust's spawning, and Chrome's processes from each other.
pub fn recvmsg(fd: u64, msg: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd, flags)?;
    let m: msghdr = user::read_struct(msg)?;
    let room = msg_buffers(&m)?.iter().map(|b| b.len()).sum::<usize>();
    let mut buf = alloc::vec![0; room.min(IO_BUF_SIZE)];
    let peek = flags as u32 & MSG_PEEK != 0;
    let Received { len: n, from, passed } = recv(&socket, &mut buf, nonblock, peek)?;
    let mut rest = &buf[..n as usize];
    for b in msg_buffers(&m)? {
        let k = rest.len().min(b.len());
        b[..k].copy_from_slice(&rest[..k]);
        rest = &rest[k..];
    }
    if !m.msg_name.is_null() {
        user::write_with_len(
            &from,
            m.msg_name as u64,
            msg + offset_of!(msghdr, msg_namelen) as u64,
        )?;
    }
    let control = user::bytes_mut(m.msg_control as u64, m.msg_controllen)?;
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
    user::write_struct(msg + offset_of!(msghdr, msg_controllen) as u64, &used)?;
    user::write_struct(msg + offset_of!(msghdr, msg_flags) as u64, &msg_flags)?;
    Ok(n)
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
    *used = (*used + len.next_multiple_of(8)).min(control.len());
    true
}

// Socket addresses as programs give and get them: a sockaddr_in's,
// sockaddr_in6's, or sockaddr_un's parts read, and one written back.

/// Every sockaddr starts with its family, in this many bytes.
const FAMILY_LEN: usize = 2;
/// Where a sockaddr_un's path starts (right after the family).
const SUN_PATH: usize = offset_of!(sockaddr_un, sun_path);

/// An IPv4-mapped IPv6 address's first 12 bytes (::ffff:a.b.c.d).
const V4_MAPPED: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff];

/// An unnamed Unix socket's address: a socketpair's ends', or an unbound
/// client's.
pub const UNNAMED_UNIX: [u8; 2] = (AF_UNIX as u16).to_le_bytes();

/// Whether `addr` is of `family` (AF_*).
fn is_family(addr: &[u8], family: u32) -> bool {
    addr.get(..FAMILY_LEN) == Some(&(family as u16).to_le_bytes())
}

/// What an internet sockaddr says.
fn parse_addr(addr: &[u8]) -> Result<SocketAddr> {
    socket_addr(addr).ok_or(EAFNOSUPPORT)
}

/// Whether `at` is the guest's own address: a loopback address, or any
/// address.
fn is_own_addr(at: SocketAddr) -> bool {
    let ip = at.ip().to_canonical();
    ip.is_loopback() || ip.is_unspecified()
}

/// `addr` (a sockaddr_in or sockaddr_in6) at `port`.
fn with_port(addr: &[u8], port: u16) -> Vec<u8> {
    let mut addr = addr.to_vec();
    addr[SIN_PORT..SIN_PORT + 2].copy_from_slice(&port.to_be_bytes());
    addr
}

/// A socket bound to any address (`local`) and connected to `to` is from
/// then on bound to the address it reached, as Linux picks the source
/// (Redis lets only loopback peers in).
fn fill_unspecified_ip(local: &mut [u8], to: &[u8]) {
    let ip = if is_family(local, AF_INET) {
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
fn is_abstract_unix(addr: &[u8]) -> bool {
    let named = addr.len() > SUN_PATH + 1 && addr[SUN_PATH] == 0;
    if named {
        crate::vmm::missing(format_args!("abstract Unix socket names"));
    }
    named
}

/// A sockaddr_un's path (abstract names, with a leading NUL, aren't
/// supported).
fn unix_path(addr: &[u8]) -> Result<&[u8]> {
    if addr.len() > size_of::<sockaddr_un>() || !is_family(addr, AF_UNIX) {
        return Err(EINVAL);
    }
    let path = &addr[SUN_PATH..];
    let path = &path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())];
    if path.is_empty() { Err(EINVAL) } else { Ok(path) }
}

/// Any address of `family`, port 0 (a Unix socket's: unnamed).
fn any_addr(family: u32) -> Vec<u8> {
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
fn unbound_name(family: u32, peer: Option<&[u8]>) -> Vec<u8> {
    let mut name = any_addr(family);
    let mapped = SIN6_ADDR..SIN6_ADDR + V4_MAPPED.len();
    // A dual-stack socket takes IPv4 peers as sockaddr_in or mapped.
    let is_v4_peer = |a: &[u8]| is_family(a, AF_INET) || a.get(mapped.clone()) == Some(&V4_MAPPED);
    if family == AF_INET6 && peer.is_some_and(is_v4_peer) {
        name[mapped].copy_from_slice(&V4_MAPPED);
    }
    name
}
