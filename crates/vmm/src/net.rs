//! The network, at the socket level: the guest's internet sockets are host
//! sockets here, which we use on its behalf (requests: see worldline-abi).
//! The host's TCP/IP does the protocol; the guest keeps the sockets' state
//! as programs see it. The kernel is ours and makes its requests right;
//! what its programs choose (a socket's family, an address) is checked,
//! and the host's own addresses are refused (`Net::refuse`).

use std::io;
use std::mem::offset_of;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;
use worldline_abi::{
    ANSWER_HEAD, Answer, NET_ADDR_SIZE, NET_CLOSE, NET_CONNECT, NET_RECV, NET_SEND, NET_SHUTDOWN,
    NET_SOCKET, NET_WAIT, REQUEST_HEAD, Request, read_head, write_head,
};

/// A guest's host sockets, by the number the guest knows them by, and
/// where it may connect and send. `Net::default()` is no network.
#[derive(Default)]
pub struct Net {
    reach: Reach,
    sockets: Vec<Socket>,
}

/// Where the guest may connect and send.
#[derive(Default, PartialEq)]
pub enum Reach {
    /// No network: the guest may not open a socket, whatever its kernel
    /// thinks.
    #[default]
    Nothing,
    /// Every address but the host's own (`Net::refuse`), as `docker run`.
    Internet,
    /// The host's own addresses too (tests' servers on its loopback).
    AlsoHost,
}

enum Socket {
    Open(OwnedFd),
    /// Closed, or the parent's connection in a forked copy (it stays the
    /// parent's).
    Gone,
}

fn errno() -> i64 {
    -(io::Error::last_os_error().raw_os_error().unwrap() as i64)
}

/// A syscall's return value as an answer: >= 0, or -errno.
fn check(ret: isize) -> i64 {
    if ret < 0 { errno() } else { ret as i64 }
}

/// An internet address (a whole sockaddr_in or sockaddr_in6) and what it
/// says, or None.
fn sockaddr(sa: &[u8]) -> Option<(&[u8], SocketAddr)> {
    let addr = socket_addr(sa)?;
    let len = match addr {
        SocketAddr::V4(_) => size_of::<libc::sockaddr_in>(),
        SocketAddr::V6(_) => size_of::<libc::sockaddr_in6>(),
    };
    Some((sa.get(..len)?, addr))
}

/// Where a sockaddr_in's or sockaddr_in6's port is (the same place in
/// both), and its address.
const PORT: usize = offset_of!(libc::sockaddr_in, sin_port);
const IPV4: usize = offset_of!(libc::sockaddr_in, sin_addr);
const IPV6: usize = offset_of!(libc::sockaddr_in6, sin6_addr);

