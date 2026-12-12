//! More host channels awaited at once than one WAIT has room for: nine
//! processes, each with 1,000 datagram sockets (a host socket each in the
//! VM, dialed at connect), all blocked in one poll of theirs, with a
//! timeout, at the same time. Each poll ends at its timeout, finding
//! nothing: it asks for no events, so a stray datagram (another test's,
//! to a port one of these took) doesn't count.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::net::{AF_INET, SOCK_DGRAM};
use guest::{println, syscall3, syscall4};

guest::entry!(main);

const PROCESSES: usize = 9;
const SOCKETS: usize = 1000;

fn main() -> u64 {
    let (go, go_tx) = guest::pipe(0);
    // 192.0.2.1 (an address for documentation), port 9: a connect sends nothing.
    let mut to = [0u8; 16];
    to[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    to[2..4].copy_from_slice(&9u16.to_be_bytes());
    to[4..8].copy_from_slice(&[192, 0, 2, 1]);
    for _ in 0..PROCESSES {
        if guest::fork() == 0 {
            let mut fds = [0u64; SOCKETS];
            for p in &mut fds {
                let s = syscall3(__NR_socket, AF_INET as u64, SOCK_DGRAM as u64, 0) as u64;
                syscall3(__NR_connect, s, to.as_ptr() as u64, to.len() as u64);
                *p = s; // a struct pollfd, its events none
            }
            guest::read(go, &mut [0]);
            let n = syscall4(__NR_poll, fds.as_mut_ptr() as u64, SOCKETS as u64, 100, 0);
            guest::exit(n as u64);
        }
    }
    guest::write(go_tx, &[0; PROCESSES]);
    let found: [u32; PROCESSES] = core::array::from_fn(|_| guest::wait(-1) >> 8);
    println!("{PROCESSES} polls of {SOCKETS} sockets each at once found {found:?}");
    0
}
