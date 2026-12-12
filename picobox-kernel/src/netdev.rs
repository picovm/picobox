//! The guest's network devices, lo and eth0, as programs ask about them:
//! route netlink sockets' answers, which a send puts in the socket's own
//! pipe (socket.rs), a container's, canned in data/; and the device ioctls.

use crate::socket::{GUEST_IP, GUEST_PREFIX};
use crate::{Result, uaccess};
use alloc::vec::Vec;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::ioctl::*;
use linux_raw_sys::net::net_device_flags::*;
use linux_raw_sys::net::*;
use linux_raw_sys::netlink::*;

// ## Route netlink

/// A route netlink socket's dumps, as a container on Docker's network has
/// them (Docker 29, Linux 7.0): lo (127.0.0.1/8, index 1) and
/// eth0 (172.17.0.2/16, index 2), each dump's messages then NLMSG_DONE:
/// RTM_GETLINK's, and RTM_GETADDR's and RTM_GETROUTE's of IPv4 alone (the
/// guest has no IPv6). Made by data/make.sh.
const LINKS: &[u8] = include_bytes!("../data/rtm_getlink.bin");
const ADDRS: &[u8] = include_bytes!("../data/rtm_getaddr.bin");
const ROUTES: &[u8] = include_bytes!("../data/rtm_getroute.bin");

/// struct nlmsghdr's size.
const NLMSG_HDRLEN: usize = 16;
/// struct nlmsghdr's length, type, flags, sequence number, and port id.
const NLMSG_LEN: Range<usize> = 0..4;
const NLMSG_TYPE: Range<usize> = 4..6;
const NLMSG_FLAGS: Range<usize> = 6..8;
const NLMSG_SEQ: Range<usize> = 8..12;
const NLMSG_PORT: Range<usize> = 12..16;
/// NLMSG_DONE's message: a header and an error code, 0.
const DONE_LEN: usize = NLMSG_HDRLEN + 4;

/// A route netlink socket's answer to the request sent (a struct nlmsghdr,
/// then its body): a dump of the interfaces (RTM_GETLINK), or of their
/// IPv4 addresses (RTM_GETADDR) or routes (RTM_GETROUTE; none for IPv6), or
/// one interface by its index (`link`). Any other request gets EOPNOTSUPP,
/// logged as missing. As on Linux, a message whose length is wrong or that
/// lacks NLM_F_REQUEST gets nothing, and each answer carries the request's
/// sequence number and port id 0. glibc sends one message at a time, so
/// those after it are logged and dropped.
pub(crate) fn route(sent: &[u8]) -> Vec<u8> {
    let len = sent.get(NLMSG_LEN).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if len < NLMSG_HDRLEN || len > sent.len() {
        return Vec::new();
    }
    if sent.len() > len.next_multiple_of(4) {
        missing!("netlink messages after a send's first");
    }
    let request = &sent[..len];
    let ty = u16::from_le_bytes(request[NLMSG_TYPE].try_into().unwrap()) as u32;
    let flags = u16::from_le_bytes(request[NLMSG_FLAGS].try_into().unwrap()) as u32;
    if flags & NLM_F_REQUEST == 0 {
        return Vec::new();
    }
    let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
    // rtgenmsg's family (rtmsg's too): IPv6 has no addresses or routes
    // here, so NLMSG_DONE alone.
    let ipv6 = request.get(NLMSG_HDRLEN) == Some(&(AF_INET6 as u8));
    let of_family = |dump: &[u8]| {
        let done = &dump[dump.len() - DONE_LEN..];
        if ipv6 { done.to_vec() } else { dump.to_vec() }
    };
    let mut answer = if dump && ty == RTM_GETLINK as u32 {
        LINKS.to_vec()
    } else if dump && ty == RTM_GETADDR as u32 {
        of_family(ADDRS)
    } else if dump && ty == RTM_GETROUTE as u32 {
        of_family(ROUTES)
    } else if let Some(one) = link(request).filter(|_| !dump && ty == RTM_GETLINK as u32) {
        // A message alone, not a dump's part.
        let mut one = one.to_vec();
        one[NLMSG_FLAGS].fill(0);
        one
    } else {
        missing!("netlink route request {ty}, flags {flags:#x}");
        // struct nlmsghdr (no flags; the sequence and port set below), then
        // struct nlmsgerr: the error and the request echoed.
        let error = (-(EOPNOTSUPP as i32)).to_le_bytes();
        let len = (NLMSG_HDRLEN + error.len() + len) as u32;
        let ty = (NLMSG_ERROR as u16).to_le_bytes();
        [&len.to_le_bytes()[..], &ty, &[0; 10], &error, request].concat()
    };
    let mut at = 0;
    while at < answer.len() {
        let message = &mut answer[at..];
        message[NLMSG_SEQ].copy_from_slice(&request[NLMSG_SEQ]);
        message[NLMSG_PORT].fill(0);
        at += u32::from_le_bytes(message[NLMSG_LEN].try_into().unwrap()) as usize;
    }
    answer
}

/// struct ifinfomsg's index, after its family, padding, and type.
const IFI_INDEX: Range<usize> = NLMSG_HDRLEN + 4..NLMSG_HDRLEN + 8;

/// The interface a request's struct ifinfomsg names by its index, lo's
/// 1 or eth0's 2: its message in the link dump (lo's first, then eth0's,
/// then NLMSG_DONE), or None if there is none.
fn link(request: &[u8]) -> Option<&'static [u8]> {
    let lo_len = u32::from_le_bytes(LINKS[NLMSG_LEN].try_into().unwrap()) as usize;
    let (lo, rest) = LINKS.split_at(lo_len);
    let eth0 = &rest[..rest.len() - DONE_LEN];
    match request.get(IFI_INDEX)? {
        [1, 0, 0, 0] => Some(lo),
        [2, 0, 0, 0] => Some(eth0),
        _ => None,
    }
}

