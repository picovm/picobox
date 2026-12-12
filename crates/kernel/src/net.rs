//! Internet sockets, at the socket level (see worldline-abi's NET): the VMM
//! has the host sockets, and the host's TCP/IP does the protocol; we keep
//! what programs see, so fds, poll, and epoll work as for any file.
//!
//! Poll and epoll ask the VMM whether a socket is ready (`ready`); what it
//! says is kept, and a receive or send that would block clears it too.
//! When no thread can run, `wait` asks the VMM to wait for the sockets
//! found not ready, so only those make time pass for real; with none, time
//! jumps as usual.

use crate::file::open_file;
use crate::fs::{self, Kind};
use crate::{BLOCK, Global, Result, fd, phys, user_bytes, user_bytes_mut};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::slice;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{
    AF_INET, AF_INET6, MSG_DONTWAIT, SO_TYPE, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET,
};
use worldline_abi::{
    IO_BUF, IO_BUF_SIZE, NET, NET_ADDR_SIZE, NET_CLOSE, NET_CONNECT, NET_RECV, NET_SEND,
    NET_SHUTDOWN, NET_SOCKET, NET_WAIT,
};

pub struct Socket {
    /// SOCK_STREAM or SOCK_DGRAM.
    ty: u32,
    family: u32,
    /// The VMM's socket.
    host: u32,
    /// The peer's address, once connected.
    peer: Option<Vec<u8>>,
    readable: bool,
    writable: bool,
}

pub type SocketRef = Rc<RefCell<Socket>>;

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = call(NET_CLOSE, self.host, &[]);
    }
}

static ENABLED: Global<bool> = Global::new(false);
/// Every socket, for `wait`.
static SOCKETS: Global<Vec<Weak<RefCell<Socket>>>> = Global::new(Vec::new());

/// With the network or not (a boot flag): without it there are no
/// internet sockets.
pub fn init(enabled: bool) {
    *ENABLED.get() = enabled;
}

/// A request to the VMM: the result, and the answer's data, in IO_BUF
/// until the next request.
fn call(op: u32, sock: u32, data: &[&[u8]]) -> (Result<usize>, &'static [u8]) {
    let buf = unsafe { slice::from_raw_parts_mut(phys(IO_BUF), IO_BUF_SIZE) };
    buf[..4].copy_from_slice(&op.to_le_bytes());
    buf[4..8].copy_from_slice(&sock.to_le_bytes());
    let mut len = 8;
    for d in data {
        buf[len..len + d.len()].copy_from_slice(d);
        len += d.len();
    }
    unsafe { phys(NET).cast::<u64>().write_volatile(len as u64) };
    let result = i64::from_le_bytes(buf[..8].try_into().unwrap());
    let result = match result {
        ..0 => Err(-result as u32),
        n => Ok(n as usize),
    };
    (result, &buf[8..])
}

pub fn socket(domain: u64, ty: u64) -> Result<u64> {
    let (family, flags) = (domain as u32, ty as u32);
    if !*ENABLED.get() || !matches!(family, AF_INET | AF_INET6) {
        return Err(EAFNOSUPPORT);
    }
    let ty = flags & 0xf;
    if !matches!(ty, SOCK_STREAM | SOCK_DGRAM) {
        return Err(EINVAL);
    }
    let host = call(NET_SOCKET, ty, &[&family.to_le_bytes()]).0? as u32;
    let socket = Rc::new(RefCell::new(Socket {
        ty,
        family,
        host,
        peer: None,
        readable: true,
        writable: true,
    }));
    let sockets = SOCKETS.get();
    sockets.retain(|s| s.strong_count() > 0);
    sockets.push(Rc::downgrade(&socket));
    let node = fs::new_node(S_IFSOCK | 0o777, Kind::Inet(socket));
    // SOCK_NONBLOCK and SOCK_CLOEXEC are O_NONBLOCK and O_CLOEXEC.
    let file = open_file(node, O_RDWR | flags & O_NONBLOCK);
    fd::install(file, 0, flags & O_CLOEXEC != 0)
}

/// An fd's socket, and whether it is non-blocking.
fn socket_of(fd: u64) -> Result<(SocketRef, bool)> {
    let file = fd::file(fd)?;
    let file = file.borrow();
    match &file.node.borrow().kind {
        Kind::Inet(s) => Ok((s.clone(), file.flags & O_NONBLOCK != 0)),
        _ => Err(ENOTSOCK),
    }
}

/// Connecting waits for the VMM's connect, so it is done at once, even
/// for a non-blocking socket.
pub fn connect(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd)?;
    let mut s = socket.borrow_mut();
    if s.peer.is_some() && s.ty == SOCK_STREAM {
        return Err(EISCONN);
    }
    let addr = user_bytes(addr, len as usize);
    call(NET_CONNECT, s.host, &[addr]).0?;
    s.peer = Some(addr.to_vec());
    Ok(0)
}

