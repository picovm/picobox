//! Internet sockets, at the socket level (see worldline-abi's NET): the VMM
//! has the host sockets, and the host's TCP/IP does the protocol; we keep
//! what programs see, so fds, poll, and epoll work as for any file.
//!
//! A socket's readiness is what the VMM last told us, and starts as ready:
//! a receive that would block clears `readable`, a send that would block
//! clears `writable`. When no thread can run, `wait` asks the VMM about the
//! sockets a program found not ready, so only those make time pass for
//! real; with none, time jumps as usual.

use crate::file::open_file;
use crate::fs::{self, Kind};
use crate::{BLOCK, Global, Result, fd, phys, user_bytes, user_bytes_mut};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::slice;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{AF_INET, AF_INET6, SO_TYPE, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET};
use worldline_abi::{
    IO_BUF, IO_BUF_SIZE, NET, NET_CLOSE, NET_CONNECT, NET_RECV, NET_SEND, NET_SHUTDOWN, NET_WAIT,
};

pub struct Socket {
    /// SOCK_STREAM or SOCK_DGRAM.
    ty: u32,
    family: u32,
    /// The VMM's socket, once connected.
    host: Option<u32>,
    peer: Vec<u8>,
    pub readable: bool,
    pub writable: bool,
}

pub type SocketRef = Rc<RefCell<Socket>>;

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(host) = self.host {
            let _ = call(NET_CLOSE, host, &[]);
        }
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
    let socket = Rc::new(RefCell::new(Socket {
        ty,
        family,
        host: None,
        peer: Vec::new(),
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

fn socket_of(fd: u64) -> Result<SocketRef> {
    match &fd::file(fd)?.borrow().node.borrow().kind {
        Kind::Inet(s) => Ok(s.clone()),
        _ => Err(ENOTSOCK),
    }
}

/// Connecting waits for the VMM's connect, so it is done at once, even
/// for a non-blocking socket.
pub fn connect(fd: u64, addr: u64, len: u64) -> Result<u64> {
    let socket = socket_of(fd)?;
    let mut s = socket.borrow_mut();
    if s.host.is_some() {
        return Err(EISCONN);
    }
    let addr = user_bytes(addr, len as usize);
    let host = call(NET_CONNECT, s.ty, &[addr]).0?;
    (s.host, s.peer) = (Some(host as u32), addr.to_vec());
    Ok(0)
}

/// What a read of the socket does.
pub fn recv(socket: &SocketRef, out: &mut [u8], nonblock: bool) -> Result<u64> {
    let mut s = socket.borrow_mut();
    let host = s.host.ok_or(ENOTCONN)?;
    let max = out.len().min(IO_BUF_SIZE - 8) as u32;
    match call(NET_RECV, host, &[&max.to_le_bytes()]) {
        (Err(EAGAIN), _) => {
            s.readable = false;
            Err(if nonblock { EAGAIN } else { BLOCK })
        }
        (Err(e), _) => Err(e),
        (Ok(n), data) => {
            out[..n].copy_from_slice(&data[..n]);
            Ok(n as u64)
        }
    }
}

/// What a write to the socket does.
pub fn send(socket: &SocketRef, bytes: &[u8], nonblock: bool) -> Result<u64> {
    let mut s = socket.borrow_mut();
    let host = s.host.ok_or(ENOTCONN)?;
    let bytes = &bytes[..bytes.len().min(IO_BUF_SIZE - 8)];
    match call(NET_SEND, host, &[bytes]).0 {
        Err(EAGAIN) => {
            s.writable = false;
            Err(if nonblock { EAGAIN } else { BLOCK })
        }
        r => r.map(|n| n as u64),
    }
}

/// A send to an address connects first, if not yet connected (a DNS
/// lookup over UDP does that); the address is ignored after that.
pub fn sendto(fd: u64, buf: u64, len: u64, addr: u64, addr_len: u64) -> Result<u64> {
    if addr != 0 && socket_of(fd)?.borrow().host.is_none() {
        connect(fd, addr, addr_len)?;
    }
    crate::file::write(fd, buf, len)
}

/// Received from the peer, the only address a connected socket hears.
pub fn recvfrom(fd: u64, buf: u64, len: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let socket = socket_of(fd)?;
    let n = crate::file::read(fd, buf, len)?;
    if addr != 0 {
        write_addr(&socket.borrow().peer, addr, addr_len);
    }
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
    let socket = socket_of(fd)?;
    let s = socket.borrow();
    if s.host.is_none() {
        return Err(ENOTCONN);
    }
    write_addr(&s.peer, addr, addr_len);
    Ok(0)
}

/// The local address is the host's business: any address, port 0.
pub fn getsockname(fd: u64, addr: u64, addr_len: u64) -> Result<u64> {
    let family = socket_of(fd)?.borrow().family;
    let mut sockaddr = match family {
        AF_INET => alloc::vec![0; 16],
        _ => alloc::vec![0; 28],
    };
    sockaddr[..2].copy_from_slice(&(family as u16).to_le_bytes());
    write_addr(&sockaddr, addr, addr_len);
    Ok(0)
}

pub fn shutdown(fd: u64, how: u64) -> Result<u64> {
    let host = socket_of(fd)?.borrow().host.ok_or(ENOTCONN)?;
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
    let ty = socket_of(fd)?.borrow().ty;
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

/// When no thread can run: wait until a socket a program found not ready
/// is ready, or `timeout` ns (if any) pass. Returns how long that took, or
/// None if no socket awaits anything.
pub fn wait(timeout: Option<u64>) -> Option<u64> {
    let awaited: Vec<(SocketRef, u32, u32)> = (SOCKETS.get().iter())
        .filter_map(Weak::upgrade)
        .filter_map(|socket| {
            let s = socket.borrow();
            let events = (!s.readable as u32 * POLLIN) | (!s.writable as u32 * POLLOUT);
            let host = s.host.filter(|_| events != 0)?;
            drop(s);
            Some((socket, host, events))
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
        let mut s = socket.borrow_mut();
        // An error or a hangup is for whoever reads or writes to find.
        s.readable |= e & (POLLIN | POLLERR | POLLHUP) != 0;
        s.writable |= e & (POLLOUT | POLLERR | POLLHUP) != 0;
        ready |= e != 0;
    }
    if ready {
        crate::proc::event();
    }
    Some(passed)
}
