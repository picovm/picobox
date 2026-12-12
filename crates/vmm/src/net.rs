//! The network, at the socket level: the guest's internet sockets are host
//! sockets here, which we use on its behalf (requests: see worldline-abi).
//! The host's TCP/IP does the protocol; the guest keeps the sockets' state
//! as programs see it. Requests come from the guest, so they are checked:
//! a bad one is an error answer, never a panic, and the guest reaches only
//! the addresses it may (see `Net::refuse`).

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;
use worldline_abi::{
    NET_ADDR_SIZE, NET_ANSWER_HEAD, NET_CLOSE, NET_CONNECT, NET_RECV, NET_REQUEST_HEAD, NET_SEND,
    NET_SHUTDOWN, NET_SOCKET, NET_WAIT,
};

/// A guest's host sockets, by the number the guest knows them by, and
/// where it may connect and send. `Net::default()` is no network: the
/// guest may not open a socket, whatever its kernel thinks.
#[derive(Default)]
pub struct Net {
    on: bool,
    sockets: Vec<Option<Socket>>,
    /// Everything is reachable, the host's own addresses too (tests' servers).
    host: bool,
}

enum Socket {
    Host(OwnedFd),
    /// The parent's connection, in a forked copy: it stays the parent's.
    Reset,
}

fn u32_at(data: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(i..i + 4)?.try_into().unwrap()))
}

fn errno() -> i64 {
    -(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO) as i64)
}

/// A syscall's return value as an answer: >= 0, or -errno.
fn check(ret: isize) -> i64 {
    if ret < 0 { errno() } else { ret as i64 }
}

/// An internet address (sockaddr_in or sockaddr_in6), or None.
fn sockaddr(addr: &[u8]) -> Option<&[u8]> {
    let family = u16::from_le_bytes(addr.get(..2)?.try_into().unwrap()) as i32;
    match family {
        libc::AF_INET => addr.get(..size_of::<libc::sockaddr_in>()),
        libc::AF_INET6 => addr.get(..size_of::<libc::sockaddr_in6>()),
        _ => None,
    }
}

const EINVAL: i64 = -libc::EINVAL as i64;

impl Net {
    /// The network; with `host`, the host's own and private addresses are
    /// reachable too.
    pub fn new(host: bool) -> Self {
        Net { on: true, host, ..Net::default() }
    }