/// Binding to any address and port 0 (as resolvers do before sending) is
/// what the host does anyway when it sends; no other address is ours.
pub fn bind(fd: u64, addr: u64, len: u64) -> Result<u64> {
    socket_of(fd)?;
    let addr = user_bytes(addr, len as usize);
    // The port and the address follow the family; zero is "any".
    match addr
        .get(2..)
        .is_some_and(|rest| rest.iter().all(|&b| b == 0))
    {
        true => Ok(0),
        false => Err(EADDRNOTAVAIL),
    }
}

/// A receive: the bytes, and who sent them.
fn recv(socket: &SocketRef, out: &mut [u8], nonblock: bool) -> Result<(u64, &'static [u8])> {
    let mut s = socket.borrow_mut();
    let max = out.len().min(IO_BUF_SIZE - 8 - 4 - NET_ADDR_SIZE) as u32;
    match call(NET_RECV, s.host, &[&max.to_le_bytes()]) {
        (Err(EAGAIN), _) => {
            s.readable = false;
            Err(if nonblock { EAGAIN } else { BLOCK })
        }
        (Err(e), _) => Err(e),
        (Ok(n), data) => {
            let (from, bytes) = data.split_at(4 + NET_ADDR_SIZE);
            out[..n].copy_from_slice(&bytes[..n]);
            let from_len = u32::from_le_bytes(from[..4].try_into().unwrap()) as usize;
            Ok((n as u64, &from[4..4 + from_len.min(NET_ADDR_SIZE)]))
        }
    }
}

/// A send, to `to` if not empty, or else to the peer.
fn send(socket: &SocketRef, bytes: &[u8], to: &[u8], nonblock: bool) -> Result<u64> {
    let mut s = socket.borrow_mut();
    let room = IO_BUF_SIZE - 8 - 4 - to.len();
    let bytes = &bytes[..bytes.len().min(room)];
    let to_len = (to.len() as u32).to_le_bytes();
    match call(NET_SEND, s.host, &[&to_len, to, bytes]).0 {
        Err(EAGAIN) => {
            s.writable = false;
            Err(if nonblock { EAGAIN } else { BLOCK })
        }
        r => r.map(|n| n as u64),
    }
}

/// What a read of the socket does.
pub fn read(socket: &SocketRef, out: &mut [u8], nonblock: bool) -> Result<u64> {
    recv(socket, out, nonblock).map(|(n, _)| n)
}

/// What a write to the socket does.
pub fn write(socket: &SocketRef, bytes: &[u8], nonblock: bool) -> Result<u64> {
    send(socket, bytes, &[], nonblock)
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd)?;
    let to = user_bytes(addr, addr_len as usize);
    let nonblock = nonblock || flags as u32 & MSG_DONTWAIT != 0;
    send(&socket, user_bytes(buf, len as usize), to, nonblock)
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd)?;
    let nonblock = nonblock || flags as u32 & MSG_DONTWAIT != 0;
    let (n, from) = recv(&socket, user_bytes_mut(buf, len as usize), nonblock)?;
    if addr != 0 {
        write_addr(from, addr, addr_len);
    }
    Ok(n)
}

fn word(m: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(m[at..at + 8].try_into().unwrap())
}

/// Several sends, each a struct mmsghdr: a struct msghdr (the address, at
/// 0, and its length, at 8; the iovecs, at 16, and how many, at 24) and how
/// much was sent (u32, at 56). glibc's resolver sends its two queries so.
pub fn sendmmsg(fd: u64, msgs: u64, count: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd)?;
    let nonblock = nonblock || flags as u32 & MSG_DONTWAIT != 0;
    let mut sent = 0;
    for m in user_bytes_mut(msgs, count as usize * 64).chunks_mut(64) {
        let to = user_bytes(word(m, 0), word(m, 8) as u32 as usize);
        let mut bytes = Vec::new();
        for iov in user_bytes(word(m, 16), word(m, 24) as usize * 16).chunks(16) {
            bytes.extend_from_slice(user_bytes(word(iov, 0), word(iov, 8) as usize));
        }
        match send(&socket, &bytes, to, nonblock) {
            Ok(n) => m[56..60].copy_from_slice(&(n as u32).to_le_bytes()),
            Err(e) if sent == 0 => return Err(e),
            Err(_) => break,
        }
        sent += 1;
    }
    Ok(sent)
}

/// A receive into a struct msghdr (as in `sendmmsg`), spread over its
/// iovecs, with the sender's address and no control messages (its length,
/// at 40, and the flags, at 48, become 0). musl's resolver receives so.
pub fn recvmsg(fd: u64, msg: u64, flags: u64) -> Result<u64> {
    let (socket, nonblock) = socket_of(fd)?;
    let nonblock = nonblock || flags as u32 & MSG_DONTWAIT != 0;
    let m = user_bytes_mut(msg, 56);
    let iovs = user_bytes(word(m, 16), word(m, 24) as usize * 16);
    let room = iovs.chunks(16).map(|v| word(v, 8) as usize).sum::<usize>();
    let mut buf = alloc::vec![0; room.min(IO_BUF_SIZE)];
    let (n, from) = recv(&socket, &mut buf, nonblock)?;
    let mut rest = &buf[..n as usize];
    for v in iovs.chunks(16) {
        let k = rest.len().min(word(v, 8) as usize);
        user_bytes_mut(word(v, 0), k).copy_from_slice(&rest[..k]);
        rest = &rest[k..];
    }
    if word(m, 0) != 0 {
        write_addr(from, word(m, 0), msg + 8);
    }
    m[40..56].fill(0);
    Ok(n)
}

