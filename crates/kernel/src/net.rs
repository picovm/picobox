//! Sockets, internet ones at the socket level (see worldline-abi's NET): the VMM
//! has the host sockets, and the host's TCP/IP does the protocol; we keep
//! what programs see, so fds, poll, and epoll work as for any file.
//!
//! Loopback stays inside the guest, with or without the network, as a
//! container's own localhost does: a socket bound to a loopback address
//! (or any address) and listening takes connections to that port at
//! 127.0.0.1, ::1, or any address, each a pair of pipes (`Stream`).
//! Unix stream sockets are the same, found by a socket file's path.
//!
//! Poll and epoll ask the VMM whether a host socket is ready (`ready`).
//! What a program found not ready (a poll, or a receive or send that would
//! block) is kept, and when no thread can run, `wait` asks the VMM to wait
//! for that, so only such sockets make time pass for real; with none, time
//! jumps as usual.

use crate::file::{FileRef, open_file};
use crate::fs::pipe::{Pipe, Stream};
use crate::fs::{self, Kind};
use crate::{BLOCK, Global, Result, fd, host, user};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{
    AF_INET, AF_INET6, AF_UNIX, AF_UNSPEC, MSG_CMSG_CLOEXEC, MSG_CTRUNC, MSG_DONTWAIT,
    MSG_NOSIGNAL, SCM_CREDENTIALS, SCM_RIGHTS, SHUT_RD, SHUT_WR, SO_PASSCRED, SO_TYPE, SOCK_DGRAM,
    SOCK_STREAM, SOL_SOCKET,
};
use worldline_abi::{
    ANSWER_HEAD, IO_BUF_SIZE, NET_ADDR_SIZE, NET_CLOSE, NET_CONNECT, NET_RECV, NET_SEND,
    NET_SHUTDOWN, NET_SOCKET, NET_WAIT, REQUEST_HEAD,
};

