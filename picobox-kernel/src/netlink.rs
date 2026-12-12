//! Route netlink sockets' answers, which a send puts in the socket's own
//! pipe (socket.rs): a container's, canned in data/.

use alloc::vec::Vec;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::net::*;
use linux_raw_sys::netlink::*;

/// A route netlink socket's dumps, as a container on Docker's network has
/// them (Docker 29, Linux 7.0,): lo (127.0.0.1/8, index 1) and
/// eth0 (172.17.0.2/16, index 2), each dump's messages then NLMSG_DONE:
/// RTM_GETLINK's, and RTM_GETADDR's and RTM_GETROUTE's of IPv4 alone (the
/// guest has no IPv6). Made by data/make.sh.
const LINKS: &[u8] = include_bytes!("../data/rtm_getlink.bin");
/// The dump's two links, lo's and eth0's, each alone: NLM_F_MULTI cleared,
/// as `link` answers. Made by data/make.sh, from the dump.
const LINK_1: &[u8] = include_bytes!("../data/rtm_getlink_1.bin");
const LINK_2: &[u8] = include_bytes!("../data/rtm_getlink_2.bin");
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
/// one interface by its index (`link`). Any other request gets an error,
/// EOPNOTSUPP, logged as missing. As on Linux, a message whose length is
/// wrong or that lacks NLM_F_REQUEST gets nothing, and each message
/// carries the request's sequence number and the socket's own port id, 0,
/// whatever port id the request put. glibc sends one message at a time, so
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
        one.to_vec()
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
/// 1 or eth0's 2: its message, or None if there is none.
fn link(request: &[u8]) -> Option<&'static [u8]> {
    match request.get(IFI_INDEX)? {
        [1, 0, 0, 0] => Some(LINK_1),
        [2, 0, 0, 0] => Some(LINK_2),
        _ => None,
    }
}
