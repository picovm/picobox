//! A route netlink socket, as getifaddrs reads it (Postfix's postmap,
//! gloo): an RTM_GETLINK dump lists loopback first, index 1, with its
//! name, type, and flags; an RTM_GETADDR dump of IPv4 its 127.0.0.1/8,
//! permanent, scope host, labeled; an RTM_GETROUTE dump of IPv4 has a
//! route through loopback's 127.0.0.1; each dump ends in NLMSG_DONE. An
//! RTM_GETLINK of index 1 alone (iproute2's, naming a route's device) is
//! loopback's message, not one of many, and nothing after it. Only
//! loopback is compared: the host's other interfaces are its own. A
//! message too short for its length is dropped, one without NLM_F_REQUEST
//! passed over (nothing to read), and an unknown request is an
//! NLMSG_ERROR of EOPNOTSUPP echoing it. Every message of an answer has
//! the request's sequence number and the socket's own port id (as
//! getsockname names it), whatever port id the request put. A netlink
//! stream is ESOCKTNOSUPPORT, and a 1 MiB message EMSGSIZE.

#![no_std]
#![no_main]

use guest::errno::{EAGAIN, EMSGSIZE, ESOCKTNOSUPPORT};
use guest::linux::*;
use guest::net::{AF_INET, MSG_DONTWAIT, SOCK_RAW, SOCK_STREAM};
use guest::{println, syscall6};

guest::entry!(main);

const AF_NETLINK: u64 = 16;
const NETLINK_ROUTE: u64 = 0;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
const RTA_DST: u16 = 1;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_DUMP: u16 = 0x300;
const IFLA_IFNAME: u16 = 3;
const IFA_ADDRESS: u16 = 1;
const IFA_LABEL: u16 = 3;

/// A message longer than a netlink socket sends.
const BIG_LEN: usize = 1 << 20;
static mut BIG: [u8; BIG_LEN] = [0; BIG_LEN];

/// A request of `ty` with `flags` and a 1-byte rtgenmsg of `family`
/// (padded to 4), as glibc's getifaddrs sends it, whose length field says
/// `len` (20 if right). Its port id is one no socket has: an answer
/// carries the socket's own instead.
fn send(fd: u64, ty: u16, flags: u16, family: u8, len: u32) -> i64 {
    let mut m = [0u8; 20];
    m[..4].copy_from_slice(&len.to_le_bytes());
    m[4..6].copy_from_slice(&ty.to_le_bytes());
    m[6..8].copy_from_slice(&flags.to_le_bytes());
    m[8..12].copy_from_slice(&7u32.to_le_bytes()); // seq
    m[12..16].copy_from_slice(&4242u32.to_le_bytes()); // port id
    m[16] = family;
    syscall6(__NR_sendto, fd, m.as_ptr() as u64, 20, 0, 0, 0)
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// The attribute of `ty` among a message's rtattrs from `at`.
fn attr(m: &[u8], mut at: usize, ty: u16) -> &[u8] {
    while at + 4 <= m.len() {
        let len = u16_at(m, at) as usize;
        if u16_at(m, at + 2) == ty {
            return &m[at + 4..at + len];
        }
        at += len.next_multiple_of(4);
    }
    &[]
}

fn name(b: &[u8]) -> &str {
    core::str::from_utf8(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]).unwrap()
}

/// The socket's port id, as getsockname names it (struct sockaddr_nl's
/// nl_pid).
fn port(fd: u64) -> u32 {
    let mut addr = [0u8; 12];
    let mut len = addr.len() as u32;
    syscall6(__NR_getsockname, fd, addr.as_mut_ptr() as u64, &raw mut len as u64, 0, 0, 0);
    u32_at(&addr, 4)
}

/// Every message of the answer up to NLMSG_DONE, each passed to `each`;
/// then whether each had the request's sequence number and the socket's
/// port id.
fn messages(fd: u64, buf: &mut [u8], mut each: impl FnMut(u16, &[u8])) {
    let port = port(fd);
    let mut stamped = true;
    loop {
        let n = syscall6(__NR_recvfrom, fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0, 0);
        let mut at = 0;
        while at + 16 <= n as usize {
            let (len, ty) = (u32_at(buf, at) as usize, u16_at(buf, at + 4));
            let (seq, pid) = (u32_at(buf, at + 8), u32_at(buf, at + 12));
            stamped &= seq == 7 && pid == port;
            if ty == NLMSG_DONE {
                println!("done, seq {seq}; every message the request's seq, our port: {stamped}");
                return;
            }
            each(ty, &buf[at..at + len]);
            at += len.next_multiple_of(4);
        }
    }
}