/// What a sockaddr_in or sockaddr_in6 says, or None (another family, or
/// too short for its address).
pub fn socket_addr(sa: &[u8]) -> Option<SocketAddr> {
    let port = u16::from_be_bytes(*sa.get(PORT..)?.first_chunk()?);
    let ip = match u16::from_le_bytes(*sa.first_chunk()?) as i32 {
        libc::AF_INET => IpAddr::from(*sa.get(IPV4..)?.first_chunk::<4>()?),
        libc::AF_INET6 => IpAddr::from(*sa.get(IPV6..)?.first_chunk::<16>()?),
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

impl Net {
    pub fn new(reach: Reach) -> Self {
        Net { reach, sockets: Vec::new() }
    }

    /// Why the guest may not reach `addr`, if it may not: the VMM's
    /// sockets are the host's, so the guest's loopback (one its own
    /// listeners don't take) would be the host's, which answers as if
    /// nothing listened there, as a container's own localhost would. The
    /// rest of the network is open, as docker's is.
    fn refuse(&self, addr: SocketAddr) -> Option<i64> {
        // An IPv4-mapped IPv6 address is the IPv4 one.
        let ip = addr.ip().to_canonical();
        let own = ip.is_loopback() || ip.is_unspecified();
        (own && self.reach != Reach::AlsoHost).then_some(-libc::ECONNREFUSED as i64)
    }

    /// In a forked copy of the VM: the parent's connections stay the
    /// parent's, so here they are reset.
    pub fn reset(&mut self) {
        for socket in &mut self.sockets {
            *socket = Socket::Gone;
        }
    }

    /// Serve `request`, putting the answer in `answer`; returns its length.
    pub fn call(&mut self, request: &[u8], answer: &mut [u8]) -> usize {
        let now = crate::host_time();
        let out = &mut answer[ANSWER_HEAD..];
        let Request { op, handle: sock } = read_head(request);
        let data = &request[REQUEST_HEAD..];
        let (result, extra) = match op {
            NET_SOCKET => (self.socket(sock, read_head(data)), 0),
            NET_WAIT => self.wait(data, out),
            NET_CLOSE => {
                self.sockets[sock as usize] = Socket::Gone;
                (0, 0)
            }
            _ => match &self.sockets[sock as usize] {
                Socket::Gone => (-libc::ECONNRESET as i64, 0),
                Socket::Open(fd) => self.use_socket(fd.as_raw_fd(), op, data, out),
            },
        };
        write_head(answer, Answer { result, time: now });
        ANSWER_HEAD + extra
    }

    /// A new socket: SOCK_STREAM or SOCK_DGRAM, AF_INET or AF_INET6 (the
    /// VMM is the boundary: whatever the kernel asks, no other kind).
    fn socket(&mut self, ty: u32, family: u32) -> i64 {
        let (ty, family) = (ty as i32, family as i32);
        let ok = self.reach != Reach::Nothing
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
        self.sockets.push(Socket::Open(fd));
        self.sockets.len() as i64 - 1
    }

    /// Connecting blocks (the whole VM waits); sending and receiving don't.
    fn use_socket(&self, fd: i32, op: u32, data: &[u8], out: &mut [u8]) -> (i64, usize) {
        match op {
            NET_CONNECT => match sockaddr(data) {
                Some((_, addr)) if let Some(e) = self.refuse(addr) => (e, 0),
                Some((sa, _)) => {
                    let len = sa.len() as libc::socklen_t;
                    (check(unsafe { libc::connect(fd, sa.as_ptr().cast(), len) } as isize), 0)
                }
                None => (-libc::EAFNOSUPPORT as i64, 0),
            },
            NET_SEND => {
                let addr_len: u32 = read_head(data);
                let (addr, bytes) = data[4..].split_at(addr_len as usize);
                let (to, to_len) = match (addr.len(), sockaddr(addr)) {
                    (0, _) => (std::ptr::null(), 0),
                    (_, Some((_, a))) if let Some(e) = self.refuse(a) => return (e, 0),
                    (_, Some((sa, _))) => (sa.as_ptr(), sa.len() as libc::socklen_t),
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
                let [max, flags]: [u32; 2] = read_head(data);
                // Only MSG_PEEK passes: other flags a program chose
                // (MSG_WAITALL) would block the VMM.
                let flags = libc::MSG_DONTWAIT | (flags as i32 & libc::MSG_PEEK);
                let bytes = &mut bytes[..max as usize];
                let mut addr = [0u8; NET_ADDR_SIZE];
                let mut addr_len = NET_ADDR_SIZE as libc::socklen_t;
                let n = unsafe {
                    let (buf, from) = (bytes.as_mut_ptr().cast(), addr.as_mut_ptr().cast());
                    libc::recvfrom(fd, buf, bytes.len(), flags, from, &mut addr_len)
                };
                from[..4].copy_from_slice(&addr_len.to_le_bytes());
                from[4..].copy_from_slice(&addr);
                (check(n), 4 + NET_ADDR_SIZE + n.max(0) as usize)
            }
            NET_SHUTDOWN => {
                let how: u32 = read_head(data);
                (check(unsafe { libc::shutdown(fd, how as i32) } as isize), 0)
            }
            _ => unreachable!("NET op {op}"),
        }
    }

    /// Wait until one of the sockets has an event it awaits, or the timeout
    /// passes; the answer is the time that passed and each one's events.
    fn wait(&self, data: &[u8], out: &mut [u8]) -> (i64, usize) {
        let timeout: u64 = read_head(data);
        let (awaited, _) = data[8..].as_chunks::<8>();
        let mut fds: Vec<libc::pollfd> = awaited
            .iter()
            .map(|p| {
                let [sock, events] = read_head::<[u32; 2]>(p);
                let (fd, revents) = match &self.sockets[sock as usize] {
                    Socket::Open(fd) => (fd.as_raw_fd(), 0),
                    // A gone socket is ready for its reader or writer to find.
                    Socket::Gone => (-1, libc::POLLERR | libc::POLLHUP),
                };
                libc::pollfd { fd, events: events as i16, revents }
            })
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
        (read_head::<Answer>(&answer).result, answer)
    }

    /// Only the host's own addresses are refused, as a container's own
    /// localhost isn't the host's: private and link-local networks are
    /// open, as docker's are (requests' timeout tests time out on one).
    #[test]
    fn only_the_host_refuses() {
        let net = Net::new(Reach::Internet);
        let refused = |a: &str| net.refuse(a.parse().unwrap());
        let host = Some(-libc::ECONNREFUSED as i64);
        assert_eq!(refused("127.0.0.1:80"), host);
        assert_eq!(refused("[::ffff:127.0.0.1]:80"), host);
        assert_eq!(refused("0.0.0.0:80"), host);
        for open in ["10.255.255.1:80", "192.168.0.1:80", "169.254.169.254:80", "1.1.1.1:53"] {
            assert_eq!(refused(open), None, "{open}");
        }
        assert_eq!(Net::new(Reach::AlsoHost).refuse("127.0.0.1:80".parse().unwrap()), None);
    }

    /// Without the network, the VMM opens no socket, whatever the guest's
    /// kernel asks: the VMM is the boundary, not the kernel.
    #[test]
    fn no_network_without_net() {
        let socket = [NET_SOCKET, libc::SOCK_STREAM as u32, libc::AF_INET as u32];
        assert_eq!(call(&mut Net::default(), &socket).0, -libc::EAFNOSUPPORT as i64);
        assert!(call(&mut Net::new(Reach::Internet), &socket).0 >= 0);
    }

    /// In a forked copy, the parent's sockets answer as reset, and a wait
    /// for them returns at once, so the program finds out.
    #[test]
    fn reset() {
        let mut net = Net::new(Reach::Internet);
        let ty = [libc::SOCK_DGRAM as u32, libc::AF_INET as u32];
        let sock = call(&mut net, &[NET_SOCKET, ty[0], ty[1]]).0 as u32;
        net.reset();
        let recv = call(&mut net, &[NET_RECV, sock, 16, 0]).0;
        assert_eq!(recv, -libc::ECONNRESET as i64);
        // A wait with no timeout (u64::MAX, as two words) for the socket.
        let events = libc::POLLIN as u32;
        let wait = [NET_WAIT, 0, u32::MAX, u32::MAX, sock, events];
        let (_, answer) = call(&mut net, &wait);
        let revents = u32::from_le_bytes(answer[ANSWER_HEAD..][..4].try_into().unwrap());
        assert_eq!(revents as i16, libc::POLLERR | libc::POLLHUP);
    }
}