    /// Why the guest may not reach `addr` (a sockaddr), if it may not. The
    /// host's own addresses answer as if nothing listened there (as a
    /// container's own localhost would), and link-local (cloud metadata),
    /// private, and shared (CGNAT) networks are unreachable: the VMM is
    /// the boundary, and these are behind it.
    fn refuse(&self, addr: &[u8]) -> Option<i64> {
        if self.host {
            return None;
        }
        // sin_addr, or sin6_addr (an IPv4 address there is one).
        let ip = if addr.len() == size_of::<libc::sockaddr_in>() {
            IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(&addr[4..8]).unwrap()))
        } else {
            let v6 = Ipv6Addr::from(<[u8; 16]>::try_from(&addr[8..24]).unwrap());
            v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4)
        };
        let local = match ip {
            IpAddr::V4(a) => {
                let [x, y, ..] = a.octets();
                let shared = x == 100 && y & 0xc0 == 64;
                a.is_private() || a.is_link_local() || a.is_broadcast() || shared
            }
            IpAddr::V6(a) => a.is_unicast_link_local() || a.is_unique_local(),
        };
        if ip.is_loopback() || ip.is_unspecified() {
            Some(-libc::ECONNREFUSED as i64)
        } else if local {
            Some(-libc::ENETUNREACH as i64)
        } else {
            None
        }
    }

    /// In a forked copy of the VM: the parent's connections stay the
    /// parent's, so here they are reset.
    pub fn reset(&mut self) {
        for socket in self.sockets.iter_mut().flatten() {
            *socket = Socket::Reset;
        }
    }

    /// Serve `request`, putting the answer in `answer`; returns its length.
    pub fn call(&mut self, request: &[u8], answer: &mut [u8]) -> usize {
        let (head, out) = answer.split_at_mut(NET_ANSWER_HEAD);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        head[8..].copy_from_slice(&(now.unwrap().as_nanos() as u64).to_le_bytes());
        let data = request.get(NET_REQUEST_HEAD..).unwrap_or_default();
        let (result, extra) = match (u32_at(request, 0), u32_at(request, 4)) {
            (Some(NET_SOCKET), Some(ty)) => (self.socket(ty, u32_at(data, 0)), 0),
            (Some(NET_WAIT), Some(_)) => self.wait(data, out),
            (Some(op), Some(sock)) => {
                match self.sockets.get(sock as usize).and_then(Option::as_ref) {
                    None => (-libc::EBADF as i64, 0),
                    // A reset socket can still be closed.
                    Some(_) if op == NET_CLOSE => {
                        self.sockets[sock as usize] = None;
                        (0, 0)
                    }
                    Some(Socket::Reset) => (-libc::ECONNRESET as i64, 0),
                    Some(Socket::Host(fd)) => self.use_socket(fd.as_raw_fd(), op, data, out),
                }
            }
            _ => (EINVAL, 0),
        };
        head[..8].copy_from_slice(&result.to_le_bytes());
        NET_ANSWER_HEAD + extra
    }

    /// A new socket: SOCK_STREAM or SOCK_DGRAM, AF_INET or AF_INET6.
    fn socket(&mut self, ty: u32, family: Option<u32>) -> i64 {
        let (ty, family) = (ty as i32, family.unwrap_or(0) as i32);
        let ok = self.on
            && matches!(ty, libc::SOCK_STREAM | libc::SOCK_DGRAM)
            && matches!(family, libc::AF_INET | libc::AF_INET6);
        if !ok {
            return -libc::EAFNOSUPPORT as i64;
        }
        let fd = unsafe { libc::socket(family, ty | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return errno();
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        self.sockets.push(Some(Socket::Host(fd)));
        self.sockets.len() as i64 - 1
    }

    /// Connecting blocks (the whole VM waits); sending and receiving don't.
    fn use_socket(&self, fd: i32, op: u32, data: &[u8], out: &mut [u8]) -> (i64, usize) {
        match op {
            NET_CONNECT => match sockaddr(data) {
                Some(addr) if let Some(e) = self.refuse(addr) => (e, 0),
                Some(addr) => {
                    let len = addr.len() as libc::socklen_t;
                    (check(unsafe { libc::connect(fd, addr.as_ptr().cast(), len) } as isize), 0)
                }
                None => (-libc::EAFNOSUPPORT as i64, 0),
            },
            NET_SEND => {
                let split = u32_at(data, 0).and_then(|n| data[4..].split_at_checked(n as usize));
                let Some((addr, bytes)) = split else { return (EINVAL, 0) };
                let (to, to_len) = match (addr.len(), sockaddr(addr)) {
                    (0, _) => (std::ptr::null(), 0),
                    (_, Some(a)) if let Some(e) = self.refuse(a) => return (e, 0),
                    (_, Some(a)) => (a.as_ptr(), a.len() as libc::socklen_t),
                    (_, None) => return (-libc::EAFNOSUPPORT as i64, 0),
                };
                let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
                let n = unsafe {
                    libc::sendto(fd, bytes.as_ptr().cast(), bytes.len(), flags, to.cast(), to_len)
                };
                (check(n), 0)
            }
            NET_RECV => {
                let (from, bytes) = out.split_at_mut(4 + NET_ADDR_SIZE);
                let max = (u32_at(data, 0).unwrap_or(0) as usize).min(bytes.len());
                let mut addr = [0u8; NET_ADDR_SIZE];
                let mut addr_len = NET_ADDR_SIZE as libc::socklen_t;
                let n = unsafe {
                    let (buf, from) = (bytes.as_mut_ptr().cast(), addr.as_mut_ptr().cast());
                    libc::recvfrom(fd, buf, max, libc::MSG_DONTWAIT, from, &mut addr_len)
                };
                from[..4].copy_from_slice(&addr_len.to_le_bytes());
                from[4..].copy_from_slice(&addr);
                (check(n), 4 + NET_ADDR_SIZE + n.max(0) as usize)
            }
            NET_SHUTDOWN => {
                let how = u32_at(data, 0).unwrap_or(u32::MAX) as i32;
                (check(unsafe { libc::shutdown(fd, how) } as isize), 0)
            }
            _ => (-libc::ENOSYS as i64, 0),
        }
    }

    /// Wait until one of the sockets has an event it awaits, or the timeout
    /// passes; the answer is the time that passed and each one's events.
    fn wait(&self, data: &[u8], out: &mut [u8]) -> (i64, usize) {
        let Some(timeout) = data.get(..8).map(|t| u64::from_le_bytes(t.try_into().unwrap())) else {
            return (EINVAL, 0);
        };
        let (awaited, _) = data[8..].as_chunks::<8>();
        let mut fds: Vec<libc::pollfd> = awaited
            .iter()
            .map(|p| {
                let (fd, revents) = match self.sockets.get(u32_at(p, 0).unwrap() as usize) {
                    Some(Some(Socket::Host(fd))) => (fd.as_raw_fd(), 0),
                    // A reset socket is ready for its reader or writer to find.
                    Some(Some(Socket::Reset)) => (-1, libc::POLLERR | libc::POLLHUP),
                    _ => (-1, 0),
                };
                libc::pollfd { fd, events: u32_at(p, 4).unwrap() as i16, revents }
            })
            .take(out.len() / 4)
            .collect();
        // Kept apart: poll overwrites revents.
        let resets: Vec<i16> = fds.iter().map(|fd| fd.revents).collect();
        let any_reset = resets.iter().any(|&r| r != 0);
        let ms = if any_reset {
            0
        } else if timeout == u64::MAX {
            -1
        } else {
            timeout.div_ceil(1_000_000).min(i32::MAX as u64) as i32
        };
        let start = Instant::now();
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if n < 0 {
            return (errno(), 0);
        }
        // Timed out: exactly the timeout passed, as far as the guest knows.
        let passed = if n == 0 && !any_reset {
            timeout
        } else {
            (start.elapsed().as_nanos() as u64).min(timeout)
        };
        for ((o, fd), r) in out.as_chunks_mut::<4>().0.iter_mut().zip(&fds).zip(resets) {
            o.copy_from_slice(&((fd.revents | r) as u16 as u32).to_le_bytes());
        }
        (passed.min(i64::MAX as u64) as i64, fds.len() * 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(net: &mut Net, words: &[u32]) -> (i64, [u8; 64]) {
        let request: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut answer = [0u8; 64];
        net.call(&request, &mut answer);
        (i64::from_le_bytes(answer[..8].try_into().unwrap()), answer)
    }

    /// A request too short for its operation is refused, not a panic: the
    /// guest writes it.
    #[test]
    fn short_requests() {
        let mut net = Net::new(false);
        for words in [&[][..], &[NET_WAIT], &[NET_RECV], &[NET_SOCKET]] {
            assert_eq!(call(&mut net, words).0, EINVAL, "{words:?}");
        }
        // A socket's operations with none of their arguments.
        let sock = call(&mut net, &[NET_SOCKET, libc::SOCK_DGRAM as u32, libc::AF_INET as u32]).0;
        for op in [NET_CONNECT, NET_SEND, NET_RECV, NET_SHUTDOWN, NET_WAIT] {
            assert!(call(&mut net, &[op, sock as u32]).0 < 0, "{op}");
        }
    }

    /// Without the network, the VMM opens no socket, whatever the guest's
    /// kernel asks: the VMM is the boundary, not the kernel.
    #[test]
    fn no_network_without_net() {
        let socket = [NET_SOCKET, libc::SOCK_STREAM as u32, libc::AF_INET as u32];
        assert_eq!(call(&mut Net::default(), &socket).0, -libc::EAFNOSUPPORT as i64);
        assert!(call(&mut Net::new(false), &socket).0 >= 0);
    }

    /// In a forked copy, the parent's sockets answer as reset, and a wait
    /// for them returns at once, so the program finds out.
    #[test]
    fn reset() {
        let mut net = Net::new(false);
        let ty = [libc::SOCK_DGRAM as u32, libc::AF_INET as u32];
        let sock = call(&mut net, &[NET_SOCKET, ty[0], ty[1]]).0 as u32;
        net.reset();
        let recv = call(&mut net, &[NET_RECV, sock, 16]).0;
        assert_eq!(recv, -libc::ECONNRESET as i64);
        // A wait with no timeout (u64::MAX, as two words) for the socket.
        let events = libc::POLLIN as u32;
        let wait = [NET_WAIT, 0, u32::MAX, u32::MAX, sock, events];
        let (_, answer) = call(&mut net, &wait);
        let revents = u32::from_le_bytes(answer[16..20].try_into().unwrap());
        assert_eq!(revents as i16, libc::POLLERR | libc::POLLHUP);
    }
}