fn main() -> u64 {
    let fd = syscall6(__NR_socket, AF_NETLINK, SOCK_RAW as u64, NETLINK_ROUTE, 0, 0, 0) as u64;
    let mut buf = [0u8; 32768];
    send(fd, RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP, 17, 20); // AF_PACKET, as glibc
    let mut first = true;
    messages(fd, &mut buf, |ty, m| {
        // struct ifinfomsg after the header: family, pad, type, index, flags.
        let (index, flags) = (u32_at(m, 20), u32_at(m, 24));
        if first {
            let (new, hardware) = (ty == RTM_NEWLINK, u16_at(m, 18));
            let name = name(attr(m, 32, IFLA_IFNAME));
            println!(
                "first link: new {new}, type {hardware}, index {index}, flags {flags:#x}, {name}"
            );
            first = false;
        }
    });
    send(fd, RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, AF_INET as u8, 20);
    messages(fd, &mut buf, |ty, m| {
        // struct ifaddrmsg: family, prefix length, flags, scope, index.
        if u32_at(m, 20) == 1 {
            let a = attr(m, 24, IFA_ADDRESS);
            let label = name(attr(m, 24, IFA_LABEL));
            println!(
                "lo's address: new {}, family {}, {}.{}.{}.{}/{}, flags {:#x}, scope {}, {label}",
                ty == RTM_NEWADDR,
                m[16],
                a[0],
                a[1],
                a[2],
                a[3],
                m[17],
                m[18],
                m[19]
            );
        }
    });
    send(fd, RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP, AF_INET as u8, 20);
    let mut loopback = false;
    messages(fd, &mut buf, |ty, m| {
        // struct rtmsg (12 bytes), then its attributes.
        loopback |= ty == RTM_NEWROUTE && attr(m, 28, RTA_DST) == [127, 0, 0, 1];
    });
    println!("a route to 127.0.0.1: {loopback}");

    // struct nlmsghdr, then struct ifinfomsg: family, padding, type, index.
    let mut one = [0u8; 32];
    one[..4].copy_from_slice(&32u32.to_le_bytes());
    one[4..6].copy_from_slice(&RTM_GETLINK.to_le_bytes());
    one[6..8].copy_from_slice(&NLM_F_REQUEST.to_le_bytes());
    one[20..24].copy_from_slice(&1u32.to_le_bytes());
    syscall6(__NR_sendto, fd, one.as_ptr() as u64, 32, 0, 0, 0);
    let n = syscall6(__NR_recvfrom, fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0, 0);
    let (len, ty, flags) = (u32_at(&buf, 0) as i64, u16_at(&buf, 4), u16_at(&buf, 6));
    let new = ty == RTM_NEWLINK; // an error has no attributes to walk
    let name = if new { name(attr(&buf[..len as usize], 32, IFLA_IFNAME)) } else { "" };
    let index = u32_at(&buf, 20);
    let mut spare = [0u8; 16];
    let more =
        syscall6(__NR_recvfrom, fd, spare.as_mut_ptr() as u64, 16, MSG_DONTWAIT as u64, 0, 0);
    println!(
        "link 1 alone: whole {}, new {}, flags {flags}, index {index}, {name}, then EAGAIN {}",
        n == len,
        new,
        -more == EAGAIN as i64
    );

    // Too short for its length, and without NLM_F_REQUEST: no answer.
    send(fd, RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP, 0, 64);
    send(fd, RTM_GETLINK, NLM_F_DUMP, 0, 20);
    let b = buf.as_mut_ptr() as u64;
    let none = syscall6(__NR_recvfrom, fd, b, buf.len() as u64, MSG_DONTWAIT as u64, 0, 0);
    println!("bad length, no request: EAGAIN {}", -none == EAGAIN as i64);
    send(fd, 1000, NLM_F_REQUEST | NLM_F_DUMP, 0, 20);
    let n = syscall6(__NR_recvfrom, fd, b, buf.len() as u64, 0, 0, 0);
    let error = u32_at(&buf, 16) as i32;
    println!("unknown: {n} bytes, NLMSG_ERROR {}, error {error}", u16_at(&buf, 4) == NLMSG_ERROR);
    // Past the socket's send buffer (Linux's 208 KiB): EMSGSIZE, not
    // copied (2 GiB once ended the run).
    let big = &raw mut BIG as *mut u8;
    let huge = unsafe { core::slice::from_raw_parts_mut(big, BIG_LEN) };
    huge[..4].copy_from_slice(&(BIG_LEN as u32).to_le_bytes());
    huge[4..6].copy_from_slice(&1000u16.to_le_bytes());
    huge[6..8].copy_from_slice(&NLM_F_REQUEST.to_le_bytes());
    let sent = syscall6(__NR_sendto, fd, big as u64, BIG_LEN as u64, 0, 0, 0);
    println!("an unknown request of {BIG_LEN} bytes: EMSGSIZE {}", -sent == EMSGSIZE as i64);

    let stream = syscall6(__NR_socket, AF_NETLINK, SOCK_STREAM as u64, NETLINK_ROUTE, 0, 0, 0);
    println!("a stream: ESOCKTNOSUPPORT {}", -stream == ESOCKTNOSUPPORT as i64);
    0
}
