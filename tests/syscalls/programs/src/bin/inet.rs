//! Internet sockets as Linux checks what programs give them: a sockaddr
//! longer than a struct sockaddr_storage (128 bytes) is EINVAL at bind,
//! connect, and sendto, before anything else is looked at, where sendmsg
//! cuts it to 128; a bound socket's name is its family's sockaddr,
//! however long the one bind was given, and an accepted one's is its
//! listener's; an accepted one's close leaves its listener's port bound,
//! a bound one's frees its own; a TCP listener's port is UDP's to bind
//! too; accept4's flags other than SOCK_NONBLOCK and SOCK_CLOEXEC are
//! EINVAL. A stream never connected is hung
//! up and writable to poll, select, and epoll, and its receive is
//! ENOTCONN, blocking or not,
//! its send EPIPE; so is a Unix stream's poll. poll and epoll report a
//! hangup or an error unasked (but a one-shot entry once), select as
//! readable. A host stream dissolved (connect to AF_UNSPEC) is hung up
//! (the first argument is a host server's port, the third where the host
//! is: an address of its own not loopback, in the VM 127.0.0.1 being
//! the guest's own); one given a bad
//! sockaddr is EFAULT and kept. A connection has no IP options to read.
//! A UDP socket's sendto to a Unix socket's path is EAFNOSUPPORT on IPv4
//! and EINVAL on IPv6, to AF_UNSPEC sends to the address on IPv4 (to the
//! peer on IPv6), and to an address cut short is EINVAL (in the VM the
//! kernel's answers: no call to the VMM can name a non-internet address).
//! A non-blocking connect
//! the host refuses (the second, a port closed) polls writable, with an
//! error and a hangup (Rust std's connect_timeout looks for either), and
//! SO_ERROR says so once (then hung up and writable alone); one it takes
//! has its peer once it polls writable, no SO_ERROR asked; select waits
//! for one still connecting, after a pipe's fd earlier in its walk.

#![no_std]
#![no_main]

use guest::errno::{EADDRINUSE, ECONNREFUSED, EFAULT, EINPROGRESS, EINVAL, ENOTCONN, EPIPE};
use guest::linux::*;
use guest::net::{
    AF_INET, AF_INET6, AF_UNIX, IP_OPTIONS, IPPROTO_IP, MSG_DONTWAIT, MSG_NOSIGNAL, SO_ERROR,
    SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET,
};
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

/// poll of `fd` for `events` alone, at once: its revents.
fn poll(fd: u64, events: u32) -> u64 {
    let mut p = [fd as u32 as u64 | (events as u64) << 32];
    syscall4(__NR_poll, p.as_mut_ptr() as u64, 1, 0, 0);
    p[0] >> 48
}

/// A struct sockaddr_storage's size: the longest address Linux takes.
const STORAGE: u64 = 128;

