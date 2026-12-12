//! Event loops: a non-blocking pipe, epoll (level- and edge-triggered;
//! the legacy epoll_create too; a blocked epoll_wait woken by a write or
//! another thread's epoll_ctl, a host socket's too: the argument
//! is a host server's port), an eventfd, a socketpair (its SO_TYPE and
//! SO_SNDBUF read back), a poll timeout, a
//! pipe whose reader has gone, and hundreds of fds watched, some closed.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::net::{
    AF_INET, AF_UNIX, IPPROTO_TCP, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, SHUT_RD, SHUT_RDWR,
    SHUT_WR, SO_PASSCRED, SO_REUSEADDR, SO_SNDBUF, SO_TYPE, SOCK_SEQPACKET, SOCK_STREAM,
    SOL_SOCKET, TCP_NODELAY,
};
use guest::{println, syscall3, syscall4};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
/// The other thread's round (u32::MAX: done), and what it does in it.
static mut ROUND: u32 = 0;
static mut TODO: Todo = NOTHING;

/// What the other thread does in a round, once the main thread has
/// blocked (a 1 ms sleep): add `ctl.1` to the epoll `ctl.0` and wait 1 ms
/// more (so the main thread has blocked again, if it can), then write 8
/// bytes to `write`.
#[derive(Clone, Copy)]
struct Todo {
    ctl: Option<(u64, u64)>,
    write: Option<u64>,
}

const NOTHING: Todo = Todo { ctl: None, write: None };

fn sleep_1ms() {
    let one_ms = [0u64, 1_000_000];
    syscall3(__NR_nanosleep, one_ms.as_ptr() as u64, 0, 0);
}

/// Each round's Todo; between rounds a futex wait, not an exit, which once
/// woke every blocked thread (`wake_all`, gone).
extern "C" fn other() {
    let round = || unsafe { (&raw const ROUND).read_volatile() };
    let mut seen = 0;
    loop {
        while round() == seen {
            guest::futex(&raw const ROUND, FUTEX_WAIT, seen, 0);
        }
        seen = round();
        if seen == u32::MAX {
            return;
        }
        let Todo { ctl, write } = unsafe { TODO };
        sleep_1ms();
        if let Some((ep, fd)) = ctl {
            add(ep, fd, EPOLLIN, 3);
            sleep_1ms();
        }
        if let Some(fd) = write {
            guest::write(fd, &1u64.to_le_bytes());
        }
    }
}

/// Three rounds of epoll_wait(-1) on an epoll of its own, beside an empty
/// pipe of its own, with what `setup` (given the epoll) adds, while the
/// other thread does what it returns: each wait's result. Each round's
/// epoll and pipe are new, so a bit in the wake mask that is another
/// file's by chance, waking the wait without the bit that file must
/// give, hardly is in all three.
fn rounds(mut setup: impl FnMut(u64) -> Todo) -> [i64; 3] {
    [(); 3].map(|_| {
        let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
        let (idle, _) = guest::pipe(O_NONBLOCK); // its write end kept open
        add(ep, idle, EPOLLIN, 2);
        unsafe { TODO = setup(ep) };
        unsafe { (&raw mut ROUND).write_volatile(ROUND + 1) };
        guest::futex(&raw const ROUND, FUTEX_WAKE, 1, 0);
        let mut event = [0u8; 12];
        syscall4(__NR_epoll_pwait, ep, event.as_mut_ptr() as u64, 1, u64::MAX)
    })
}

/// A round's setup: `file` added, readable and reported (EPOLLET), and
/// left so; the other thread's write to `to` is its next edge on Linux.
fn reported(file: u64, to: u64) -> impl FnMut(u64) -> Todo {
    move |ep| {
        add(ep, file, EPOLLIN | EPOLLET, 1);
        poll(ep);
        Todo { write: Some(to), ..NOTHING }
    }
}

