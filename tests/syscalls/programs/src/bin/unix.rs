//! Control messages on a socketpair: an fd passed (SCM_RIGHTS) is a new fd
//! for the same file; with SO_PASSCRED, a receive comes with the sender's
//! credentials (SCM_CREDENTIALS); a control buffer too small for the fds
//! is MSG_CTRUNC. A seqpacket read takes one message, and drops what
//! doesn't fit. A control message longer than its buffer is EINVAL, and
//! MSG_NOSIGNAL spares a sender to a closed peer. Python's
//! multiprocessing, PyTorch's DataLoader, and Chrome's processes pass fds
//! so; Python's forkserver passes them on a socket bound to a path,
//! connected; its file opens as nothing, and its peer's name is the path
//! and its NUL, however long the sockaddr connect was given. Last,
//! getresuid and getgroups write only their ids, and a seqpacket writer
//! waiting for room goes on as its reader reads; and a stream shut while a
//! thread waits in it wakes the thread. An abstract name binds once, and
//! goes with its socket; a connect to one reaches its listener.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicI64, AtomicU64, Ordering::SeqCst};
use guest::errno::{EADDRINUSE, EAGAIN, ECONNREFUSED, EINVAL, ENOTCONN, EPIPE, EPROTOTYPE};
use guest::linux::*;
use guest::net::{
    AF_UNIX, MSG_CTRUNC, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, SCM_CREDENTIALS, SCM_RIGHTS,
    SHUT_RD, SHUT_WR, SO_PASSCRED, SO_PEERCRED, SOCK_DGRAM, SOCK_SEQPACKET, SOCK_STREAM,
    SOL_SOCKET,
};
use guest::{println, syscall6};

guest::entry!(main);

fn pair(ty: u32) -> (u64, u64) {
    let mut fds = [0u32; 2];
    syscall6(__NR_socketpair, AF_UNIX as u64, ty as u64, 0, fds.as_mut_ptr() as u64, 0, 0);
    (fds[0] as u64, fds[1] as u64)
}

/// sendmsg of `bytes`, with `control` (whole cmsghdrs) if any.
fn send(fd: u64, bytes: &[u8], control: &[u64]) -> i64 {
    let iov = [bytes.as_ptr() as u64, bytes.len() as u64];
    let msg = [0, 0, iov.as_ptr() as u64, 1, control.as_ptr() as u64, control.len() as u64 * 8, 0];
    syscall6(__NR_sendmsg, fd, msg.as_ptr() as u64, 0, 0, 0, 0)
}

/// recvmsg into `buf`, with `control` for control messages: how many
/// bytes, the control messages' length, and the flags.
fn recv(fd: u64, buf: &mut [u8], control: &mut [u64], flags: u32) -> (i64, u64, u64) {
    let iov = [buf.as_mut_ptr() as u64, buf.len() as u64];
    let control_len = control.len() as u64 * 8;
    let mut msg = [0, 0, iov.as_ptr() as u64, 1, control.as_mut_ptr() as u64, control_len, 0];
    let n = syscall6(__NR_recvmsg, fd, msg.as_mut_ptr() as u64, flags as u64, 0, 0, 0);
    (n, msg[5], msg[6] & 0xffff_ffff)
}

/// A cmsghdr passing `fd`: its length (16 + 4), level, type, the fd.
fn rights(fd: u64) -> [u64; 3] {
    [20, SOL_SOCKET as u64 | (SCM_RIGHTS as u64) << 32, fd]
}