fn main() -> u64 {
    let inet = || syscall4(__NR_socket, AF_INET as u64, SOCK_STREAM as u64, 0, 0) as u64;
    // 127.0.0.1, port 0, then room past a sockaddr_storage.
    let mut at = [0u8; 2 * STORAGE as usize];
    at[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    at[4..8].copy_from_slice(&[127, 0, 0, 1]);
    let addr = at.as_mut_ptr() as u64;
    let einval = |r: i64| -r == EINVAL as i64;

    let (server, client) = (inet(), inet());
    let long = syscall4(__NR_bind, server, addr, STORAGE + 1, 0);
    let longest = syscall4(__NR_bind, server, addr, STORAGE, 0);
    println!("bind: {} bytes EINVAL {}; {STORAGE} bytes {longest}", STORAGE + 1, einval(long));
    syscall4(__NR_listen, server, 8, 0, 0);
    // Its name is a sockaddr_in's 16 bytes, not the 128 bind was given.
    let mut len = 16u32;
    syscall4(__NR_getsockname, server, addr, &raw mut len as u64, 0);
    println!("getsockname: {len} bytes");
    let long = syscall4(__NR_connect, client, addr, STORAGE + 1, 0);
    let fits = syscall4(__NR_connect, client, addr, 16, 0);
    println!("connect: {} bytes EINVAL {}; 16 bytes {fits}", STORAGE + 1, einval(long));
    // accept4's flags are SOCK_NONBLOCK and SOCK_CLOEXEC; any other is
    // EINVAL, before the queue is looked at (stress-ng's sock passes ~0).
    let ty = (SOCK_STREAM | O_NONBLOCK) as u64;
    let idle = syscall4(__NR_socket, AF_INET as u64, ty, 0, 0) as u64;
    syscall4(__NR_listen, idle, 1, 0, 0);
    println!("accept4 with flags ~0: EINVAL {}", einval(syscall4(__NR_accept4, idle, 0, 0, !0)));
    let accepted = syscall4(__NR_accept4, server, 0, 0, 0) as u64;
    let mut name = [0u8; 16];
    let mut len = name.len() as u32;
    syscall4(__NR_getsockname, accepted, name.as_mut_ptr() as u64, &raw mut len as u64, 0);
    println!("accepted: named as its listener {}", name == at[..16]);
    // A connection carries no IP options: none to read (sshd refuses any).
    let mut opts = [0u8; 40];
    let mut len = opts.len() as u32;
    let level = IPPROTO_IP as u64;
    let (val, lenp) = (opts.as_mut_ptr() as u64, &raw mut len as u64);
    let got = syscall6(__NR_getsockopt, client, level, IP_OPTIONS as u64, val, lenp, 0);
    println!("IP_OPTIONS: {got}, {len} bytes");

    // Connected, a stream ignores a send's address, but not its length;
    // sendmsg's is cut to 128 instead.
    let x = b"x".as_ptr() as u64;
    let long = syscall6(__NR_sendto, client, x, 1, 0, addr, STORAGE + 1);
    let iov = [x, 1];
    let msg = [addr, STORAGE + 1, iov.as_ptr() as u64, 1, 0, 0, 0];
    let cut = syscall4(__NR_sendmsg, client, msg.as_ptr() as u64, 0, 0);
    println!("sendto: {} bytes EINVAL {}; sendmsg's sent {cut}", STORAGE + 1, einval(long));

    // Closing the accepted one leaves its listener's port bound: another
    // connect reaches it, and another bind finds the port in use.
    syscall3(__NR_close, accepted, 0, 0);
    let again = syscall4(__NR_connect, inet(), addr, 16, 0);
    let rebind = syscall4(__NR_bind, inet(), addr, 16, 0);
    println!("after the accepted one's close: connect {again}, bind {rebind}");
    // A socket bound to a port of its own frees it as it closes.
    let mut own = [0u8; 16];
    own[..8].copy_from_slice(&at[..8]);
    own[2..4].fill(0); // port 0: a free one
    let own_addr = own.as_mut_ptr() as u64;
    let mut len = own.len() as u32;
    let first = inet();
    syscall4(__NR_bind, first, own_addr, 16, 0);
    syscall4(__NR_getsockname, first, own_addr, &raw mut len as u64, 0);
    syscall3(__NR_close, first, 0, 0);
    let again = syscall4(__NR_bind, inet(), own_addr, 16, 0);
    println!("its port bound again after its close: {again}");
    // A TCP listener's port is free for UDP, as each protocol has its
    // ports (a resolver's UDP socket beside a server's), but not for more
    // UDP until that one closes. Natively the host's other sockets may
    // hold the port TCP picked for UDP: up to 10 tries, each a new port.
    let udp = || syscall4(__NR_socket, AF_INET as u64, SOCK_DGRAM as u64, 0, 0) as u64;
    let (mut first, mut udp_bound) = (0, 0);
    for _ in 0..10 {
        own[2..4].fill(0);
        let mut len = own.len() as u32;
        let tcp = inet();
        syscall4(__NR_bind, tcp, own_addr, 16, 0);
        syscall4(__NR_listen, tcp, 8, 0, 0);
        syscall4(__NR_getsockname, tcp, own_addr, &raw mut len as u64, 0);
        first = udp();
        udp_bound = syscall4(__NR_bind, first, own_addr, 16, 0);
        if udp_bound == 0 {
            break;
        }
    }
    let udp_again = syscall4(__NR_bind, udp(), own_addr, 16, 0);
    syscall3(__NR_close, first, 0, 0);
    let after_close = syscall4(__NR_bind, udp(), own_addr, 16, 0);
    println!(
        "a TCP port: UDP binds {udp_bound}, again EADDRINUSE {}, after its close {after_close}",
        -udp_again == EADDRINUSE as i64
    );

    // A datagram to a Unix socket's path, /x, from each family's UDP socket.
    let mut unix = [0u8; 16];
    unix[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    unix[2..4].copy_from_slice(b"/x");
    for family in [AF_INET, AF_INET6] {
        let udp = syscall4(__NR_socket, family as u64, SOCK_DGRAM as u64, 0, 0) as u64;
        let sent = syscall6(__NR_sendto, udp, x, 1, 0, unix.as_ptr() as u64, unix.len() as u64);
        println!("sendto a Unix path from UDP of family {family}: {sent}");
    }
    // The other addresses Linux's UDP reads its own way: on IPv4, AF_UNSPEC
    // as AF_INET (here the host, its port the third argument's server's)
    // and one shorter than a sockaddr_in EINVAL; on IPv6, AF_UNSPEC as no
    // address (unconnected: EDESTADDRREQ) and an AF_INET one as IPv4's.
    let port: u16 = guest::args().nth(1).unwrap().to_str().unwrap().parse().unwrap();
    let host: core::net::Ipv4Addr =
        guest::args().nth(3).unwrap().to_str().unwrap().parse().unwrap();
    let mut v4 = [0u8; 16];
    v4[2..4].copy_from_slice(&port.to_be_bytes());
    v4[4..8].copy_from_slice(&host.octets());
    let [udp4, udp6] = [AF_INET, AF_INET6]
        .map(|family| syscall4(__NR_socket, family as u64, SOCK_DGRAM as u64, 0, 0) as u64);
    let sendto =
        |fd, to: &[u8]| syscall6(__NR_sendto, fd, x, 1, 0, to.as_ptr() as u64, to.len() as u64);
    let unspec = sendto(udp4, &v4);
    let short = sendto(udp4, &v4[..8]);
    let unspec6 = sendto(udp6, &v4);
    v4[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    let inet_on_6 = sendto(udp6, &v4);
    println!(
        "UDP sendto: IPv4 AF_UNSPEC {unspec}, short {short}; IPv6 AF_UNSPEC {unspec6}, AF_INET {inet_on_6}"
    );

    // Never connected: POLLHUP whatever is asked, and POLLOUT.
    let s = inet();
    let unix = syscall4(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0, 0) as u64;
    let (hup, all) = (poll(s, POLLIN), poll(s, POLLIN | POLLOUT));
    println!("unconnected poll: POLLIN {hup}, POLLIN|POLLOUT {all}; Unix {}", poll(unix, POLLOUT));
    let mut sets = [1u64 << s, 1u64 << s];
    let zero = [0u64; 2];
    let (read, write) = (sets.as_mut_ptr() as u64, sets.as_mut_ptr() as u64 + 8);
    let n = syscall6(__NR_select, s + 1, read, write, 0, zero.as_ptr() as u64, 0);
    println!("unconnected select: {n}, read {} write {}", sets[0] >> s, sets[1] >> s);
    let ep = syscall4(__NR_epoll_create1, 0, 0, 0, 0) as u64;
    let mut events = [0u8; 12]; // a packed struct epoll_event
    events[..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, s, events.as_ptr() as u64);
    let n = syscall4(__NR_epoll_pwait, ep, events.as_mut_ptr() as u64, 1, 0);
    let got = u32::from_le_bytes(events[..4].try_into().unwrap());
    println!("unconnected epoll for EPOLLIN: {n}, events {got}");
    let one = syscall4(__NR_socket, AF_INET as u64, SOCK_STREAM as u64, 0, 0) as u64;
    events[..4].copy_from_slice(&(EPOLLIN | EPOLLONESHOT).to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, one, events.as_ptr() as u64);
    let mut both = [0u8; 24];
    let first = syscall4(__NR_epoll_pwait, ep, both.as_mut_ptr() as u64, 2, 0);
    let again = syscall4(__NR_epoll_pwait, ep, both.as_mut_ptr() as u64, 2, 0);
    println!("and one EPOLLONESHOT beside it: {first}, then {again}");

    // A pipe's write end with no reader: POLLERR, asked for or not.
    let (r, w) = guest::pipe(0);
    guest::close(r);
    let mut sets = [1u64 << w, 0];
    let n = syscall6(__NR_select, w + 1, sets.as_mut_ptr() as u64, 0, 0, zero.as_ptr() as u64, 0);
    println!("readerless pipe: poll for POLLIN {}; select to read {n}", poll(w, POLLIN));
    let mut buf = [0u8; 8];
    let b = buf.as_mut_ptr() as u64;
    let enotconn = |r: i64| -r == ENOTCONN as i64;
    let recv = syscall6(__NR_recvfrom, s, b, 8, MSG_DONTWAIT as u64, 0, 0);
    let send = syscall6(__NR_sendto, s, x, 1, MSG_NOSIGNAL as u64, 0, 0);
    println!("unconnected: recv ENOTCONN {}, send EPIPE {}", enotconn(recv), -send == EPIPE as i64);
    println!("unconnected: blocking read ENOTCONN {}", enotconn(guest::read(s, &mut buf)));

    // A host server's (the first argument its port, the third where the
    // host is).
    let port: u16 = guest::args().nth(1).unwrap().to_str().unwrap().parse().unwrap();
    let host: core::net::Ipv4Addr =
        guest::args().nth(3).unwrap().to_str().unwrap().parse().unwrap();
    at[2..4].copy_from_slice(&port.to_be_bytes());
    at[4..8].copy_from_slice(&host.octets());
    // Connected to it, then dissolved (connect to AF_UNSPEC): nothing goes
    // to it or comes from it (Linux's first call is ECONNRESET, ours EPIPE),
    // and a connect after makes a new connection.
    let s = inet();
    let connected = syscall4(__NR_connect, s, addr, 16, 0);
    // A connect given a bad sockaddr is EFAULT, the connection kept (its
    // bytes aren't read as AF_UNSPEC's zeros).
    let anon = (MAP_PRIVATE | MAP_ANONYMOUS) as u64;
    let gap = syscall6(__NR_mmap, 0, 4096, (PROT_READ | PROT_WRITE) as u64, anon, u64::MAX, 0);
    syscall3(__NR_munmap, gap as u64, 4096, 0);
    let bad = -syscall4(__NR_connect, s, gap as u64, 16, 0) == EFAULT as i64;
    let kept = syscall6(__NR_sendto, s, x, 1, MSG_NOSIGNAL as u64, 0, 0);
    println!("connect from a gap: EFAULT {bad}; a send after {kept}");
    let unspec = [0u8; 16];
    let dissolved = syscall4(__NR_connect, s, unspec.as_ptr() as u64, 16, 0);
    let send = syscall6(__NR_sendto, s, x, 1, MSG_NOSIGNAL as u64, 0, 0);
    let recv = syscall6(__NR_recvfrom, s, b, 8, MSG_DONTWAIT as u64, 0, 0);
    let again = syscall4(__NR_connect, s, addr, 16, 0);
    println!(
        "connected {connected}, dissolved {dissolved}: send fails {}, recv ENOTCONN {}; again {again}",
        send < 0,
        enotconn(recv)
    );

    // Refused, connecting without blocking (SOCK_NONBLOCK is O_NONBLOCK).
    let closed: u16 = guest::args().nth(2).unwrap().to_str().unwrap().parse().unwrap();
    at[2..4].copy_from_slice(&closed.to_be_bytes());
    let ty = (SOCK_STREAM | O_NONBLOCK) as u64;
    let s = syscall4(__NR_socket, AF_INET as u64, ty, 0, 0) as u64;
    let started = -syscall4(__NR_connect, s, addr, 16, 0) == EINPROGRESS as i64;
    let mut p = [s as u32 as u64 | (POLLOUT as u64) << 32];
    let n = syscall4(__NR_poll, p.as_mut_ptr() as u64, 1, 10_000, 0);
    let error = || {
        let (mut error, mut len) = (0u32, 4u32);
        let (val, len) = (&raw mut error as u64, &raw mut len as u64);
        syscall6(__NR_getsockopt, s, SOL_SOCKET as u64, SO_ERROR as u64, val, len, 0);
        error
    };
    let refused = error() == ECONNREFUSED;
    println!("refused: EINPROGRESS {started}, poll {n} revents {}", p[0] >> 48);
    let again = error();
    println!("SO_ERROR ECONNREFUSED {refused}, then {again}; polls {}", poll(s, POLLOUT));

    // Connected without blocking to the host's server: once it polls
    // writable, it has its peer, with no SO_ERROR asked (Rust's
    // connect_timeout, then peer_addr).
    at[2..4].copy_from_slice(&port.to_be_bytes());
    let s = syscall4(__NR_socket, AF_INET as u64, ty, 0, 0) as u64;
    syscall4(__NR_connect, s, addr, 16, 0);
    let mut p = [s as u32 as u64 | (POLLOUT as u64) << 32];
    let n = syscall4(__NR_poll, p.as_mut_ptr() as u64, 1, 10_000, 0);
    let (mut peer, mut len) = ([0u8; 16], 16u32);
    let (name, len) = (peer.as_mut_ptr() as u64, &raw mut len as u64);
    let got = syscall3(__NR_getpeername, s, name, len);
    let same = peer[..8] == at[..8];
    println!("connected: poll {n} revents {}, getpeername {got}, the server's {same}", p[0] >> 48);

    // select of a pipe and, later in its walk, a host socket (moved to 100,
    // past the sets' first word): with the pipe empty, it waits for a
    // socket still connecting to be writable (the host asked); with a byte
    // in the pipe, both are ready, each counted once.
    let (r, w) = guest::pipe(0);
    let far = 100;
    let select = |socket, seconds| {
        syscall3(__NR_dup2, socket, far, 0);
        let mut sets = [[0u64; 2]; 2];
        sets[0][0] = 1 << r;
        sets[1][1] = 1 << (far - 64);
        let (read, write) = (sets[0].as_mut_ptr() as u64, sets[1].as_mut_ptr() as u64);
        let timeout = [seconds, 0u64];
        let n = syscall6(__NR_select, far + 1, read, write, 0, timeout.as_ptr() as u64, 0);
        (n, sets[0][0] >> r, sets[1][1] >> (far - 64))
    };
    let connecting = syscall4(__NR_socket, AF_INET as u64, ty, 0, 0) as u64;
    syscall4(__NR_connect, connecting, addr, 16, 0);
    println!("a pipe empty, then a host socket connecting: {:?}", select(connecting, 10));
    guest::write(w, b"x");
    println!("a byte in the pipe, then a host socket: {:?}", select(s, 0));
    0
}
