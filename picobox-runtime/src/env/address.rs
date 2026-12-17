//! Environments' addresses on the host, each held by a socket of its
//! own, where their guests' listeners are (`Net::listen_at`).

use picobox_vmm::live::Net;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::process;

/// Where the addresses environments are given start: past 127.0.0.0/24
/// and the tests' (127.0.9.9).
const FIRST_FREE: Ipv4Addr = Ipv4Addr::new(127, 0, 81, 1);

/// The port of an address's that holds it (a guest's listeners are TCP).
const HOLDING_PORT: u16 = 65535;

/// Past the addresses environments are given, so a socket on the host
/// holding port 65535 at every address fails a start soon.
const PAST_FREE: Ipv4Addr = Ipv4Addr::new(127, 1, 0, 0);

/// A free address from `FIRST_FREE` to `PAST_FREE` (in 127/8, not in
/// 127.0.0.0/24: the host's services, a guest's gateway, and
/// systemd-resolved's 127.0.0.53), held for one environment by a UDP socket
/// bound at its `HOLDING_PORT` until the environment's process ends: the
/// first that no live environment holds, tried from one this process's pid
/// picks and around. Pids grow, so that
/// one is after the last taken, and a start or a copy tries about one bind,
/// not one for each environment listening.
pub(super) fn free_address() -> io::Result<(Ipv4Addr, UdpSocket)> {
    let (first, past) = (u32::from(FIRST_FREE), u32::from(PAST_FREE));
    let start = process::id() % (past - first);
    for n in (start..past - first).chain(0..start) {
        let address = Ipv4Addr::from(first + n);
        match UdpSocket::bind((address, HOLDING_PORT)) {
            Ok(held) => return Ok((address, held)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {} // another's
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(format!("no free address from {FIRST_FREE} to {PAST_FREE}")))
}

/// What an environment keeps of its listeners' place on the host.
#[derive(Default)]
pub enum Held {
    /// No address (`--no-publish`, or a copy that found none free): its
    /// servers are its own.
    #[default]
    Nothing,
    /// The socket holding its address, `Net::listen_at`, for it alone
    /// (`free_address`). Whether it has an address is `listen_at`'s to
    /// say: a test's VM has one with nothing holding it.
    Address(UdpSocket),
    /// No address yet: a snapshot's, or a copy's until it has one of its
    /// own, where it listens again on each of these channels at its port,
    /// as its original did (`listen_again`).
    Pending(Vec<(u32, u16)>),
}

impl Held {
    /// `address`, held by `socket`, where `net`'s listeners are: the one
    /// place an environment's address and what holds it are set.
    pub(super) fn at(net: &mut Net, (address, socket): (Ipv4Addr, UdpSocket)) -> Held {
        net.listen_at = Some(address);
        Held::Address(socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A free address is tried from the one the pid picks, not from
    /// `FIRST_FREE`: it is that one or soon after (others' taken).
    #[test]
    fn a_free_address_is_tried_from_the_pids() {
        let (first, past) = (u32::from(FIRST_FREE), u32::from(PAST_FREE));
        let picked = process::id() % (past - first);
        let (address, _held) = free_address().unwrap();
        let after = (u32::from(address) - first + (past - first) - picked) % (past - first);
        assert!(after < 64, "{address}: {after} past the pid's");
    }
}
