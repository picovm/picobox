//! More host channels than one WAIT carries (8,189, STDIN's place among
//! them: a reader of stdin awaits it in the same WAIT): a reader of stdin,
//! which nothing comes to, blocks first; then nine processes, one after
//! another, each connect 1,000 datagram sockets (a host socket each in the
//! VM, dialed at connect). The 8,189th connect and those after it are
//! EADDRNOTAVAIL; then all nine block in one poll of theirs, with a
//! timeout, at the same time, each ending at its timeout, finding nothing:
//! it asks for no events, so a stray datagram (another test's, to a port
//! one of these took) doesn't count. Once they have exited, a connect
//! works again.

#![no_std]
#![no_main]

use guest::errno::EADDRNOTAVAIL;
use guest::linux::*;
use guest::net::{AF_INET, SOCK_DGRAM};
use guest::{println, syscall3, syscall4};

guest::entry!(main);

const PROCESSES: usize = 9;
const SOCKETS: usize = 1000;

fn main() -> u64 {
    let (go, go_tx) = guest::pipe(0);
    let (dialed, dialed_tx) = guest::pipe(0);
    // 192.0.2.1 (an address for documentation), port 9: a connect sends nothing.
    let mut to = [0u8; 16];
    to[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    to[2..4].copy_from_slice(&9u16.to_be_bytes());
    to[4..8].copy_from_slice(&[192, 0, 2, 1]);
    let connect = || {
        let s = syscall3(__NR_socket, AF_INET as u64, SOCK_DGRAM as u64, 0) as u64;
        (s, syscall3(__NR_connect, s, to.as_ptr() as u64, to.len() as u64))
    };
    let reader = guest::fork();
    if reader == 0 {
        guest::read(0, &mut [0]);
        guest::exit(1);
    }
    for i in 0..PROCESSES {
        if guest::fork() == 0 {
            let mut fds = [0u64; SOCKETS];
            let mut refused = 0;
            for p in &mut fds {
                let (s, r) = connect();
                refused += (r == -(EADDRNOTAVAIL as i64)) as usize;
                *p = s; // a struct pollfd, its events none
            }
            println!("process {i}: {refused} connects EADDRNOTAVAIL");
            guest::write(dialed_tx, &[0]);
            guest::read(go, &mut [0]);
            let n = syscall4(__NR_poll, fds.as_mut_ptr() as u64, SOCKETS as u64, 100, 0);
            guest::exit(n as u64);
        }
        guest::read(dialed, &mut [0]);
    }
    guest::write(go_tx, &[0; PROCESSES]);
    let found: [u32; PROCESSES] = core::array::from_fn(|_| guest::wait(-1) >> 8);
    println!("{PROCESSES} polls of {SOCKETS} sockets each at once found {found:?}");
    println!("then a connect: {}", connect().1);
    syscall3(__NR_kill, reader as u64, SIGKILL as u64, 0);
    println!("the reader killed: {:#x}", guest::wait(reader));
    0
}