fn main() -> u64 {
    // A pipe's read end, passed: the fd received reads what was written.
    let (a, b) = pair(SOCK_STREAM);
    let (r, w) = guest::pipe(0);
    guest::write(w, b"through the fd");
    let sent = send(a, b"x", &rights(r));
    guest::close(r);
    let mut buf = [0u8; 32];
    let mut control = [0u64; 8];
    let (n, len, flags) = recv(b, &mut buf, &mut control, 0);
    let ty = (control[1] & 0xffff_ffff, control[1] >> 32);
    let got = guest::read(control[2] & 0xffff_ffff, &mut buf);
    println!(
        "sent {sent}, received {n} with {len} bytes of control, flags {flags}: {}; it reads {:?}",
        ty == (SOL_SOCKET as u64, SCM_RIGHTS as u64),
        core::str::from_utf8(&buf[..got.max(0) as usize])
    );

    // On a socket bound to a path and connected, as on a socketpair; with
    // SO_PASSCRED set before connecting, its reads come with credentials.
    let socket = || syscall6(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0, 0, 0, 0) as u64;
    let mut addr = [0u8; 16]; // sockaddr_un: the family, then the path
    addr[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    addr[2..12].copy_from_slice(b"data/sock\0");
    let (server, client) = (socket(), socket());
    let at = addr.as_ptr() as u64;
    let one = 1u32;
    let (level, name) = (SOL_SOCKET as u64, SO_PASSCRED as u64);
    syscall6(__NR_setsockopt, client, level, name, &raw const one as u64, 4, 0);
    syscall6(__NR_bind, server, at, 16, 0, 0, 0);
    syscall6(__NR_listen, server, 1, 0, 0, 0, 0);
    syscall6(__NR_connect, client, at, 16, 0, 0, 0);
    // The peer's name is the path bound and its NUL, not the 16 bytes given.
    let mut peer = [0u8; 32];
    let mut len = 32u32;
    syscall6(__NR_getpeername, client, peer.as_mut_ptr() as u64, &raw mut len as u64, 0, 0, 0);
    println!("getpeername: {len} bytes");
    let conn = syscall6(__NR_accept, server, 0, 0, 0, 0, 0) as u64;
    let (r, w) = guest::pipe(0);
    guest::write(w, b"by path");
    send(client, b"z", &rights(r));
    recv(conn, &mut buf, &mut control, 0);
    let got = guest::read(control[2] & 0xffff_ffff, &mut buf);
    println!("connected: it reads {:?}", core::str::from_utf8(&buf[..got.max(0) as usize]));
    send(conn, b"w", &[]);
    let (n, len, _) = recv(client, &mut buf, &mut control, 0);
    let cred = control[1] >> 32 == SCM_CREDENTIALS as u64;
    println!(
        "SO_PASSCRED before connect: {n} byte, {len} bytes of control, SCM_CREDENTIALS {cred}"
    );
    // Its file opens as nothing (ENXIO, where it opened as an empty file).
    println!("its file opens: {}", guest::open(c"data/sock", O_RDONLY));
    guest::syscall3(__NR_unlinkat, AT_FDCWD as u64, c"data/sock".as_ptr() as u64, 0);
    // A path that is there with no name to make: in use, as any file there.
    addr[2..9].copy_from_slice(b"data/.\0");
    let taken = syscall6(__NR_bind, socket(), at, 16, 0, 0, 0);
    println!("bind to data/.: EADDRINUSE {}", -taken == EADDRINUSE as i64);

    // With SO_PASSCRED, the sender's credentials: its pid, uid, and gid.
    syscall6(__NR_setsockopt, b, level, name, &raw const one as u64, 4, 0);
    send(a, b"y", &[]);
    let (n, len, _) = recv(b, &mut buf, &mut control, 0);
    let me = guest::syscall3(__NR_getpid, 0, 0, 0) as u64;
    println!(
        "with SO_PASSCRED: {n} byte, {len} bytes of control, SCM_CREDENTIALS {}, pid mine {}",
        control[1] >> 32 == SCM_CREDENTIALS as u64,
        control[2] & 0xffff_ffff == me
    );

    // No room for the fd: dropped, MSG_CTRUNC.
    let (c, d) = pair(SOCK_STREAM);
    send(c, b"z", &rights(1));
    let (n, len, flags) = recv(d, &mut buf, &mut [], 0);
    println!("no room: {n} byte, {len} of control, MSG_CTRUNC {}", flags == MSG_CTRUNC as u64);

    // A seqpacket read takes one message; one longer than the buffer loses
    // the rest.
    let (e, f) = pair(SOCK_SEQPACKET);
    send(e, b"ab", &[]);
    send(e, b"cd", &[]);
    send(e, b"efgh", &[]);
    let mut small = [0u8; 2];
    let mut reads = [0i64; 4];
    for r in &mut reads {
        *r = recv(f, &mut small, &mut [], MSG_DONTWAIT).0;
    }
    println!("seqpacket reads: {reads:?}");

    // A control message longer than its buffer is EINVAL; with
    // MSG_NOSIGNAL, a peer gone is EPIPE, and no SIGPIPE ends this.
    let huge = [u64::MAX, SOL_SOCKET as u64 | (SCM_RIGHTS as u64) << 32];
    let bad = send(e, b"x", &huge);
    guest::close(f);
    let (x, nosig) = (b"x".as_ptr() as u64, MSG_NOSIGNAL as u64);
    let gone = syscall6(__NR_sendto, e, x, 1, nosig, 0, 0);
    println!(
        "huge cmsg_len: EINVAL {}; peer gone: EPIPE {}",
        -bad == EINVAL as i64,
        -gone == EPIPE as i64
    );

    // SO_PEERCRED: the peer's ids, on a socketpair our own (dbus-daemon
    // reads the client's pid and uid by it).
    let (a, _b) = pair(SOCK_STREAM);
    let mut cred = [0u32; 3];
    let mut len = size_of_val(&cred) as u32;
    let (cred_at, len_at) = (cred.as_mut_ptr() as u64, &raw mut len as u64);
    syscall6(__NR_getsockopt, a, SOL_SOCKET as u64, SO_PEERCRED as u64, cred_at, len_at, 0);
    let pid = syscall6(__NR_getpid, 0, 0, 0, 0, 0, 0) as u32;
    let uid = syscall6(__NR_getuid, 0, 0, 0, 0, 0, 0) as u32;
    println!("SO_PEERCRED: our pid {}, our uid {}", cred[0] == pid, cred[1] == uid);

    // getresuid and getgroups write their ids, and nothing past them.
    let mut ids = [u32::MAX; 4];
    let at = ids.as_mut_ptr() as u64;
    syscall6(__NR_getresuid, at, at + 4, at + 8, 0, 0, 0);
    let mut groups = [u32::MAX; 65];
    let n = syscall6(__NR_getgroups, 64, groups.as_mut_ptr() as u64, 0, 0, 0, 0) as usize;
    let written = groups[..n].iter().all(|&g| g != u32::MAX);
    println!("getresuid: {} {}", ids[..3] == [uid; 3], ids[3] == u32::MAX);
    println!("getgroups: {} {}", written, groups[n] == u32::MAX);
    // An abstract name (a leading NUL) no one bound refuses, as Linux's, so
    // libxcb tries the X server's path next.
    let mut abs = [0u8; 12];
    abs[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    abs[3..10].copy_from_slice(b"nobody1");
    let s = guest::syscall3(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0) as u64;
    let r = guest::syscall3(__NR_connect, s, abs.as_ptr() as u64, abs.len() as u64);
    guest::println!("abstract, unbound: ECONNREFUSED {}", -r == ECONNREFUSED as i64);
    // Binding one succeeds, once: systemd 245's NSS module binds one as a
    // lock in a group lookup (useradd), and glibc aborts if the bind fails.
    let d = guest::syscall3(__NR_socket, AF_UNIX as u64, SOCK_DGRAM as u64, 0) as u64;
    // Named by the pid, as systemd's, so runs at once on a host don't meet.
    let mut lock = [0u8; 19];
    lock[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    lock[3..11].copy_from_slice(b"pbox-nss");
    lock[11..].copy_from_slice(&(guest::syscall3(__NR_getpid, 0, 0, 0) as u64).to_le_bytes());
    let bind = |fd: u64| guest::syscall3(__NR_bind, fd, lock.as_ptr() as u64, lock.len() as u64);
    let d2 = guest::syscall3(__NR_socket, AF_UNIX as u64, SOCK_DGRAM as u64, 0) as u64;
    let (first, again) = (bind(d), bind(d2));
    let mut name = [0u8; 32];
    let mut len = name.len() as u32;
    let (name_at, len_at) = (name.as_mut_ptr() as u64, &raw mut len as u64);
    guest::syscall3(__NR_getsockname, d, name_at, len_at);
    let named = name[..len as usize] == lock;
    guest::println!("abstract, bind: {first}, again EADDRINUSE {}", -again == EADDRINUSE as i64);
    guest::println!("abstract, its name: {named}");
    // Its name goes with it: a listener binds it next, and a connect to
    // the name reaches the listener.
    guest::close(d);
    let server = guest::syscall3(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0) as u64;
    let rebound = bind(server);
    guest::syscall3(__NR_listen, server, 1, 0);
    let client = guest::syscall3(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0) as u64;
    let r = guest::syscall3(__NR_connect, client, lock.as_ptr() as u64, lock.len() as u64);
    let conn = guest::syscall3(__NR_accept, server, 0, 0) as u64;
    send(client, b"ab", &[]);
    let mut two = [0u8; 2];
    let (read, ..) = recv(conn, &mut two, &mut [], 0);
    guest::println!("abstract, rebound {rebound}, connect {r}, read {read}");
    for fd in [d2, server, client, conn] {
        guest::close(fd);
    }
    // An AF_UNSPEC address (zeroed) is no Unix one: EINVAL.
    let unspec = [0u8; 16];
    let r = guest::syscall3(__NR_connect, s, unspec.as_ptr() as u64, 16);
    guest::println!("AF_UNSPEC: EINVAL {}", -r == EINVAL as i64);

    // A read goes through a message passing files and stops after it, a
    // peek as far.
    let (g, h) = pair(SOCK_STREAM);
    let (r, _w) = guest::pipe(0);
    send(g, b"ab", &[]);
    send(g, b"cd", &rights(r));
    send(g, b"ef", &[]);
    let mut eight = [0u8; 8];
    let (peeked, ..) = recv(h, &mut eight, &mut [], MSG_PEEK);
    let (read, with, _) = recv(h, &mut eight, &mut control, 0);
    let (rest, ..) = recv(h, &mut eight, &mut control, 0);
    println!("files between: peek {peeked}, read {read} with {with} bytes of control, then {rest}");

    // A writer of seqpacket messages larger than the room left (more than
    // PIPE_BUF of it free) waits, and goes on as each read makes room.
    static BIG: [u8; 10000] = [7; 10000];
    let (s, t) = pair(SOCK_SEQPACKET);
    let child = guest::fork();
    if child == 0 {
        (0..30).for_each(|_| _ = send(s, &BIG, &[]));
        guest::exit(0);
    }
    let mut got = [0u8; 10000];
    let total: i64 = (0..30).map(|_| recv(t, &mut got, &mut [], 0).0).sum();
    guest::wait(child);
    println!("seqpacket messages past the room: {total} bytes read");

    // Datagrams (Postfix's master and postlogd, syslog's /dev/log): to the
    // socket bound at a path, by sendto or once connected; a read takes
    // one, what doesn't fit dropped; none there, EAGAIN. To a path with no
    // datagram socket bound, refused (a stream's, EPROTOTYPE); with no
    // address and no peer, ENOTCONN, as is its getpeername. It polls
    // writable.
    let dgram = || syscall6(__NR_socket, AF_UNIX as u64, SOCK_DGRAM as u64, 0, 0, 0, 0) as u64;
    addr[2..12].copy_from_slice(b"data/dgrm\0");
    let at = addr.as_ptr() as u64;
    let (d, c) = (dgram(), dgram());
    syscall6(__NR_bind, d, at, 16, 0, 0, 0);
    let mut name = [0u8; 16];
    let mut len = name.len() as u32;
    let (n, l) = (name.as_mut_ptr() as u64, &raw mut len as u64);
    let unpeered = syscall6(__NR_getpeername, d, n, l, 0, 0, 0);
    println!("datagram getpeername, not connected: ENOTCONN {}", -unpeered == ENOTCONN as i64);
    let to = syscall6(__NR_sendto, c, b"one".as_ptr() as u64, 3, 0, at, 16);
    let connected = syscall6(__NR_connect, c, at, 16, 0, 0, 0);
    let sent = syscall6(__NR_sendto, c, b"twotwo".as_ptr() as u64, 6, 0, 0, 0);
    let mut four = [0u8; 4];
    let (b4, n4) = (four.as_mut_ptr() as u64, four.len() as u64);
    let first = syscall6(__NR_recvfrom, d, b4, n4, MSG_DONTWAIT as u64, 0, 0);
    let second = syscall6(__NR_recvfrom, d, b4, n4, MSG_DONTWAIT as u64, 0, 0);
    let none = syscall6(__NR_recvfrom, d, b4, n4, MSG_DONTWAIT as u64, 0, 0);
    println!("datagrams: sendto {to}, connect {connected}, send {sent}; read {first}, {second}");
    println!("then EAGAIN {}; it reads {:?}", -none == EAGAIN as i64, core::str::from_utf8(&four));
    let mut p = [c as u32 as u64 | ((POLLIN | POLLOUT) as u64) << 32];
    guest::syscall3(__NR_poll, p.as_mut_ptr() as u64, 1, 0);
    let stream = socket();
    addr[2..12].copy_from_slice(b"data/strm\0");
    syscall6(__NR_bind, stream, at, 16, 0, 0, 0);
    let refused = syscall6(__NR_sendto, dgram(), b"x".as_ptr() as u64, 1, 0, at, 16);
    let alone = syscall6(__NR_sendto, dgram(), b"x".as_ptr() as u64, 1, 0, 0, 0);
    println!(
        "polls {}; to a stream EPROTOTYPE {}; no peer ENOTCONN {}",
        p[0] >> 48,
        -refused == EPROTOTYPE as i64,
        -alone == ENOTCONN as i64
    );

    // Waits: a blocked receive woken by a send from another process, a
    // poller woken by one, and a sender to a full receiver going on as it
    // reads (Linux's queue holds 10 datagrams, ours 64 KiB of them: both
    // block a sender of 100 of 1,000 bytes).
    let kilo = [7u8; 1000];
    if guest::fork() == 0 {
        for _ in 0..100 {
            syscall6(__NR_sendto, c, kilo.as_ptr() as u64, 1000, 0, 0, 0);
        }
        guest::exit(0);
    }
    let mut p = [d as u32 as u64 | (POLLIN as u64) << 32];
    let polled = guest::syscall3(__NR_poll, p.as_mut_ptr() as u64, 1, u64::MAX);
    let mut got = 0;
    for _ in 0..100 {
        got += syscall6(__NR_recvfrom, d, four.as_mut_ptr() as u64, 4, 0, 0, 0);
    }
    guest::wait(-1);
    println!("waited: poll {polled}, then 100 reads of {got} bytes");

    // Shut for writing, a socket still receives, and its read of none is
    // still EAGAIN; a sender shut for writing sends no more (EPIPE, and no
    // SIGPIPE).
    addr[2..12].copy_from_slice(b"data/dgrm\0");
    let e = dgram();
    syscall6(__NR_shutdown, d, SHUT_WR as u64, 0, 0, 0, 0);
    let none = syscall6(__NR_recvfrom, d, b4, n4, MSG_DONTWAIT as u64, 0, 0);
    let sent = syscall6(__NR_sendto, e, b"x".as_ptr() as u64, 1, 0, at, 16);
    let read = syscall6(__NR_recvfrom, d, b4, n4, MSG_DONTWAIT as u64, 0, 0);
    syscall6(__NR_shutdown, e, SHUT_WR as u64, 0, 0, 0, 0);
    let shut = syscall6(__NR_sendto, e, b"x".as_ptr() as u64, 1, 0, at, 16);
    println!("receiver shut for writing: read {none}, sent {sent}, read {read}");
    println!("sender shut for writing: sends {shut}");

    // Shut for reading, it takes no more (Linux's EPIPE, ours ECONNREFUSED).
    syscall6(__NR_shutdown, d, SHUT_RD as u64, 0, 0, 0, 0);
    let shut = syscall6(__NR_sendto, c, b"x".as_ptr() as u64, 1, MSG_NOSIGNAL as u64, 0, 0);
    println!("to one shut for reading: fails {}", shut < 0);
    for path in [c"data/dgrm", c"data/strm"] {
        guest::syscall3(__NR_unlinkat, AT_FDCWD as u64, path.as_ptr() as u64, 0);
    }

    // A stream shut for writing takes no sendfile: EPIPE, not a wait
    // (SIGPIPE ignored, as the writer's would end).
    guest::sigaction(SIGPIPE, 1, 0); // SIG_IGN
    let (s, _peer) = pair(SOCK_STREAM);
    syscall6(__NR_shutdown, s, SHUT_WR as u64, 0, 0, 0, 0);
    let file = guest::open(c"data/hello.txt", O_RDONLY) as u64;
    let sent = syscall6(__NR_sendfile, s, file, 0, 4, 0, 0);
    println!("sendfile to one shut for writing: EPIPE {}", -sent == EPIPE as i64);
    names();
    shut_wakes();
    0
}

/// A socket's name follows its socket wherever the name goes (renamed,
/// linked, its first name gone), and once the socket is closed a connect
/// to the name is refused, the name still there.
fn names() {
    let socket = || syscall6(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0, 0, 0, 0) as u64;
    let addr = |path: &[u8]| {
        let mut a = [0u8; 16];
        a[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
        a[2..2 + path.len()].copy_from_slice(path);
        a
    };
    let connect = |path: &[u8]| {
        let (c, a) = (socket(), addr(path));
        let r = syscall6(__NR_connect, c, a.as_ptr() as u64, 16, 0, 0, 0);
        guest::close(c);
        r
    };
    let at = AT_FDCWD as u64;
    let two = |nr, from: &core::ffi::CStr, to: &core::ffi::CStr| {
        let (from, to) = (from.as_ptr() as u64, to.as_ptr() as u64);
        syscall6(nr, at, from, at, to, 0, 0)
    };
    let server = socket();
    let a = addr(b"data/n1");
    syscall6(__NR_bind, server, a.as_ptr() as u64, 16, 0, 0, 0);
    syscall6(__NR_listen, server, 8, 0, 0, 0, 0);
    two(__NR_renameat, c"data/n1", c"data/n2");
    let renamed = connect(b"data/n2");
    two(__NR_linkat, c"data/n2", c"data/n3");
    guest::syscall3(__NR_unlinkat, at, c"data/n2".as_ptr() as u64, 0);
    let linked = connect(b"data/n3");
    guest::close(server);
    let closed = connect(b"data/n3");
    let there = guest::stat(c"data/n3", 0).is_ok();
    println!("a name renamed {renamed}, linked {linked}; closed {closed}, the name there {there}");
    guest::syscall3(__NR_unlinkat, at, c"data/n3".as_ptr() as u64, 0);
}

/// The socket a thread waits in, and what its call returned (1: not yet).
static SOCKET: AtomicU64 = AtomicU64::new(0);
static RETURNED: AtomicI64 = AtomicI64::new(1);
/// A stack for each, as a thread never woken keeps its own.
static mut STACKS: [[u64; 2048]; 2] = [[0; 2048]; 2];

extern "C" fn reader() {
    let mut byte = [0u8; 1];
    let fd = SOCKET.load(SeqCst);
    RETURNED.store(syscall6(__NR_recvfrom, fd, byte.as_mut_ptr() as u64, 1, 0, 0, 0), SeqCst);
}

extern "C" fn writer() {
    let (fd, flags) = (SOCKET.load(SeqCst), MSG_NOSIGNAL as u64);
    RETURNED.store(syscall6(__NR_sendto, fd, b"x".as_ptr() as u64, 1, flags, 0, 0), SeqCst);
}

/// What a thread blocked in `call` on `fd` returns once this thread shuts
/// `fd` for `how`.
fn shut_while_blocked(fd: u64, how: u32, call: extern "C" fn(), stack: usize) -> i64 {
    SOCKET.store(fd, SeqCst);
    RETURNED.store(1, SeqCst);
    guest::thread(unsafe { &raw mut STACKS[stack] }, call);
    let ten_ms = [0u64, 10_000_000];
    syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    syscall6(__NR_shutdown, fd, how as u64, 0, 0, 0, 0);
    // A second at most: a thread never woken is a failure, not a hang.
    for _ in 0..100 {
        if RETURNED.load(SeqCst) != 1 {
            break;
        }
        syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    }
    RETURNED.load(SeqCst)
}

/// A stream shut while a thread waits in it wakes the thread: a reader
/// for reading reads nothing, and a writer for writing, the pipe full,
/// is EPIPE.
fn shut_wakes() {
    let (a, _b) = pair(SOCK_STREAM);
    let read = shut_while_blocked(a, SHUT_RD, reader, 0);
    let (c, _d) = pair(SOCK_STREAM);
    let chunk = [0u8; 4096];
    let (p, n, flags) = (chunk.as_ptr() as u64, chunk.len() as u64, MSG_DONTWAIT as u64);
    while syscall6(__NR_sendto, c, p, n, flags, 0, 0) > 0 {}
    let written = shut_while_blocked(c, SHUT_WR, writer, 1);
    println!(
        "shut while waiting: a reader reads {read}, a writer EPIPE {}",
        -written == EPIPE as i64
    );
}
