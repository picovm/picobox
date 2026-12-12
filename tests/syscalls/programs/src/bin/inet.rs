//! Internet sockets as Linux checks what programs give them: a sockaddr
//! longer than a struct sockaddr_storage (128 bytes) is EINVAL at bind,
//! connect, and sendto, before anything else is looked at, where sendmsg
//! cuts it to 128.

#![no_std]
#![no_main]

use guest::errno::EINVAL;
use guest::linux::*;
use guest::net::{AF_INET, SOCK_STREAM};
use guest::{println, syscall6};

guest::entry!(main);

fn sys(nr: u32, a: u64, b: u64, c: u64, d: u64) -> i64 {
    syscall6(nr, a, b, c, d, 0, 0)
}

/// A struct sockaddr_storage's size: the longest address Linux takes.
const STORAGE: u64 = 128;

fn main() -> u64 {
    let inet = || sys(__NR_socket, AF_INET as u64, SOCK_STREAM as u64, 0, 0) as u64;
    // 127.0.0.1, port 0, then room past a sockaddr_storage.
    let mut at = [0u8; 2 * STORAGE as usize];
    at[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    at[4..8].copy_from_slice(&[127, 0, 0, 1]);
    let addr = at.as_mut_ptr() as u64;
    let einval = |r: i64| -r == EINVAL as i64;

    let (server, client) = (inet(), inet());
    let long = sys(__NR_bind, server, addr, STORAGE + 1, 0);
    let longest = sys(__NR_bind, server, addr, STORAGE, 0);
    println!("bind: {} bytes EINVAL {}; {STORAGE} bytes {longest}", STORAGE + 1, einval(long));
    sys(__NR_listen, server, 8, 0, 0);
    let mut len = 16u32;
    sys(__NR_getsockname, server, addr, &raw mut len as u64, 0);
    let long = sys(__NR_connect, client, addr, STORAGE + 1, 0);
    let fits = sys(__NR_connect, client, addr, 16, 0);
    println!("connect: {} bytes EINVAL {}; 16 bytes {fits}", STORAGE + 1, einval(long));

    // Connected, a stream ignores a send's address, but not its length;
    // sendmsg's is cut to 128 instead.
    let x = b"x".as_ptr() as u64;
    let long = syscall6(__NR_sendto, client, x, 1, 0, addr, STORAGE + 1);
    let iov = [x, 1];
    let msg = [addr, STORAGE + 1, iov.as_ptr() as u64, 1, 0, 0, 0];
    let cut = sys(__NR_sendmsg, client, msg.as_ptr() as u64, 0, 0);
    println!("sendto: {} bytes EINVAL {}; sendmsg's sent {cut}", STORAGE + 1, einval(long));
    0
}