// ## Devices' ioctls
//
// A socket's ioctls of network devices (<linux/sockios.h>), those the
// JDK's NetworkInterface asks (Gradle stops without them): canned, for
// the netlink dumps' two interfaces.

/// struct ifreq: a name of IFNAMSIZ bytes (NUL-terminated), then a union
/// of 24 (an address, the flags, the index; struct ifmap the largest), not
/// linux-raw-sys's, whose struct sockaddr is a sockaddr_storage.
const IFR_NAME_SIZE: usize = IFNAMSIZ as usize;
const IFREQ_SIZE: usize = IFR_NAME_SIZE + 24;

const DEVICE_NAMES: [&[u8]; 2] = [b"lo", b"eth0"];
/// Their SIOCGIFFLAGS: lo up, loopback, running; eth0 up, broadcast,
/// running, multicast.
const LO_FLAGS: u16 = (IFF_UP as u16) | (IFF_LOOPBACK as u16) | (IFF_RUNNING as u16);
const ETH0_FLAGS: u16 =
    (IFF_UP as u16) | (IFF_BROADCAST as u16) | (IFF_RUNNING as u16) | (IFF_MULTICAST as u16);
/// eth0's netmask and broadcast address, of GUEST_IP and GUEST_PREFIX.
const GUEST_MASK: u32 = !0 << (32 - GUEST_PREFIX);
const GUEST_BROADCAST: u32 = GUEST_IP.to_bits() | !GUEST_MASK;

/// SIOCGIFCONF's list: lo's and eth0's struct ifreq, each its name and
/// its IPv4 address.
const IFREQS: [[u8; IFREQ_SIZE]; 2] =
    [ifreq(DEVICE_NAMES[0], [127, 0, 0, 1]), ifreq(DEVICE_NAMES[1], GUEST_IP.octets())];

/// A socket's device ioctl, `req` (with the socket type byte, 0x89): the
/// list (SIOCGIFCONF), or the answer for the interface a struct ifreq
/// names (ENODEV if none), written at the ifreq's union, with the ifreq
/// written back, as Linux writes it.
pub fn device_ioctl(req: u32, arg: u64) -> Result<u64> {
    // lo's, then eth0's: netlink's flags (except IFF_LOWER_UP, which is past
    // ifr_flags' short), the index, the netmask, and the broadcast address
    // (lo's 0.0.0.0, as Linux answers).
    let answers: [&[u8]; 2] = match req {
        SIOCGIFCONF => return ifconf(arg),
        SIOCGIFFLAGS => [&LO_FLAGS.to_le_bytes(), &ETH0_FLAGS.to_le_bytes()],
        SIOCGIFINDEX => [&1i32.to_le_bytes(), &2i32.to_le_bytes()],
        SIOCGIFNETMASK => [&sockaddr_in([255, 0, 0, 0]), &sockaddr_in(GUEST_MASK.to_be_bytes())],
        SIOCGIFBRDADDR => [&sockaddr_in([0, 0, 0, 0]), &sockaddr_in(GUEST_BROADCAST.to_be_bytes())],
        _ => return Err(missing!(ENOTTY, "ioctl {req:#x} on a socket")),
    };
    let mut ifreq = uaccess::read_struct::<[u8; IFREQ_SIZE]>(arg)?;
    ifreq[IFR_NAME_SIZE - 1] = 0; // as Linux ends the name
    let name = ifreq.split(|&b| b == 0).next().unwrap();
    let at = DEVICE_NAMES.iter().position(|&n| n == name).ok_or(ENODEV)?;
    ifreq[IFR_NAME_SIZE..][..answers[at].len()].copy_from_slice(answers[at]);
    uaccess::write_struct(arg, &ifreq)?;
    Ok(0)
}

/// SIOCGIFCONF: write as many of IFREQS as fit whole in the struct
/// ifconf's buffer, and set its length to the bytes written; with no buffer
/// (NULL), set it to the bytes all would take.
fn ifconf(arg: u64) -> Result<u64> {
    // struct ifconf: an int, the buffer's length, then (at 8) its address.
    let [len, buf] = uaccess::read_struct::<[u64; 2]>(arg)?;
    let room = (len as u32 as i32).max(0) as usize; // negative: none
    let listed = if buf == 0 { IFREQS.len() } else { IFREQS.len().min(room / IFREQ_SIZE) };
    if buf != 0 {
        uaccess::write_struct(buf, IFREQS[..listed].as_flattened())?;
    }
    uaccess::write_struct(arg, &((listed * IFREQ_SIZE) as i32))?;
    Ok(0)
}

/// A struct sockaddr_in of `addr`, port 0.
const fn sockaddr_in(addr: [u8; 4]) -> [u8; 16] {
    let [a, b, c, d] = addr;
    [AF_INET as u8, 0, 0, 0, a, b, c, d, 0, 0, 0, 0, 0, 0, 0, 0]
}

/// A struct ifreq of `name` and the sockaddr_in of `addr`.
const fn ifreq(name: &[u8], addr: [u8; 4]) -> [u8; IFREQ_SIZE] {
    let mut ifreq = [0; IFREQ_SIZE];
    let (name_bytes, union) = ifreq.split_at_mut(IFR_NAME_SIZE);
    name_bytes.split_at_mut(name.len()).0.copy_from_slice(name);
    union.split_at_mut(16).0.copy_from_slice(&sockaddr_in(addr));
    ifreq
}
