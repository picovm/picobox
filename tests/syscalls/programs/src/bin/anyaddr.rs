//! A connect to any address (0.0.0.0, ::) reaches loopback, as Linux's:
//! with a listener on any address, the client's peer, its own name, and
//! the address accept gives are all 127.0.0.1, or ::1 (Redis's protected
//! mode lets only loopback in).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::net::{AF_INET, AF_INET6, SOCK_STREAM};
use guest::{println, syscall3};

guest::entry!(main);

/// Where a sockaddr_in's address is, and a sockaddr_in6's (after its
/// family, port, and flow): either's port is at 2, big-endian.
const IP4: core::ops::Range<usize> = 4..8;
const IP6: core::ops::Range<usize> = 8..24;
const SOCKADDR_IN6: u32 = 28;

/// `family`'s any address, at `port`.
fn any(family: u32, port: [u8; 2]) -> [u8; 28] {
    let mut addr = [0u8; 28];
    addr[..2].copy_from_slice(&(family as u16).to_le_bytes());
    addr[2..4].copy_from_slice(&port);
    addr
}

/// The address `call` (getsockname, getpeername, or accept) writes.
fn name(call: u32, fd: u64) -> [u8; 28] {
    let (mut addr, mut len) = ([0u8; 28], SOCKADDR_IN6);
    syscall3(call, fd, addr.as_mut_ptr() as u64, &raw mut len as u64);
    addr
}

fn main() -> u64 {
    for (family, ip) in [(AF_INET, IP4), (AF_INET6, IP6)] {
        let socket = || syscall3(__NR_socket, family as u64, SOCK_STREAM as u64, 0) as u64;
        let listener = socket();
        let at = any(family, [0, 0]);
        syscall3(__NR_bind, listener, at.as_ptr() as u64, SOCKADDR_IN6 as u64);
        syscall3(__NR_listen, listener, 1, 0);
        let bound = name(__NR_getsockname, listener);
        let to = any(family, [bound[2], bound[3]]);
        let client = socket();
        let connect = syscall3(__NR_connect, client, to.as_ptr() as u64, SOCKADDR_IN6 as u64);
        println!("family {family}: connect to any address: {connect}");
        println!("the client's peer: {:?}", &name(__NR_getpeername, client)[ip.clone()]);
        println!("the client's own name: {:?}", &name(__NR_getsockname, client)[ip.clone()]);
        println!("accept's address: {:?}", &name(__NR_accept, listener)[ip]);
    }
    0
}