pub struct Socket {
    /// SOCK_STREAM or SOCK_DGRAM.
    ty: u32,
    family: u32,
    /// The VMM's socket, with the network.
    host: Option<u32>,
    /// Its own address, once bound.
    local: Option<Vec<u8>>,
    /// The peer's address, once connected.
    peer: Option<Vec<u8>>,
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
    fn new(ty: u32, family: u32, host: Option<u32>) -> Socket {
        Socket {
            ty,
            family,
            host,
            local: None,
            peer: None,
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
        if let Some(host) = self.host {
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
/// Unix sockets bound to a path, by the socket file's inode.
static UNIX: Global<BTreeMap<u64, Weak<RefCell<Socket>>>> = Global::new(BTreeMap::new());

pub fn socket(domain: u64, ty: u64) -> Result<u64> {
    let (family, flags) = (domain as u32, ty as u32);
    let ty = flags & 0xf;
    let host = match (family, ty) {
        // A Unix socket stays in the guest; a stream is all programs needed.
        (AF_UNIX, SOCK_STREAM) => None,
        (AF_UNIX, _) => return Err(EOPNOTSUPP),
        (AF_INET | AF_INET6, SOCK_STREAM | SOCK_DGRAM) => {
            // Without the network the VMM refuses, and the socket reaches
            // only the guest's own loopback.
            match host::call(NET_SOCKET, ty, &[&family.to_le_bytes()]).0 {
                Ok(host) => Some(host as u32),
                Err(EAFNOSUPPORT) => None,
                Err(e) => return Err(e),
            }
        }
        (AF_INET | AF_INET6, _) => return Err(EINVAL),
        _ => return Err(EAFNOSUPPORT),
    };
    let socket = Rc::new(RefCell::new(Socket::new(ty, family, host)));
    let sockets = SOCKETS.get();
    sockets.retain(|s| s.strong_count() > 0);
    sockets.push(Rc::downgrade(&socket));
    install(socket, flags)
}

/// An fd for `socket`; `flags` may have SOCK_NONBLOCK and SOCK_CLOEXEC,
/// which are O_NONBLOCK and O_CLOEXEC.
fn install(socket: SocketRef, flags: u32) -> Result<u64> {
    let node = fs::new_node(S_IFSOCK | 0o777, Kind::Inet(socket));
    let file = open_file(node, O_RDWR | flags & O_NONBLOCK);
    fd::install(file, 0, flags & O_CLOEXEC != 0)
}

/// A sockaddr's port, and whether it is the guest's own address: a
/// loopback address, or any address.
fn parse(addr: &[u8]) -> Result<(u16, bool)> {
    let family = u16::from_le_bytes(addr.get(..2).ok_or(EINVAL)?.try_into().unwrap());
    let ip = match (family as u32, addr.len()) {
        (AF_INET, 16..) => IpAddr::from(Ipv4Addr::from_octets(addr[4..8].try_into().unwrap())),
        (AF_INET6, 24..) => IpAddr::from(Ipv6Addr::from_octets(addr[8..24].try_into().unwrap())),
        _ => return Err(EAFNOSUPPORT),
    }
    .to_canonical();
    let port = u16::from_be_bytes([addr[2], addr[3]]);
    Ok((port, ip.is_loopback() || ip.is_unspecified()))
}

/// Bind `socket` (whose fields are `s`) to `addr`, one of the guest's own;
/// port 0 picks a free one, from Linux's ephemeral range.
fn bind_to(socket: &SocketRef, s: &mut Socket, addr: &[u8]) -> Result<()> {
    if s.family == AF_UNIX {
        // A socket file at the path, which connects find the socket by.
        let (dir, name) = fs::resolve_parent(&fd::cwd(), unix_path(addr)?)?;
        let mode = S_IFSOCK | 0o777 & !fd::files().umask;
        let file = fs::insert(&dir, name, mode, Kind::File(fs::Data::Owned(Vec::new())));
        let file = file.map_err(|e| if e == EEXIST { EADDRINUSE } else { e })?;
        UNIX.get().insert(file.borrow().ino, Rc::downgrade(socket));
        s.local = Some([&addr[..2], unix_path(addr)?, b"\0"].concat());
        return Ok(());
    }
    let (port, own) = parse(addr)?;
    if !own {
        return Err(EADDRNOTAVAIL);
    }
    // Per family, as Linux keeps them when IPv6 is IPv6 only (Redis binds
    // 0.0.0.0 and [::] to one port).
    let ports = PORTS.get();
    let taken = |p: u16| ports.get(&(s.family, p)).is_some_and(|s| s.strong_count() > 0);
    let port = match port {
        0 => (32768..61000).find(|&p| !taken(p)).ok_or(EADDRINUSE)?,
        p if taken(p) => return Err(EADDRINUSE),
        p => p,
    };
    ports.insert((s.family, port), Rc::downgrade(socket));
    let mut local = addr.to_vec();
    local[2..4].copy_from_slice(&port.to_be_bytes());
    s.local = Some(local);
    Ok(())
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

/// An fd's socket, and whether it is non-blocking.
fn socket_of(fd: u64) -> Result<(SocketRef, bool)> {
    match peer(fd, 0)? {
        Peer::Inet(s, nonblock) => Ok((s, nonblock)),
        Peer::Pair(..) => Err(ENOTSOCK),
    }
}

/// A socketpair's end (a pipe each way) is, to the calls that name
/// sockets, an unnamed Unix stream socket.
const UNNAMED: [u8; 2] = (AF_UNIX as u16).to_le_bytes();

/// What a call that would block does: fail, or wait.
fn would_block(nonblock: bool) -> u32 {
    if nonblock { EAGAIN } else { BLOCK }
}

/// Connecting is done at once, even for a non-blocking socket: inside the
/// guest, to a listener's queue; outside, the VMM's connect waits. Our own
/// address with no listener on the port goes to the VMM too, which refuses
/// it (but in tests that reach a server on the host's loopback).
pub fn connect(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd)?;
    let mut s = socket.borrow_mut();
    if s.peer.is_some() && s.ty == SOCK_STREAM {
        return Err(EISCONN);
    }
    let addr = user::bytes(addr, len as usize);
    if addr.get(..2) == Some(&(AF_UNSPEC as u16).to_le_bytes()) {
        // Dissolving the association (glibc's getaddrinfo does, to reuse a
        // socket); the next connect makes a new one.
        s.peer = None;
        return Ok(0);
    }
    if s.family == AF_UNIX {
        let file = crate::file::lookup(AT_FDCWD as u64, unix_path(addr)?, true)?;
        let listener = UNIX.get().get(&file.borrow().ino).and_then(Weak::upgrade);
        let listening = |l: &SocketRef| !Rc::ptr_eq(l, &socket) && l.borrow().queue.is_some();
        let listener = listener.filter(listening).ok_or(ECONNREFUSED)?;
        join(&mut s, &listener);
        s.peer = Some(addr.to_vec());
        return Ok(0);
    }
    let (port, own) = parse(addr)?;
    // An IPv4 address reaches an IPv4 listener, or else an IPv6 one, which
    // takes IPv4 connections too (as Linux's do unless IPv6 only).
    let ports = PORTS.get();
    let listener = [AF_INET, AF_INET6]
        .iter()
        .filter(|&&f| f == AF_INET6 || addr.starts_with(&(AF_INET as u16).to_le_bytes()))
        .find_map(|&f| ports.get(&(f, port)).and_then(Weak::upgrade))
        .filter(|l| own && !Rc::ptr_eq(l, &socket) && l.borrow().queue.is_some());
    match listener {
        Some(listener) => {
            if s.local.is_none() {
                // At the address it connects to, as Linux picks the source.
                let mut local = addr.to_vec();
                local[2..4].fill(0);
                bind_to(&socket, &mut s, &local)?;
            }
            // Bound to any address: it is from the one it reaches, as
            // Linux picks it (Redis lets only loopback peers in).
            let ip = if s.family == AF_INET { 4..8 } else { 8..24 };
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
            host::call(NET_CONNECT, s.host.ok_or(none)?, &[addr]).0?;
        }
    }
    s.peer = Some(addr.to_vec());
    Ok(0)
}

/// Connect `s` to `listener`: two pipes, one each way, and the server's
/// end in the listener's queue for `accept`.
fn join(s: &mut Socket, listener: &SocketRef) {
    let (to_server, to_client) = (Pipe::new(), Pipe::new());
    s.stream = Some(Stream { rx: Some(to_client.clone()), tx: Some(to_server.clone()) });
    let mut l = listener.borrow_mut();
    let mut server = Socket::new(s.ty, s.family, None);
    (server.local, server.peer) =
        (l.local.clone(), Some(s.local.clone().unwrap_or(UNNAMED.to_vec())));
    server.stream = Some(Stream { rx: Some(to_server), tx: Some(to_client) });
    l.queue.as_mut().unwrap().push_back(Rc::new(RefCell::new(server)));
    crate::proc::event();
}

/// Only to the guest's own addresses (binding to any address and port 0,
/// as resolvers do before sending, is what the host does anyway).
pub fn bind(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd)?;
    let mut s = socket.borrow_mut();
    if s.local.is_some() {
        return Err(EINVAL);
    }
    bind_to(&socket, &mut s, user::bytes(addr, len as usize))?;
    Ok(0)
}

pub fn listen(fd: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd)?;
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
    let (socket, nonblock) = socket_of(fd)?;
    let conn = (socket.borrow_mut().queue.as_mut().ok_or(EINVAL)?)
        .pop_front()
        .ok_or(would_block(nonblock))?;
    if addr != 0 {
        write_addr(conn.borrow().peer.as_deref().unwrap_or_default(), addr, addr_len);
    }
    install(conn, flags as u32)
}

/// A receive: the bytes, and who sent them.
pub fn recv(socket: &SocketRef, out: &mut [u8], nonblock: bool) -> Result<(u64, Vec<u8>)> {
    let mut s = socket.borrow_mut();
    if let Some(stream) = &s.stream {
        let n = stream.read(out).ok_or(would_block(nonblock))?;
        return Ok((n as u64, s.peer.clone().unwrap_or_default()));
    }
    if let Some(e) = s.error.take() {
        return Err(e);
    }
    let host = s.host.ok_or(ENOTCONN)?;
    let mut got = 0;
    let mut from = Vec::new();
    // A stream's receive takes all there is, up to `out`, as Linux's:
    // edge-triggered readers (tokio) take a short read as drained, so the
    // VMM's per-call limit mustn't cut it short. A datagram is one call.
    loop {
        let max = (out.len() - got).min(IO_BUF_SIZE - ANSWER_HEAD - 4 - NET_ADDR_SIZE);
        let (n, data) = match host::call(NET_RECV, host, &[&(max as u32).to_le_bytes()]) {
            (Ok(n), data) => (n, data),
            (Err(EAGAIN), _) if got == 0 => {
                // Only a non-blocking receive makes an event: two blocked
                // receivers would wake each other forever.
                if nonblock {
                    crate::proc::event();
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
        let (addr, bytes) = data.split_at(4 + NET_ADDR_SIZE);
        out[got..got + n].copy_from_slice(&bytes[..n]);
        got += n;
        let addr_len = u32::from_le_bytes(addr[..4].try_into().unwrap()) as usize;
        from = addr[4..4 + addr_len.min(NET_ADDR_SIZE)].to_vec();
        if n < max || got == out.len() || s.ty != SOCK_STREAM {
            break;
        }
    }
    // Read dry: what comes next is a new edge for EPOLLET, even before the
    // next epoll_wait looks (as on Linux).
    if got < out.len() {
        crate::proc::event();
    }
    Ok((got as u64, from))
}

/// How much a send may put in now (the in-guest stream's room).
pub fn room(socket: &SocketRef) -> usize {
    socket.borrow().stream.as_ref().map_or(usize::MAX, Stream::room)
}

/// A send, to `to` if not empty, or else to the peer.
pub fn send(socket: &SocketRef, bytes: &[u8], to: &[u8], nonblock: bool) -> Result<u64> {
    let mut s = socket.borrow_mut();
    if let Some(stream) = &s.stream {
        let n = stream.write(bytes).map_err(|e| if e == BLOCK && nonblock { EAGAIN } else { e });
        return n.map(|n| n as u64);
    }
    let host = s.host.ok_or(if to.is_empty() { ENOTCONN } else { ENETUNREACH })?;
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

/// What the send and receive calls work on: an internet socket, or a
/// socketpair's end, which reads and writes as the file it is.
/// (And whether a call that would block fails instead.)
enum Peer {
    Inet(SocketRef, bool),
    Pair(FileRef, bool),
}

fn peer(fd: u64, flags: u64) -> Result<Peer> {
    let file = fd::file(fd)?;
    let open = file.borrow();
    let nonblock = open.flags & O_NONBLOCK != 0 || flags as u32 & MSG_DONTWAIT != 0;
    let node = open.node.borrow();
    match &node.kind {
        Kind::Inet(s) => Ok(Peer::Inet(s.clone(), nonblock)),
        Kind::Pipe(_) if node.mode & S_IFMT == S_IFSOCK => Ok(Peer::Pair(file.clone(), nonblock)),
        _ => Err(ENOTSOCK),
    }
}

/// A socketpair's end's stream (`peer` found it one).
fn stream<T>(file: &FileRef, op: impl FnOnce(&Stream) -> T) -> T {
    let open = file.borrow();
    let Kind::Pipe(stream) = &open.node.borrow().kind else { unreachable!() };
    op(stream)
}

fn send_to(peer: &Peer, bytes: &[u8], to: &[u8], files: Vec<FileRef>, flags: u64) -> Result<u64> {
    match peer {
        Peer::Inet(s, nonblock) if flags as u32 & MSG_NOSIGNAL != 0 => {
            send(s, bytes, to, *nonblock)
        }
        Peer::Inet(s, nonblock) => crate::signal::sigpipe(send(s, bytes, to, *nonblock)),
        Peer::Pair(file, nonblock) => {
            let sent = match stream(file, |s| s.send(bytes, files)) {
                Err(BLOCK) if *nonblock => Err(EAGAIN),
                r => r.map(|n| n as u64),
            };
            if flags as u32 & MSG_NOSIGNAL != 0 { sent } else { crate::signal::sigpipe(sent) }
        }
    }
}

/// A receive: how many bytes, the sender's address, and what was passed.
fn recv_from(peer: &Peer, out: &mut [u8]) -> Result<(u64, Vec<u8>, fs::pipe::Passed)> {
    match peer {
        Peer::Inet(s, nonblock) => {
            let (n, from) = recv(s, out, *nonblock)?;
            Ok((n, from, Default::default()))
        }
        Peer::Pair(file, nonblock) => match stream(file, |s| s.recv(out)) {
            Some((n, passed)) => Ok((n as u64, Vec::new(), passed)),
            None => Err(would_block(*nonblock)),
        },
    }
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let to = user::bytes(addr, addr_len as usize);
    send_to(&peer(fd, flags)?, user::bytes(buf, len as usize), to, Vec::new(), flags)
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (n, from, _) = recv_from(&peer(fd, flags)?, user::bytes_mut(buf, len as usize))?;
    if addr != 0 {
        write_addr(&from, addr, addr_len);
    }
    Ok(n)
}

fn word(m: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(m[at..at + 8].try_into().unwrap())
}

/// The buffers of a struct msghdr `m`: its iovecs (at 16, and how many, at
/// 24); its address is at 0 and the address's length at 8.
fn iovecs(m: &[u8]) -> impl Iterator<Item = &'static mut [u8]> {
    let iovs = user::bytes(word(m, 16), word(m, 24) as usize * 16);
    iovs.chunks(16).map(|v| user::bytes_mut(word(v, 0), word(v, 8) as usize))
}

/// A send from a struct msghdr `m`: its iovecs, to its address, passing
/// the files its control messages name (SCM_RIGHTS: on a socketpair; a
/// sender's own credentials go without being sent).
fn send_msg(peer: &Peer, m: &[u8], flags: u64) -> Result<u64> {
    let control = user::bytes(word(m, 32), word(m, 40) as usize);
    let mut files = Vec::new();
    let mut at = 0;
    // Each a struct cmsghdr: its length (u64), level, type, then data.
    while at + CMSG_HEAD <= control.len() {
        let len = word(control, at) as usize;
        let what = (u32_at(control, at + 8), u32_at(control, at + 12));
        if len < CMSG_HEAD || len > control.len() - at {
            return Err(EINVAL);
        }
        if what == (SOL_SOCKET, SCM_RIGHTS) {
            for fd in control[at + CMSG_HEAD..at + len].as_chunks::<4>().0 {
                files.push(fd::file(u32::from_le_bytes(*fd) as u64)?);
            }
        }
        at += len.next_multiple_of(8);
    }
    if !files.is_empty() && matches!(peer, Peer::Inet(..)) {
        crate::host::missing("files passed on a socket not a socketpair (dropped)".into());
    }
    let to = user::bytes(word(m, 0), word(m, 8) as u32 as usize);
    let bytes = iovecs(m).collect::<Vec<_>>().concat();
    send_to(peer, &bytes, to, files, flags)
}

/// A struct cmsghdr's length (u64), level, and type (u32s).
const CMSG_HEAD: usize = 16;

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

pub fn sendmsg(fd: u64, msg: u64, flags: u64) -> Result<u64> {
    send_msg(&peer(fd, flags)?, user::bytes(msg, 56), flags)
}

/// Several sends, each a struct mmsghdr: a struct msghdr, and how much was
/// sent (u32, at 56). glibc's resolver sends its two queries so.
pub fn sendmmsg(fd: u64, msgs: u64, count: u64, flags: u64) -> Result<u64> {
    let peer = peer(fd, flags)?;
    let mut sent = 0;
    for m in user::bytes_mut(msgs, count as usize * 64).chunks_mut(64) {
        match send_msg(&peer, m, flags) {
            Ok(n) => m[56..60].copy_from_slice(&(n as u32).to_le_bytes()),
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
    let peer = peer(fd, flags)?;
    let m = user::bytes_mut(msg, 56);
    let room = iovecs(m).map(|b| b.len()).sum::<usize>();
    let mut buf = alloc::vec![0; room.min(IO_BUF_SIZE)];
    let (n, from, (files, cred)) = recv_from(&peer, &mut buf)?;
    let mut rest = &buf[..n as usize];
    for b in iovecs(m) {
        let k = rest.len().min(b.len());
        b[..k].copy_from_slice(&rest[..k]);
        rest = &rest[k..];
    }
    if word(m, 0) != 0 {
        write_addr(&from, word(m, 0), msg + 8);
    }
    let control = user::bytes_mut(word(m, 32), word(m, 40) as usize);
    if !control.is_empty() && matches!(peer, Peer::Inet(..)) {
        crate::host::missing("control messages on a socket not a socketpair (none come)".into());
    }
    let mut used = 0;
    let mut truncated = false;
    if let Some(cred) = cred {
        truncated |=
            !put_cmsg(control, &mut used, SCM_CREDENTIALS, &cred.map(u32::to_le_bytes).concat());
    }
    let sent = files.len();
    let fit = (control.len().saturating_sub(used + CMSG_HEAD) / 4).min(sent);
    let cloexec = flags as u32 & MSG_CMSG_CLOEXEC != 0;
    let mut fds = Vec::new();
    for file in files.into_iter().take(fit) {
        // No fd left for one (EMFILE): it and the rest are dropped.
        let Ok(fd) = fd::install(file, 0, cloexec) else { break };
        fds.extend((fd as u32).to_le_bytes());
    }
    if !fds.is_empty() {
        put_cmsg(control, &mut used, SCM_RIGHTS, &fds);
    }
    let msg_flags = if truncated || fds.len() / 4 < sent { MSG_CTRUNC } else { 0 };
    m[40..48].copy_from_slice(&(used as u64).to_le_bytes());
    m[48..52].copy_from_slice(&msg_flags.to_le_bytes());
    Ok(n)
}

/// A control message, at `used` in `control` if it fits (false if not).
fn put_cmsg(control: &mut [u8], used: &mut usize, ty: u32, data: &[u8]) -> bool {
    let len = CMSG_HEAD + data.len();
    let Some(c) = control.get_mut(*used..*used + len) else { return false };
    c[..8].copy_from_slice(&(len as u64).to_le_bytes());
    c[8..12].copy_from_slice(&SOL_SOCKET.to_le_bytes());
    c[12..16].copy_from_slice(&ty.to_le_bytes());
    c[CMSG_HEAD..].copy_from_slice(data);
    *used = (*used + len.next_multiple_of(8)).min(control.len());
    true
}

/// Write a sockaddr (or an option's value) for a caller with room for
/// `*addr_len` bytes, as Linux does: truncated if need be, and `*addr_len`
/// set to its full length.
fn write_addr(sockaddr: &[u8], addr: u64, addr_len: u64) {
    let len = user::bytes_mut(addr_len, 4);
    let room = u32::from_le_bytes(len[..].try_into().unwrap()) as usize;
    let n = room.min(sockaddr.len());
    user::bytes_mut(addr, n).copy_from_slice(&sockaddr[..n]);
    len.copy_from_slice(&(sockaddr.len() as u32).to_le_bytes());
}

pub fn getpeername(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let name = match peer(fd, 0)? {
        Peer::Pair(..) => UNNAMED.to_vec(),
        Peer::Inet(socket, _) => socket.borrow().peer.clone().ok_or(ENOTCONN)?,
    };
    write_addr(&name, addr, addr_len);
    Ok(0)
}

/// Where bound, or else (the host's business) any address, port 0, in
/// the peer's form: an IPv6 socket connected to an IPv4 address has an
/// IPv4-mapped one (glibc's getaddrinfo asserts it, sorting addresses).
pub fn getsockname(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let socket = match peer(fd, 0)? {
        Peer::Pair(..) => {
            write_addr(&UNNAMED, addr, addr_len);
            return Ok(0);
        }
        Peer::Inet(socket, _) => socket,
    };
    let s = socket.borrow();
    let local = s.local.clone().unwrap_or_else(|| {
        let mut local = any(s.family);
        // A dual-stack socket takes IPv4 peers as sockaddr_in or mapped.
        let v4 = |a: &[u8]| {
            a.get(..2) == Some(&(AF_INET as u16).to_le_bytes())
                || a.get(8..20) == Some(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff])
        };
        if s.family == AF_INET6 && s.peer.as_deref().is_some_and(v4) {
            local[18..20].fill(0xff);
        }
        local
    });
    write_addr(&local, addr, addr_len);
    Ok(0)
}

pub fn shutdown(fd: u64, how: u64) -> Result<u64> {
    // Closing a direction is dropping that half of the stream.
    let close = |stream: &mut Stream| {
        let (rd, wr) = (how as u32 != SHUT_WR, how as u32 != SHUT_RD);
        drop(Stream { rx: stream.rx.take_if(|_| rd), tx: stream.tx.take_if(|_| wr) });
    };
    match peer(fd, 0)? {
        Peer::Pair(file, _) => {
            if let Kind::Pipe(stream) = &mut file.borrow().node.borrow_mut().kind {
                close(stream);
            }
        }
        Peer::Inet(socket, _) => {
            let mut s = socket.borrow_mut();
            if let Some(stream) = &mut s.stream {
                close(stream);
            } else {
                let host = s.host.ok_or(ENOTCONN)?;
                host::call(NET_SHUTDOWN, host, &[&(how as u32).to_le_bytes()]).0?;
            }
        }
    }
    Ok(0)
}

/// Options are kept, for getsockopt to read back, and change nothing: the
/// host socket keeps its defaults. A socketpair's end keeps only
/// SO_PASSCRED: its reads then come with the sender's credentials (Chrome
/// sets it, and finds a zygote child's pid so).
pub fn setsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let socket = match peer(fd, 0)? {
        Peer::Inet(socket, _) => socket,
        Peer::Pair(file, _) => {
            if (level as u32, name as u32) == (SOL_SOCKET, SO_PASSCRED) && len >= 4 {
                let on = u32::from_le_bytes(user::bytes(val, 4).try_into().unwrap()) != 0;
                stream(&file, |s| s.rx.as_ref().map(|rx| rx.borrow_mut().passcred = on));
            }
            return Ok(0);
        }
    };
    if len >= 4 {
        let value = u32::from_le_bytes(user::bytes(val, 4).try_into().unwrap());
        socket.borrow_mut().options.insert((level as u32, name as u32), value);
    }
    Ok(0)
}

/// SO_TYPE is the type; any other option reads as set, or 0 (SO_ERROR: no
/// error, since connecting finishes at once).
pub fn getsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let key = (level as u32, name as u32);
    let value = match peer(fd, 0)? {
        Peer::Pair(..) if key == (SOL_SOCKET, SO_TYPE) => SOCK_STREAM,
        Peer::Pair(..) => 0,
        Peer::Inet(s, _) if key == (SOL_SOCKET, SO_TYPE) => s.borrow().ty,
        Peer::Inet(s, _) => s.borrow().options.get(&key).copied().unwrap_or(0),
    };
    write_addr(&value.to_le_bytes(), val, len);
    Ok(0)
}

/// Whether `socket` can be read (or accepted from), and written, now.
pub fn ready(socket: &SocketRef) -> (bool, bool) {
    let s = socket.borrow();
    let host = match (&s.stream, &s.queue, s.host) {
        (Some(stream), ..) => return stream.ready(),
        (_, Some(queue), _) => return (!queue.is_empty(), false),
        (.., Some(host)) => host,
        _ => return (false, false),
    };
    drop(s);
    let no_wait = 0u64.to_le_bytes();
    let want = [&no_wait[..], &host.to_le_bytes(), &(POLLIN | POLLOUT).to_le_bytes()];
    let (_, events) = host::call(NET_WAIT, 0, &want);
    let events = ready_for(u32::from_le_bytes(events[..4].try_into().unwrap()));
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
            let (host, events) = (s.host, s.awaited);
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
        crate::proc::event();
    }
    Some(passed)
}
