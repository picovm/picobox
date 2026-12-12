//! A receive with MSG_TRUNC says a datagram's whole length, however
//! little the buffer holds, as iproute2's `ip` sizes its buffer: a
//! recvmsg of MSG_PEEK|MSG_TRUNC into no buffer, then the read. On a route
//! netlink socket (its dump's first message, the same length as the read
//! after it), a Unix seqpacket socketpair, and a Unix datagram socket bound
//! to a path; a read without MSG_TRUNC says what it copied, and a read
//! with it takes the datagram, the rest dropped; recvmsg's msg_flags say
//! MSG_TRUNC for a datagram cut short.

#![no_std]
#![no_main]

use guest::errno::EAGAIN;
use guest::linux::*;
use guest::net::{
    AF_UNIX, MSG_DONTWAIT, MSG_PEEK, MSG_TRUNC, SOCK_DGRAM, SOCK_RAW, SOCK_SEQPACKET,
};
use guest::{println, syscall3, syscall6};

guest::entry!(main);

const AF_NETLINK: u64 = 16;
const RTM_GETLINK: u16 = 18;
const NLM_F_REQUEST_DUMP: u16 = 0x301;

/// A recvmsg of one iovec, `buf` (empty: no buffer), with `flags`.
fn recvmsg(fd: u64, buf: &mut [u8], flags: u32) -> i64 {
    recvmsg_flags(fd, buf, flags).0
}

/// recvmsg's result, and its msghdr's msg_flags.
fn recvmsg_flags(fd: u64, buf: &mut [u8], flags: u32) -> (i64, u64) {
    let mut iov = [buf.as_mut_ptr() as u64, buf.len() as u64];
    if buf.is_empty() {
        iov[0] = 0;
    }
    // struct msghdr: name and its length, the iovecs and their count,
    // control and its length, flags.
    let mut msg = [0, 0, iov.as_ptr() as u64, 1, 0, 0, 0u64];
    let n = syscall3(__NR_recvmsg, fd, msg.as_mut_ptr() as u64, flags as u64);
    (n, msg[6])
}

fn recv(fd: u64, buf: &mut [u8], flags: u32) -> i64 {
    syscall6(__NR_recvfrom, fd, buf.as_mut_ptr() as u64, buf.len() as u64, flags as u64, 0, 0)
}

/// A datagram of 100 bytes sent on `tx` (to `to`, if given), read on `rx`
/// each way.
fn datagram(what: &str, tx: u64, rx: u64, to: &[u8]) {
    let send = || {
        let data = [7u8; 100];
        let (addr, len) = (to.as_ptr() as u64, to.len() as u64);
        syscall6(__NR_sendto, tx, data.as_ptr() as u64, 100, 0, addr, len)
    };
    let mut small = [0u8; 10];
    send();
    let peeked = recvmsg(rx, &mut [], MSG_PEEK | MSG_TRUNC);
    let cut = recv(rx, &mut small, MSG_TRUNC);
    let none = recv(rx, &mut small, MSG_DONTWAIT);
    println!("{what}: peek {peeked}, read {cut}, then EAGAIN {}", -none == EAGAIN as i64);
    send();
    let plain = recv(rx, &mut small, 0);
    println!("{what}: without MSG_TRUNC {plain}");
    // recvmsg says a datagram was cut short in msg_flags, and not one
    // that fit.
    send();
    let (cut, flags) = recvmsg_flags(rx, &mut small, 0);
    send();
    let (whole, fit) = recvmsg_flags(rx, &mut [0u8; 200], 0);
    let truncated = |flags: u64| flags as u32 & MSG_TRUNC != 0;
    println!("{what}: recvmsg {cut}, MSG_TRUNC {}; {whole}, {}", truncated(flags), truncated(fit));
}

fn main() -> u64 {
    let nl = syscall3(__NR_socket, AF_NETLINK, SOCK_RAW as u64, 0) as u64;
    let mut m = [0u8; 20];
    m[..4].copy_from_slice(&20u32.to_le_bytes());
    m[4..6].copy_from_slice(&RTM_GETLINK.to_le_bytes());
    m[6..8].copy_from_slice(&NLM_F_REQUEST_DUMP.to_le_bytes());
    m[16] = 17; // AF_PACKET, as glibc asks
    syscall6(__NR_sendto, nl, m.as_ptr() as u64, 20, 0, 0, 0);
    let mut buf = [0u8; 65536];
    let peeked = recvmsg(nl, &mut [], MSG_PEEK | MSG_TRUNC);
    let read = recvmsg(nl, &mut buf, 0);
    println!("netlink: peek says the read's length: {}", peeked > 0 && peeked == read);

    let mut pair = [0i32; 2];
    let fds = pair.as_mut_ptr() as u64;
    syscall6(__NR_socketpair, AF_UNIX as u64, SOCK_SEQPACKET as u64, 0, fds, 0, 0);
    datagram("seqpacket", pair[0] as u64, pair[1] as u64, &[]);

    let mut addr = [0u8; 110];
    addr[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    addr[2..17].copy_from_slice(b"data/trunc.sock");
    let to = &addr[..2 + 15 + 1];
    let dgram = syscall3(__NR_socket, AF_UNIX as u64, SOCK_DGRAM as u64, 0) as u64;
    syscall3(__NR_bind, dgram, to.as_ptr() as u64, to.len() as u64);
    let sender = syscall3(__NR_socket, AF_UNIX as u64, SOCK_DGRAM as u64, 0) as u64;
    datagram("datagram", sender, dgram, to);
    syscall3(__NR_unlinkat, AT_FDCWD as u64, c"data/trunc.sock".as_ptr() as u64, 0);
    0
}