/// epoll_wait with a zero timeout: how many events, and the first one's data.
fn poll(ep: u64) -> (i64, u64) {
    let mut events = [0u8; 24]; // two packed struct epoll_event
    let n = syscall4(__NR_epoll_pwait, ep, events.as_mut_ptr() as u64, 2, 0);
    (n, u64::from_le_bytes(events[4..12].try_into().unwrap()))
}

fn add(ep: u64, fd: u64, events: u32, data: u64) -> i64 {
    let mut event = [0u8; 12];
    event[..4].copy_from_slice(&events.to_le_bytes());
    event[4..].copy_from_slice(&data.to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, fd, event.as_ptr() as u64)
}

fn main() -> u64 {
    let (r, w) = guest::pipe(O_NONBLOCK);
    let mut buf = [0u8; 8];
    println!("empty read: {}", -guest::read(r, &mut buf) == EAGAIN as i64);
    // A read of no bytes is 0 at once, nothing written or not.
    println!("a read of 0 bytes: {}", guest::read(r, &mut buf[..0]));

    // poll (x86-64's own) with nothing ready: 0 at once, or after its timeout.
    let mut pfd = [0u8; 8];
    pfd[..4].copy_from_slice(&(r as i32).to_le_bytes());
    pfd[4..6].copy_from_slice(&(POLLIN as u16).to_le_bytes());
    let poll_ms = |ms: i32| syscall3(__NR_poll, pfd.as_ptr() as u64, 1, ms as u64);
    println!("poll, no wait: {}; 10 ms: {}", poll_ms(0), poll_ms(10));

    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    println!("add: {}", add(ep, r, EPOLLIN, 7));
    println!("before a write: {:?}", poll(ep));
    guest::write(w, b"x");
    println!("after a write: {:?}", poll(ep));
    println!("still readable: {:?}", poll(ep)); // level-triggered
    // Ready: poll writes revents, after the events it leaves alone.
    println!("poll, readable: {}, events and revents {:?}", poll_ms(0), &pfd[4..]);
    // Two ready at once, each its own struct epoll_event (sorted: the order
    // is Linux's ready list's).
    add(ep, w, EPOLLOUT, 8);
    let mut events = [0u8; 24];
    let n = syscall4(__NR_epoll_pwait, ep, events.as_mut_ptr() as u64, 2, 0);
    let mut got = [0, 1].map(|i| {
        let e = &events[i * 12..][..12];
        let data = u64::from_le_bytes(e[4..].try_into().unwrap());
        (data, u32::from_le_bytes(e[..4].try_into().unwrap()))
    });
    got.sort_unstable();
    println!("two ready: {n}, {got:?}");
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_DEL as u64, w, 0);

    // The legacy epoll_create (glibc's nginx): a size, only a hint but
    // positive, and no flags (so not close-on-exec).
    let sized = |size: i32| syscall3(__NR_epoll_create, size as u64, 0, 0);
    let old = sized(1) as u64;
    let cloexec = syscall3(__NR_fcntl, old, F_GETFD as u64, 0);
    println!("epoll_create(1): add {}, close-on-exec {cloexec}", add(old, r, EPOLLIN, 1));
    println!(
        "epoll_create(0), (-1): {} {}",
        -sized(0) == EINVAL as i64,
        -sized(-1) == EINVAL as i64
    );
    guest::close(old);

    let ep2 = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    add(ep2, r, EPOLLIN | EPOLLET, 9);
    println!("edge, once: {:?}", poll(ep2));
    println!("edge, not again: {:?}", poll(ep2));

    let efd = syscall3(__NR_eventfd2, 0, EFD_NONBLOCK as u64, 0) as u64;
    println!("eventfd empty: {}", -guest::read(efd, &mut buf) == EAGAIN as i64);
    guest::write(efd, &3u64.to_le_bytes());
    guest::write(efd, &4u64.to_le_bytes());
    guest::read(efd, &mut buf);
    println!("eventfd sum: {}", u64::from_le_bytes(buf));
    // Another file's writes are no edge of the pipe's, unread since.
    println!("edge, not after another file's writes: {:?}", poll(ep2));
    // A write of nothing is no event, and finds no reader missing: Linux's
    // pipe_write returns 0 before it looks.
    println!("an empty write: {}, edge {:?}", guest::write(w, b""), poll(ep2));
    let (gone, broken) = guest::pipe(O_NONBLOCK);
    guest::close(gone);
    println!("an empty write with no reader: {}", guest::write(broken, b""));

    // A writer's EPOLLET entry, reported writable, then filled to EAGAIN,
    // reports again once a read makes room (Go's netpoller and tokio
    // write so): a pipe's, and a socketpair's.
    let (pr, pw) = guest::pipe(O_NONBLOCK);
    let mut sp = [0u32; 2];
    let nonblock = (SOCK_STREAM | O_NONBLOCK) as u64;
    syscall4(__NR_socketpair, AF_UNIX as u64, nonblock, 0, sp.as_mut_ptr() as u64);
    for (r, w) in [(pr, pw), (sp[1] as u64, sp[0] as u64)] {
        let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
        add(ep, w, EPOLLOUT | EPOLLET, 4);
        let first = poll(ep);
        while guest::write(w, &[b'f'; 4096]) > 0 {}
        let mut big = [0u8; 65536];
        while guest::read(r, &mut big) > 0 {}
        println!("a writer filled, then drained: {first:?}, then {:?}", poll(ep));
    }

    // Edge-triggered reports each new event, even on a file that was
    // already ready: a waker (mio's) writes to an eventfd it never reads.
    let ep3 = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    add(ep3, efd, EPOLLIN | EPOLLET, 5);
    guest::write(efd, &1u64.to_le_bytes());
    println!("waker, first: {:?}", poll(ep3));
    println!("waker, nothing new: {:?}", poll(ep3));
    let (quiet, _) = guest::pipe(O_NONBLOCK);
    add(ep3, quiet, EPOLLIN, 6);
    println!("waker, after another file's epoll_ctl: {:?}", poll(ep3));
    guest::write(efd, &1u64.to_le_bytes());
    println!("waker, written again: {:?}", poll(ep3));
    // And a write wakes an epoll_wait blocked beside a file not ready: the
    // waker's (tokio's driver waits so, beside its signal pipe; uv sat out
    // 10 s pool timeouts for each wake, then hung), a pipe's, a socket's.
    guest::thread(&raw mut STACK, other);
    let waker = rounds(reported(efd, efd));
    let (pr, pw) = guest::pipe(0);
    guest::write(pw, b"x");
    let pipe = rounds(reported(pr, pw));
    let mut fds = [0u32; 2];
    syscall4(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, fds.as_mut_ptr() as u64);
    guest::write(fds[1] as u64, b"x");
    let socket = rounds(reported(fds[0] as u64, fds[1] as u64));
    println!("a write wakes a blocked EPOLLET reader: {waker:?} {pipe:?} {socket:?}");
    // Another thread's epoll_ctl wakes it to wait on what it added: a pipe
    // readable already, one written to after, a host socket the host's
    // server answers after (it answers the other thread's write: tokio
    // registers a connection so, its driver already waiting).
    let (r, w) = guest::pipe(0);
    guest::write(w, b"x");
    let ready = rounds(|ep| Todo { ctl: Some((ep, r)), ..NOTHING });
    let later = rounds(|ep| {
        let (r, w) = guest::pipe(0);
        Todo { ctl: Some((ep, r)), write: Some(w) }
    });
    let port: u16 = guest::args().nth(1).unwrap().to_str().unwrap().parse().unwrap();
    // Where the host is: an address of its own not loopback (in the VM,
    // 127.0.0.1 is the guest's own).
    let host: core::net::Ipv4Addr =
        guest::args().nth(2).unwrap().to_str().unwrap().parse().unwrap();
    let mut to = [0u8; 16]; // host:port
    to[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    to[2..4].copy_from_slice(&port.to_be_bytes());
    to[4..8].copy_from_slice(&host.octets());
    let mut round = 0..3;
    let mut connected = [0i64; 3];
    let host = rounds(|ep| {
        let s = syscall4(__NR_socket, AF_INET as u64, SOCK_STREAM as u64, 0, 0) as u64;
        connected[round.next().unwrap()] = syscall4(__NR_connect, s, to.as_ptr() as u64, 16, 0);
        Todo { ctl: Some((ep, s)), write: Some(s) }
    });
    unsafe { (&raw mut ROUND).write_volatile(u32::MAX) };
    guest::futex(&raw const ROUND, FUTEX_WAKE, 1, 0);
    println!(
        "another thread's epoll_ctl wakes it: {ready:?} {later:?} {host:?} (connected {connected:?})"
    );

    // Each end of a socketpair reads what the other writes.
    let ty = (SOCK_STREAM | O_NONBLOCK) as u64;
    let mut fds = [0u32; 2];
    let pair = syscall4(__NR_socketpair, AF_UNIX as u64, ty, 0, fds.as_mut_ptr() as u64);
    let (a, b) = (fds[0] as u64, fds[1] as u64);
    guest::write(a, b"ab");
    guest::write(b, b"ba");
    let n = guest::read(b, &mut buf);
    println!("socketpair {pair}: b got {:?}", core::str::from_utf8(&buf[..n as usize]));
    let n = guest::read(a, &mut buf);
    println!("a got {:?}", core::str::from_utf8(&buf[..n as usize]));
    println!("a empty: {}", -guest::read(a, &mut buf) == EAGAIN as i64);
    // An unnamed Unix socket (asyncio wraps its self-pipe's fds so).
    let mut name = [0u8; 16];
    let mut len = 16u32;
    let (np, lp) = (name.as_mut_ptr() as u64, &raw mut len as u64);
    let r = guest::syscall6(__NR_getsockname, a, np, lp, 0, 0, 0);
    println!(
        "getsockname {r}: {len} bytes, AF_UNIX {}",
        name[..2] == (AF_UNIX as u16).to_le_bytes()
    );
    let r = guest::syscall6(__NR_getpeername, a, np, lp, 0, 0, 0);
    println!("getpeername {r}: {len} bytes");
    let (mut ty, mut ty_len) = (0u32, 4u32);
    let r = guest::syscall6(
        __NR_getsockopt,
        a,
        SOL_SOCKET as u64,
        SO_TYPE as u64,
        &raw mut ty as u64,
        &raw mut ty_len as u64,
        0,
    );
    println!("SO_TYPE {r}: {}", ty == SOCK_STREAM);
    // SO_SNDBUF never set reads as some room, not 0: Thunderbird's IPC
    // aborts on 0 (Gecko's CHECK(buf_len > 0)).
    let (mut room, mut room_len) = (0u32, 4u32);
    let (level, name) = (SOL_SOCKET as u64, SO_SNDBUF as u64);
    let r = guest::syscall6(
        __NR_getsockopt,
        a,
        level,
        name,
        &raw mut room as u64,
        &raw mut room_len as u64,
        0,
    );
    println!("SO_SNDBUF {r}: some room {}", room > 0);
    // An option set on an end, and an end shut for writing, still open: the
    // other reads its end (Chrome's sandbox host does both).
    let one = 1u32;
    let (level, name) = (SOL_SOCKET as u64, SO_PASSCRED as u64);
    let set = guest::syscall6(__NR_setsockopt, a, level, name, &raw const one as u64, 4, 0);
    let shut = syscall4(__NR_shutdown, b, SHUT_WR as u64, 0, 0);
    println!("SO_PASSCRED {set}; shutdown {shut}, then a reads {}", guest::read(a, &mut buf));
    guest::close(b);
    println!("a after b closed: {}", guest::read(a, &mut buf));
    // Shut for reading, an end reads its end and its peer's sends fail;
    // shut both ways, neither end reads or sends.
    let send = |fd: u64| -syscall4(__NR_sendto, fd, b"x".as_ptr() as u64, 1, MSG_NOSIGNAL as u64);
    let nonblocking = (SOCK_STREAM | O_NONBLOCK) as u64;
    for how in [SHUT_RD, SHUT_RDWR] {
        syscall4(__NR_socketpair, AF_UNIX as u64, nonblocking, 0, fds.as_mut_ptr() as u64);
        let (a, b) = (fds[0] as u64, fds[1] as u64);
        let shut = syscall4(__NR_shutdown, a, how as u64, 0, 0);
        let a_reads = guest::read(a, &mut buf);
        let b_sends = send(b) == EPIPE as i64;
        let (a_sends, b_reads) = (send(a), guest::read(b, &mut buf));
        println!(
            "shutdown({how}) {shut}: a reads {a_reads}, b EPIPE {b_sends}; a sends {a_sends}, b reads {b_reads}"
        );
    }

    // A seqpacket pair (Rust's spawning uses one), through sendmsg and
    // recvmsg (struct msghdr: name, its length, iovecs, how many, control,
    // its length, flags); MSG_DONTWAIT on a blocking end fails at once.
    syscall4(__NR_socketpair, AF_UNIX as u64, SOCK_SEQPACKET as u64, 0, fds.as_mut_ptr() as u64);
    let (a, b) = (fds[0] as u64, fds[1] as u64);
    let (h, i) = (*b"h", *b"i");
    let iov = [h.as_ptr() as u64, 1, i.as_ptr() as u64, 1];
    let msg = [0, 0, iov.as_ptr() as u64, 2, 0, 0, 0];
    let sent = syscall4(__NR_sendmsg, a, msg.as_ptr() as u64, 0, 0);
    // Received over two iovecs, a byte in the first.
    let mut got = [0u8; 8];
    let iov = [got.as_mut_ptr() as u64, 1, got[4..].as_mut_ptr() as u64, 4];
    let msg = [0, 0, iov.as_ptr() as u64, 2, 0, 0, 0];
    let n = syscall4(__NR_recvmsg, b, msg.as_ptr() as u64, 0, 0);
    println!("seqpacket: sent {sent}, got {n}: {:?}", core::str::from_utf8(&got));
    let empty = syscall4(__NR_recvfrom, b, got.as_mut_ptr() as u64, 8, MSG_DONTWAIT as u64);
    println!("MSG_DONTWAIT: EAGAIN {}", -empty == EAGAIN as i64);
    // Its type, what waits (FIONREAD: both messages), a peek
    // that leaves the message for the read, and the unnamed sender's
    // address, empty.
    let (mut ty, mut ty_len) = (0u32, 4u32);
    let (tp, lp) = (&raw mut ty as u64, &raw mut ty_len as u64);
    guest::syscall6(__NR_getsockopt, b, SOL_SOCKET as u64, SO_TYPE as u64, tp, lp, 0);
    syscall4(__NR_sendto, a, b"xyz".as_ptr() as u64, 3, 0);
    syscall4(__NR_sendto, a, b"w".as_ptr() as u64, 1, 0);
    let mut waiting = 0u32;
    syscall4(__NR_ioctl, b, guest::ioctl::FIONREAD as u64, &raw mut waiting as u64, 0);
    let peeked = syscall4(__NR_recvfrom, b, got.as_mut_ptr() as u64, 8, MSG_PEEK as u64);
    let (mut from, mut from_len) = ([0u8; 16], 16u32);
    let (fp, flp) = (from.as_mut_ptr() as u64, &raw mut from_len as u64);
    let n = guest::syscall6(__NR_recvfrom, b, got.as_mut_ptr() as u64, 8, 0, fp, flp);
    println!(
        "SOCK_SEQPACKET {}, FIONREAD {waiting}, peeked {peeked}, then read {n} from {from_len} bytes",
        ty == SOCK_SEQPACKET
    );

    // A timeout counts from the start of the wait, even while unrelated
    // events wake it to check again: a child writes to a pipe and reads the
    // clock (so virtual time passes) until the parent's poll ends.
    let (stop_r, stop_w) = guest::pipe(O_NONBLOCK);
    let mut ts = [0u64; 2];
    let mut now = || {
        syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, ts.as_mut_ptr() as u64, 0);
        ts[0] * 1_000_000_000 + ts[1]
    };
    if guest::fork() == 0 {
        guest::close(stop_w);
        for _ in 0..1_000_000 {
            if guest::read(stop_r, &mut buf) == 0 {
                break; // the parent is done
            }
            guest::write(w, b"x");
            now();
            syscall3(__NR_sched_yield, 0, 0, 0);
        }
        guest::exit(0);
    }
    let start = now();
    let mut pollfd = [0u8; 8]; // the eventfd, which stays empty
    pollfd[..4].copy_from_slice(&(efd as i32).to_le_bytes());
    pollfd[4..6].copy_from_slice(&(POLLIN as u16).to_le_bytes());
    let timeout = [0u64, 10_000_000];
    let n = syscall4(__NR_ppoll, pollfd.as_ptr() as u64, 1, timeout.as_ptr() as u64, 0);
    println!("timed out: {}, in time: {}", n == 0, now() - start < 500_000_000);
    guest::close(stop_w);
    guest::wait(-1);

    // A closed file leaves epoll: its fd, reused, can be added again (mio
    // and asyncio reuse fds).
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let (first, w) = guest::pipe(0);
    add(ep, first, EPOLLIN, 0);
    guest::close(first);
    guest::close(w);
    let (again, _) = guest::pipe(0);
    let r = add(ep, again, EPOLLIN, 0);
    println!("reused fd {}: added {r}", again == first);
    // One closed between two others, with no epoll_ctl after: the waits
    // report the two (the first taking the closed one's entry out).
    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let ends = [guest::pipe(0), guest::pipe(0), guest::pipe(0)];
    for (i, &(_, w)) in ends.iter().enumerate() {
        add(ep, w, EPOLLOUT, i as u64);
    }
    guest::close(ends[1].0);
    guest::close(ends[1].1);
    for _ in 0..2 {
        let mut events = [0u8; 12 * 3];
        let n = syscall4(__NR_epoll_pwait, ep, events.as_mut_ptr() as u64, 3, 0);
        let last = u64::from_le_bytes(events[16..24].try_into().unwrap());
        println!("one of three closed: {n} ready, the second's data {last}");
    }

    // A Unix socket bound to a path (redis-server's unixsocket): a socket
    // file, listened on, connected to, and talked over both ways.
    let mut name = [0u8; 110];
    name[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    name[2..11].copy_from_slice(b"data/sock");
    let unix = || syscall4(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0, 0) as u64;
    let (server, client) = (unix(), unix());
    let (addr, len) = (name.as_ptr() as u64, 2 + 10);
    let bound = syscall4(__NR_bind, server, addr, len, 0);
    let is_socket = guest::stat(c"data/sock", 0).is_ok_and(|st| st.st_mode & S_IFMT == S_IFSOCK);
    syscall4(__NR_listen, server, 8, 0, 0);
    // A listener is readable once a connection waits (servers' event loops
    // poll it so).
    let waiting = || {
        let pfd = pollfd { fd: server as i32, events: POLLIN as i16, revents: 0 };
        syscall3(__NR_poll, &raw const pfd as u64, 1, 0)
    };
    let before = waiting();
    let connected = syscall4(__NR_connect, client, addr, len, 0);
    let after = waiting();
    let conn = syscall4(__NR_accept4, server, 0, 0, 0) as u64;
    // Connected, it connects or listens no more; listening, it connects no
    // more.
    let reconnect = syscall4(__NR_connect, client, addr, len, 0);
    let relisten = syscall4(__NR_listen, client, 8, 0, 0);
    let listener_connects = syscall4(__NR_connect, server, addr, len, 0);
    println!(
        "listener readable: {before} before a connection, {after} after; connect again: \
         EISCONN {}; listen once connected: EINVAL {}; a listener's connect: EINVAL {}",
        -reconnect == EISCONN as i64,
        -relisten == EINVAL as i64,
        -listener_connects == EINVAL as i64
    );
    guest::write(client, b"ping");
    let n = guest::read(conn, &mut buf);
    guest::write(conn, b"pong");
    let m = guest::read(client, &mut buf[4..]);
    println!(
        "unix socket: bind {bound}, a socket file {is_socket}, connect {connected}, {:?}",
        core::str::from_utf8(&buf[..(n + m) as usize])
    );
    name[2..13].copy_from_slice(b"data/nosock");
    let missing = syscall4(__NR_connect, unix(), name.as_ptr() as u64, 2 + 12, 0);
    println!("no such socket: ENOENT {}", -missing == ENOENT as i64);
    // Bound, not listening, connecting to its own path; bound again.
    name[2..13].copy_from_slice(b"data/sock2\0");
    let lone = unix();
    syscall4(__NR_bind, lone, name.as_ptr() as u64, 2 + 11, 0);
    let own = syscall4(__NR_connect, lone, name.as_ptr() as u64, 2 + 11, 0);
    let again = syscall4(__NR_bind, unix(), name.as_ptr() as u64, 2 + 11, 0);
    println!(
        "to itself: ECONNREFUSED {}; bound again: EADDRINUSE {}",
        -own == ECONNREFUSED as i64,
        -again == EADDRINUSE as i64
    );
    syscall3(__NR_unlinkat, AT_FDCWD as u64, c"data/sock2".as_ptr() as u64, 0);
    syscall3(__NR_unlinkat, AT_FDCWD as u64, c"data/sock".as_ptr() as u64, 0);

    // A client bound to any address connects from the one it reaches
    // (Redis lets only loopback peers in).
    let inet = || syscall4(__NR_socket, AF_INET as u64, SOCK_STREAM as u64, 0, 0) as u64;
    let sockaddr = |ip: [u8; 4]| {
        let mut a = [0u8; 16];
        a[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
        a[4..8].copy_from_slice(&ip);
        a
    };
    let (server, client) = (inet(), inet());
    let mut at = sockaddr([127, 0, 0, 1]);
    syscall4(__NR_bind, server, at.as_ptr() as u64, 16, 0);
    syscall4(__NR_listen, server, 8, 0, 0);
    let mut len = 16u32;
    syscall4(__NR_getsockname, server, at.as_mut_ptr() as u64, &raw mut len as u64, 0);
    let any = sockaddr([0, 0, 0, 0]);
    syscall4(__NR_bind, client, any.as_ptr() as u64, 16, 0);
    syscall4(__NR_connect, client, at.as_ptr() as u64, 16, 0);
    let mut peer = [0u8; 16];
    let conn = syscall4(__NR_accept4, server, peer.as_mut_ptr() as u64, &raw mut len as u64, 0);
    println!("accepted {}, from {:?}", conn >= 0, &peer[4..8]);
    // An option set reads back as set (gRPC checks TCP_NODELAY so).
    let one = 1u32;
    let (mut got, mut len) = (0u32, 4u32);
    let opt = |level: u32, name: u32, got: &mut u32, len: &mut u32| {
        guest::syscall6(
            __NR_setsockopt,
            client,
            level as u64,
            name as u64,
            &raw const one as u64,
            4,
            0,
        );
        guest::syscall6(
            __NR_getsockopt,
            client,
            level as u64,
            name as u64,
            got as *mut u32 as u64,
            len as *mut u32 as u64,
            0,
        );
        *got
    };
    let nodelay = opt(IPPROTO_TCP as u32, TCP_NODELAY, &mut got, &mut len);
    let reuse = opt(SOL_SOCKET, SO_REUSEADDR, &mut got, &mut len);
    println!("options read back: TCP_NODELAY {nodelay}, SO_REUSEADDR {reuse}");
    // A peek leaves the bytes for the next receive (Chromium and chromedriver
    // talk so over loopback).
    guest::write(client, b"peek");
    let (mut peeked, mut got) = ([0u8; 4], [0u8; 4]);
    let recv = |buf: &mut [u8; 4], flags: u32| {
        guest::syscall6(__NR_recvfrom, conn as u64, buf.as_mut_ptr() as u64, 4, flags as u64, 0, 0)
    };
    let n = recv(&mut peeked, MSG_PEEK);
    let m = recv(&mut got, 0);
    println!("peeked {n} {:?}, then received {m} {:?}", peeked, got);

    // A pipe whose reader has gone reports EPOLLERR on its write end, even
    // to EPOLLIN alone: how asyncio learns a child closed its stdin.
    let (r, w) = guest::pipe(0);
    let ep4 = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    add(ep4, w, EPOLLIN, 4);
    println!("write end, reader open: {:?}", poll(ep4));
    guest::close(r);
    let mut event = [0u8; 12];
    let n = syscall4(__NR_epoll_pwait, ep4, event.as_mut_ptr() as u64, 1, 0);
    let got = u32::from_le_bytes(event[..4].try_into().unwrap());
    println!("write end, reader gone: {n}, EPOLLERR {}", got & EPOLLERR != 0);

    // Hundreds of fds watched and a third of them closed: those leave, and
    // their fds, reused for another file, are new to epoll.
    let ep5 = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let mut pipes = [(0, 0); 150];
    for (i, p) in pipes.iter_mut().enumerate() {
        *p = guest::pipe(0);
        add(ep5, p.0, EPOLLIN, i as u64);
        add(ep5, p.1, EPOLLOUT, 1000 + i as u64);
    }
    for &(r, w) in pipes.iter().step_by(3) {
        guest::close(r);
        guest::close(w);
    }
    let (r, _) = guest::pipe(0);
    let reused = pipes[0].0;
    syscall3(__NR_dup2, r, reused, 0);
    let modify = syscall4(__NR_epoll_ctl, ep5, EPOLL_CTL_MOD as u64, reused, event.as_ptr() as u64);
    let delete = syscall4(__NR_epoll_ctl, ep5, EPOLL_CTL_DEL as u64, reused, 0);
    let added = add(ep5, reused, EPOLLIN, 0);
    let again = add(ep5, reused, EPOLLIN, 0);
    println!("its fd reused: MOD {modify}, DEL {delete}, ADD {added}, again {again}");
    let closed = syscall4(__NR_epoll_ctl, ep5, EPOLL_CTL_DEL as u64, pipes[3].1, 0);
    println!("a closed fd's DEL: {closed}");
    let mut events = [0u8; 12 * 300];
    let n = syscall4(__NR_epoll_pwait, ep5, events.as_mut_ptr() as u64, 300, 0);
    let data = |e: &[u8]| u64::from_le_bytes(e[4..12].try_into().unwrap());
    let sum: u64 = events.chunks(12).take(n as usize).map(data).sum();
    println!("150 pipes, 50 closed: {n} ready, their data summing to {sum}");
    // An epoll fd is neither read nor written: EINVAL.
    let (read, written) = (guest::read(ep5, &mut events), guest::write(ep5, b"12345678"));
    println!("an epoll fd's read {read}, write {written}");

    // More ready than a wait takes: each wait goes on where the last left
    // off, so every fd is reported in turn (Go's netpoller takes 128).
    let ep6 = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let mut seen = [false; 200];
    for i in 0..200 {
        let efd = syscall3(__NR_eventfd2, 0, 0, 0) as u64; // always writable
        add(ep6, efd, EPOLLOUT, i as u64);
    }
    let mut events = [0u8; 12 * 16];
    for _ in 0..200usize.div_ceil(16) {
        let n = syscall4(__NR_epoll_pwait, ep6, events.as_mut_ptr() as u64, 16, 0);
        for e in events.chunks(12).take(n as usize) {
            seen[data(e) as usize] = true;
        }
    }
    let all = seen.iter().all(|&s| s);
    println!("200 ready, 16 a wait: all reported in 13 waits {all}");
    0
}
