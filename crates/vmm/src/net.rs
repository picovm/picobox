//! The network, at the socket level: the guest's internet sockets are host
//! sockets here, which we use on its behalf (requests: see worldline-abi).
//! The host's TCP/IP does the protocol; the guest keeps the sockets' state
//! as programs see it. Requests come from the guest, so they are checked:
//! a bad one is an error answer, never a panic.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Instant;
use worldline_abi::{NET_CLOSE, NET_CONNECT, NET_RECV, NET_SEND, NET_SHUTDOWN, NET_WAIT};

/// A guest's host sockets, by the number the guest knows them by.
#[derive(Default)]
pub struct Net {
    sockets: Vec<Option<OwnedFd>>,
}

fn u32_at(data: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(i..i + 4)?.try_into().unwrap()))
}

fn errno() -> i64 {
    -(io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO) as i64)
}

/// A syscall's return value as an answer: >= 0, or -errno.
fn check(ret: isize) -> i64 {
    if ret < 0 { errno() } else { ret as i64 }
}

impl Net {
    /// Serve `request`, putting the answer in `answer`; returns its length.
    pub fn call(&mut self, request: &[u8], answer: &mut [u8]) -> usize {
        let (Some(op), Some(sock)) = (u32_at(request, 0), u32_at(request, 4)) else {
            answer[..8].copy_from_slice(&(-libc::EINVAL as i64).to_le_bytes());
            return 8;
        };
        let data = &request[8..];
        let (result, out) = answer.split_at_mut(8);
        let (result_value, extra) = match op {
            NET_CONNECT => (self.connect(sock, data), 0),
            NET_WAIT => self.wait(data, out),
            _ => match self.sockets.get(sock as usize).and_then(Option::as_ref) {
                None => (-libc::EBADF as i64, 0),
                Some(fd) => {
                    let fd = fd.as_raw_fd();
                    match op {
                        NET_SEND => {
                            let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
                            let n =
                                unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), flags) };
                            (check(n), 0)
                        }
                        NET_RECV => {
                            let max = (u32_at(data, 0).unwrap_or(0) as usize).min(out.len());
                            let flags = libc::MSG_DONTWAIT;
                            let n = unsafe { libc::recv(fd, out.as_mut_ptr().cast(), max, flags) };
                            (check(n), n.max(0) as usize)
                        }
                        NET_SHUTDOWN => {
                            let how = u32_at(data, 0).unwrap_or(u32::MAX) as i32;
                            (check(unsafe { libc::shutdown(fd, how) } as isize), 0)
                        }
                        NET_CLOSE => {
                            self.sockets[sock as usize] = None;
                            (0, 0)
                        }
                        _ => (-libc::ENOSYS as i64, 0),
                    }
                }
            },
        };
        result.copy_from_slice(&result_value.to_le_bytes());
        8 + extra
    }

    /// A new socket of type `ty`, connected to `addr`. Connecting blocks
    /// (the whole VM waits); after that, the socket doesn't.
    fn connect(&mut self, ty: u32, addr: &[u8]) -> i64 {
        let family = addr
            .get(..2)
            .map_or(0, |f| u16::from_le_bytes(f.try_into().unwrap()));
        let ok = match family as i32 {
            libc::AF_INET => addr.len() >= 16,
            libc::AF_INET6 => addr.len() >= 28,
            _ => false,
        };
        let ty = ty as i32 & 0xf;
        if !ok || !(ty == libc::SOCK_STREAM || ty == libc::SOCK_DGRAM) {
            return -libc::EAFNOSUPPORT as i64;
        }
        let fd = unsafe { libc::socket(family as i32, ty | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return errno();
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let len = addr.len() as libc::socklen_t;
        if unsafe { libc::connect(fd.as_raw_fd(), addr.as_ptr().cast(), len) } < 0 {
            return errno();
        }
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        self.sockets.push(Some(fd));
        self.sockets.len() as i64 - 1
    }

    /// Wait until one of the sockets has an event it awaits, or the timeout
    /// passes; the answer is the time that passed and each one's events.
    fn wait(&self, data: &[u8], out: &mut [u8]) -> (i64, usize) {
        let Some(timeout) = data
            .get(..8)
            .map(|t| u64::from_le_bytes(t.try_into().unwrap()))
        else {
            return (-libc::EINVAL as i64, 0);
        };
        let mut fds: Vec<libc::pollfd> = (data[8..].as_chunks::<8>().0.iter())
            .map(|p| libc::pollfd {
                fd: (self.sockets.get(u32_at(p, 0).unwrap() as usize))
                    .and_then(Option::as_ref)
                    .map_or(-1, |fd| fd.as_raw_fd()),
                events: u32_at(p, 4).unwrap() as i16,
                revents: 0,
            })
            .take(out.len() / 4)
            .collect();
        let ms = match timeout {
            u64::MAX => -1,
            ns => ns.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
        };
        let start = Instant::now();
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if n < 0 {
            return (errno(), 0);
        }
        // Timed out: exactly the timeout passed, as far as the guest knows.
        let passed = match n {
            0 => timeout,
            _ => (start.elapsed().as_nanos() as u64).min(timeout),
        };
        for (o, fd) in out.as_chunks_mut::<4>().0.iter_mut().zip(&fds) {
            o.copy_from_slice(&(fd.revents as u16 as u32).to_le_bytes());
        }
        (passed.min(i64::MAX as u64) as i64, fds.len() * 4)
    }
}
