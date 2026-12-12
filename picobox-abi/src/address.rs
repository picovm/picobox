//! Internet addresses, as sockaddrs.

use core::net::{IpAddr, Ipv4Addr, SocketAddr};

/// A sockaddr's family (its first two bytes), and where an internet one's
/// port (big-endian, the same in both) and address are.
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
const SIN_PORT: usize = 2;
const SIN_ADDR: usize = 4;
const SIN6_ADDR: usize = 8;
const SOCKADDR_IN_SIZE: usize = 16;
pub const SOCKADDR_IN6_SIZE: usize = 28;

/// What a sockaddr_in or sockaddr_in6 says, or None (another family, or
/// shorter than Linux takes: a sockaddr_in6 may leave out its scope id).
pub fn inet_addr(sa: &[u8]) -> Option<SocketAddr> {
    let port = u16::from_be_bytes(*sa.get(SIN_PORT..)?.first_chunk()?);
    let ip = match u16::from_le_bytes(*sa.first_chunk()?) {
        AF_INET if sa.len() >= SOCKADDR_IN_SIZE => {
            IpAddr::from(*sa.get(SIN_ADDR..)?.first_chunk::<4>()?)
        }
        AF_INET6 => IpAddr::from(*sa.get(SIN6_ADDR..)?.first_chunk::<16>()?),
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// The internet address at `data`'s start, as `sockaddr` writes it (the
/// only form a request holds), and the bytes after it.
pub(crate) fn split_sockaddr(data: &[u8]) -> Option<(SocketAddr, &[u8])> {
    let at = inet_addr(data)?;
    let (sa, len) = sockaddr(at);
    Some((at, data.strip_prefix(&sa[..len])?))
}

/// `at` as a sockaddr_in or a sockaddr_in6 (flow and scope 0), in the
/// first bytes of the array, as many as the length (no allocation: a
/// datagram's SEND makes one on each side).
pub fn sockaddr(at: SocketAddr) -> ([u8; SOCKADDR_IN6_SIZE], usize) {
    let mut sa = [0; SOCKADDR_IN6_SIZE];
    sa[SIN_PORT..SIN_ADDR].copy_from_slice(&at.port().to_be_bytes());
    let (family, len) = match at.ip() {
        IpAddr::V4(ip) => {
            sa[SIN_ADDR..][..4].copy_from_slice(&ip.octets());
            (AF_INET, SOCKADDR_IN_SIZE)
        }
        IpAddr::V6(ip) => {
            sa[SIN6_ADDR..][..16].copy_from_slice(&ip.octets());
            (AF_INET6, SOCKADDR_IN6_SIZE)
        }
    };
    sa[..FAMILY_LEN].copy_from_slice(&family.to_le_bytes());
    (sa, len)
}

/// Every sockaddr starts with its family, in this many bytes.
pub const FAMILY_LEN: usize = 2;

/// Whether `addr` is of `family` (AF_*).
pub fn is_family(addr: &[u8], family: u32) -> bool {
    addr.get(..FAMILY_LEN) == Some(&(family as u16).to_le_bytes())
}

/// Whether `at` is the guest's own address: a loopback address, any
/// address, or its address on Docker's network (`GUEST_IP`).
pub fn is_own_addr(at: SocketAddr) -> bool {
    let ip = at.ip().to_canonical();
    ip.is_loopback() || ip.is_unspecified() || ip == GUEST_IP
}

/// The guest's own address beside loopback: a container's on Docker's
/// network, its eth0's.
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(172, 17, 0, 2);
/// Its network's prefix length, Docker's /16, from which eth0's netmask
/// and broadcast address follow.
pub const GUEST_PREFIX: u32 = 16;
