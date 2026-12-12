//! The network, at the socket level: the guest's internet sockets are host
//! sockets here, which we use on its behalf (requests: see kernook-abi).
//! The host's TCP/IP does the protocol; the guest keeps the sockets' state
//! as programs see it. The kernel is ours and makes its requests right;
//! what its programs choose (a socket's family, an address) is checked;
//! where they go is the host network's to say, as for a container.

use kernook_abi::{
    ANSWER_HEAD, Answer, NET_ADDR_SIZE, NET_CLOSE, NET_CONNECT, NET_RECV, NET_RECV_HEAD, NET_SEND,
    NET_SHUTDOWN, NET_SOCKET, NET_WAIT, REQUEST_HEAD, Request, read_head, socket_addr, write_head,
};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;

/// A guest's host sockets, by the number the guest knows them by. They
/// reach wherever the host's do.
#[derive(Default)]
pub struct Net {
    sockets: Vec<Socket>,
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

impl Net {
    /// In a forked copy of the VM: the parent's connections stay the
    /// parent's, so here they are reset.
    pub(crate) fn reset(&mut self) {
        for socket in &mut self.sockets {
            *socket = Socket::Gone;
        }
    }

    /// After the host answered `request`: a socket made without us (a
    /// replay answers from its journal) is numbered here too, and gone, so
    /// that when the run goes on live (a branch of a recording) its new
    /// sockets don't take the replayed ones' numbers, which answer as
    /// reset.
    pub(crate) fn answered(&mut self, request: &[u8], answer: &[u8]) {
        let made = read_head::<Answer>(answer).result;
        if read_head::<Request>(request).op == NET_SOCKET && made >= self.sockets.len() as i64 {
            self.sockets.resize_with(made as usize + 1, || Socket::Gone);
        }
    }

    /// Serve `request`, putting the answer in `answer`; returns its length.
    pub(crate) fn call(&mut self, request: &[u8], answer: &mut [u8]) -> usize {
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
        let ok = matches!(ty, libc::SOCK_STREAM | libc::SOCK_DGRAM)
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

    /// Connecting blocks (the whole VM waits) but for a non-blocking
    /// socket's; sending and receiving don't.
    fn use_socket(&self, fd: i32, op: u32, data: &[u8], out: &mut [u8]) -> (i64, usize) {
        match op {
            NET_CONNECT => {
                let sa = &data[4..];
                if socket_addr(sa).is_none() {
                    return (-libc::EAFNOSUPPORT as i64, 0);
                }
                // A non-blocking socket's: in progress, until its wait.
                let wait = if read_head::<u32>(data) != 0 { libc::O_NONBLOCK } else { 0 };
                unsafe { libc::fcntl(fd, libc::F_SETFL, wait) };
                let len = sa.len() as libc::socklen_t;
                (check(unsafe { libc::connect(fd, sa.as_ptr().cast(), len) } as isize), 0)
            }
            NET_SEND => {
                let addr_len: u32 = read_head(data);
                let (addr, bytes) = data[4..].split_at(addr_len as usize);
                let (to, to_len) = match (addr.len(), socket_addr(addr)) {
                    (0, _) => (std::ptr::null(), 0),
                    (_, Some(_)) => (addr.as_ptr(), addr.len() as libc::socklen_t),
                    (_, None) => return (-libc::EAFNOSUPPORT as i64, 0),
                };
                let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
                let n = unsafe {
                    libc::sendto(fd, bytes.as_ptr().cast(), bytes.len(), flags, to.cast(), to_len)
                };
                (check(n), 0)
            }
            NET_RECV => {
                let (from, bytes) = out.split_at_mut(NET_RECV_HEAD);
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
                (check(n), NET_RECV_HEAD + n.max(0) as usize)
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
                // A gone socket is -1, which poll skips: answered below.
                let fd = match &self.sockets[sock as usize] {
                    Socket::Open(fd) => fd.as_raw_fd(),
                    Socket::Gone => -1,
                };
                libc::pollfd { fd, events: events as i16, revents: 0 }
            })
            .collect();
        let any_gone = fds.iter().any(|pollfd| pollfd.fd < 0);
        let ms = if any_gone {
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
        let passed = if n == 0 && !any_gone {
            timeout
        } else {
            (start.elapsed().as_nanos() as u64).min(timeout)
        };
        for (o, pollfd) in out.as_chunks_mut::<4>().0.iter_mut().zip(&fds) {
            // A gone socket is ready for its reader or writer to find.
            let gone = pollfd.fd < 0;
            let revents = if gone { libc::POLLERR | libc::POLLHUP } else { pollfd.revents };
            o.copy_from_slice(&(revents as u16 as u32).to_le_bytes());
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

    /// In a forked copy, the parent's sockets answer as reset, and a wait
    /// for them returns at once, so the program finds out; a socket a
    /// replay made answers so once the run goes on live.
    #[test]
    fn reset() {
        let mut net = Net::default();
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
        // So does one a replay made (`answered`, its number from the
        // journal), and the next made here takes the number after it.
        let mut made = [0u8; ANSWER_HEAD];
        write_head(&mut made, Answer { result: 1, time: 0 });
        net.answered(&[NET_SOCKET.to_le_bytes(), [0; 4]].concat(), &made);
        assert_eq!(call(&mut net, &[NET_RECV, 1, 16, 0]).0, -libc::ECONNRESET as i64);
        assert_eq!(call(&mut net, &[NET_SOCKET, ty[0], ty[1]]).0, 2);
    }
}