/// Write a sockaddr for a caller with room for `*addr_len` bytes, as Linux
/// does: truncated if need be, and `*addr_len` set to its full length.
fn write_addr(sockaddr: &[u8], addr: u64, addr_len: u64) {
    let len = user_bytes_mut(addr_len, 4);
    let room = u32::from_le_bytes(len[..].try_into().unwrap()) as usize;
    let n = room.min(sockaddr.len());
    user_bytes_mut(addr, n).copy_from_slice(&sockaddr[..n]);
    len.copy_from_slice(&(sockaddr.len() as u32).to_le_bytes());
}

pub fn getpeername(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let (socket, _) = socket_of(fd)?;
    write_addr(
        socket.borrow().peer.as_ref().ok_or(ENOTCONN)?,
        addr,
        addr_len,
    );
    Ok(0)
}

/// The local address is the host's business: any address, port 0.
pub fn getsockname(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let family = socket_of(fd)?.0.borrow().family;
    let mut sockaddr = match family {
        AF_INET => alloc::vec![0; 16],
        _ => alloc::vec![0; 28],
    };
    sockaddr[..2].copy_from_slice(&(family as u16).to_le_bytes());
    write_addr(&sockaddr, addr, addr_len);
    Ok(0)
}

pub fn shutdown(fd: u64, how: u64) -> Result<u64> {
    let host = socket_of(fd)?.0.borrow().host;
    call(NET_SHUTDOWN, host, &[&(how as u32).to_le_bytes()]).0?;
    Ok(0)
}

/// Options are accepted and ignored: the host socket keeps its defaults.
pub fn setsockopt(fd: u64) -> Result<u64> {
    socket_of(fd).map(|_| 0)
}

/// SO_TYPE is the type; any other option reads as 0 (SO_ERROR: no error,
/// since connecting finishes at once).
pub fn getsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<u64> {
    let ty = socket_of(fd)?.0.borrow().ty;
    let value = match (level as u32, name as u32) {
        (SOL_SOCKET, SO_TYPE) => ty,
        _ => 0,
    };
    let len = user_bytes_mut(len, 4);
    let n = (u32::from_le_bytes(len[..].try_into().unwrap()) as usize).min(4);
    user_bytes_mut(val, n).copy_from_slice(&value.to_le_bytes()[..n]);
    len.copy_from_slice(&(n as u32).to_le_bytes());
    Ok(0)
}

/// Whether `socket` can be read, and written, now.
pub fn ready(socket: &SocketRef) -> (bool, bool) {
    let host = socket.borrow().host;
    let mut data = 0u64.to_le_bytes().to_vec(); // no time to wait
    data.extend(host.to_le_bytes());
    data.extend((POLLIN | POLLOUT).to_le_bytes());
    let (_, events) = call(NET_WAIT, 0, &[&data]);
    let events = u32::from_le_bytes(events[..4].try_into().unwrap());
    let mut s = socket.borrow_mut();
    update(&mut s, events);
    (s.readable, s.writable)
}

/// What the VMM said about a socket. An error or a hangup is for whoever
/// reads or writes to find.
fn update(s: &mut Socket, events: u32) {
    s.readable = events & (POLLIN | POLLERR | POLLHUP) != 0;
    s.writable = events & (POLLOUT | POLLERR | POLLHUP) != 0;
}

/// When no thread can run: wait until a socket a program found not ready
/// is ready, or `timeout` ns (if any) pass. Returns how long that took, or
/// None if no socket awaits anything.
pub fn wait(timeout: Option<u64>) -> Option<u64> {
    let awaited: Vec<(SocketRef, u32, u32)> = (SOCKETS.get().iter())
        .filter_map(Weak::upgrade)
        .filter_map(|socket| {
            let s = socket.borrow();
            let events = (!s.readable as u32 * POLLIN) | (!s.writable as u32 * POLLOUT);
            let host = s.host;
            drop(s);
            (events != 0).then_some((socket, host, events))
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
    let (passed, events) = call(NET_WAIT, 0, &[&data]);
    let passed = passed.expect("the VMM can't wait for the network") as u64;
    let mut ready = false;
    for ((socket, ..), e) in awaited.iter().zip(events.as_chunks::<4>().0) {
        let e = u32::from_le_bytes(*e);
        update(&mut socket.borrow_mut(), e);
        ready |= e != 0;
    }
    if ready {
        crate::proc::event();
    }
    Some(passed)
}
