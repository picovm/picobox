//! Internet addresses, as sockaddrs.

use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, SocketAddr};

/// A sockaddr's family (its first two bytes), and where an internet one's
/// port (big-endian, the same in both) and address are.
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
const SIN_PORT: usize = 2;
const SIN_ADDR: usize = 4;
const SIN6_ADDR: usize = 8;
const SOCKADDR_IN_SIZE: usize = 16;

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

/// `sa` as `sockaddr` writes it, or None: the only addresses a request holds.
pub(crate) fn inet_addr_exactly(sa: &[u8]) -> Option<SocketAddr> {
    inet_addr(sa).filter(|at| sockaddr(*at) == sa)
}

/// `at` as a sockaddr_in or a sockaddr_in6 (flow and scope 0).
pub fn sockaddr(at: SocketAddr) -> Vec<u8> {
    let head = |family: u16| [family.to_le_bytes(), at.port().to_be_bytes()].concat();
    match at.ip() {
        IpAddr::V4(ip) => [&head(AF_INET)[..], &ip.octets(), &[0; 8]].concat(),
        IpAddr::V6(ip) => [&head(AF_INET6)[..], &[0; 4], &ip.octets(), &[0; 4]].concat(),
    }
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
