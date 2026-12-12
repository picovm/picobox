//! A listener's queue holds its backlog and one more, as Linux's: past
//! it, a Unix stream's non-blocking connect is EAGAIN (listening again
//! sets a new backlog), and a blocking connect, Unix or TCP, waits until
//! an accept makes room; a Unix one is refused once the listener closes.
//! Without the bound, a server that never accepts would hold every
//! connection made to it, two pipes each.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicI64, AtomicU64, Ordering::SeqCst};
use guest::errno::{EAGAIN, ECONNREFUSED};
use guest::linux::*;
use guest::net::{AF_INET, AF_UNIX, SOCK_STREAM};
use guest::{println, syscall6};

guest::entry!(main);

/// The address a thread connects to, its family, and what its connect
/// returned (1: not yet).
static ADDR: AtomicU64 = AtomicU64::new(0);
static FAMILY: AtomicU64 = AtomicU64::new(0);
static RETURNED: AtomicI64 = AtomicI64::new(1);
/// A stack for each `waits` call: a thread never woken still runs on its
/// own.
static mut STACKS: [[u64; 2048]; 3] = [[0; 2048]; 3];

const ADDR_LEN: u64 = 16; // a sockaddr_in's, and the sockaddr_un below's

fn socket(family: u32, flags: u32) -> u64 {
    syscall6(__NR_socket, family as u64, (SOCK_STREAM | flags) as u64, 0, 0, 0, 0) as u64
}

fn connect(fd: u64, addr: u64) -> i64 {
    syscall6(__NR_connect, fd, addr, ADDR_LEN, 0, 0, 0)
}

fn listen(fd: u64, backlog: u64) {
    syscall6(__NR_listen, fd, backlog, 0, 0, 0, 0);
}

fn sleep_10ms() {
    let ten_ms = [0u64, 10_000_000];
    syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
}

extern "C" fn connector() {
    let fd = socket(FAMILY.load(SeqCst) as u32, 0);
    RETURNED.store(connect(fd, ADDR.load(SeqCst)), SeqCst);
}

/// Whether a thread's blocking connect to `addr` (of `family`) still
/// waits after 10 ms, and what it returns once `then` has run: 3 s at
/// most (Linux's TCP retries a SYN dropped for a full queue after 1 s),
/// a thread never woken a failure, not a hang.
fn waits(family: u32, addr: u64, stack: usize, then: impl FnOnce()) -> (bool, i64) {
    ADDR.store(addr, SeqCst);
    FAMILY.store(family as u64, SeqCst);
    RETURNED.store(1, SeqCst);
    guest::thread(unsafe { &raw mut STACKS[stack] }, connector);
    sleep_10ms();
    let waited = RETURNED.load(SeqCst) == 1;
    then();
    for _ in 0..300 {
        if RETURNED.load(SeqCst) != 1 {
            break;
        }
        sleep_10ms();
    }
    (waited, RETURNED.load(SeqCst))
}

/// A connect's result, named.
fn named(r: i64) -> &'static str {
    match r {
        0 => "0",
        r if -r == EAGAIN as i64 => "EAGAIN",
        _ => "another",
    }
}

fn accept(fd: u64) {
    syscall6(__NR_accept, fd, 0, 0, 0, 0, 0);
}

fn main() -> u64 {
    let mut unix = [0u8; ADDR_LEN as usize]; // sockaddr_un: the family, then the path
    unix[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    unix[2..15].copy_from_slice(b"data/backlog\0");
    let at = unix.as_ptr() as u64;
    let server = socket(AF_UNIX, 0);
    syscall6(__NR_bind, server, at, ADDR_LEN, 0, 0, 0);

    // Backlog 1: two connections, then EAGAIN; listening again at 3 makes
    // room for two more (O_NONBLOCK: SOCK_NONBLOCK's value).
    listen(server, 1);
    let mut results = [0i64; 7];
    for r in &mut results[..4] {
        *r = connect(socket(AF_UNIX, O_NONBLOCK), at);
    }
    listen(server, 3);
    for r in &mut results[4..] {
        *r = connect(socket(AF_UNIX, O_NONBLOCK), at);
    }
    println!("unix, backlog 1 then 3: {:?}", results.map(named));

    let (waited, returned) = waits(AF_UNIX, at, 0, || accept(server));
    println!("unix, full: a connect waited {waited}, then returned {returned}");
    let (waited, returned) = waits(AF_UNIX, at, 1, || {
        guest::close(server);
    });
    let refused = -returned == ECONNREFUSED as i64;
    println!("unix, full: a connect waited {waited}, refused {refused} once the listener closed");
    syscall6(__NR_unlinkat, AT_FDCWD as u64, c"data/backlog".as_ptr() as u64, 0, 0, 0, 0);

    // TCP at 127.0.0.1, backlog 0: one connection, then a connect waits.
    let mut inet = [0u8; ADDR_LEN as usize];
    inet[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    inet[4..8].copy_from_slice(&[127, 0, 0, 1]);
    let at = inet.as_mut_ptr() as u64;
    let server = socket(AF_INET, 0);
    syscall6(__NR_bind, server, at, ADDR_LEN, 0, 0, 0);
    let mut len = ADDR_LEN as u32;
    syscall6(__NR_getsockname, server, at, &raw mut len as u64, 0, 0, 0);
    listen(server, 0);
    let first = connect(socket(AF_INET, 0), at);
    let (waited, returned) = waits(AF_INET, at, 2, || accept(server));
    println!(
        "tcp, backlog 0: a connect returned {first}, the next waited {waited}, then {returned}"
    );
    0
}
