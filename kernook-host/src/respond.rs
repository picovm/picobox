//! Responding to a guest's calls live, the VMM's other half: what comes in
//! from outside, stdin (a `Source`'s) and the network (`Net`, the VM's
//! host sockets), with the host's time. A journal records these responses
//! by wrapping a `Live` host, and a replay gives them in its place.
//! by path (kernook-vmm/fuzz).
//!
//! The network, at the socket level: the guest's dialed channels are host
//! sockets here, which we use on its behalf (the calls: docs/vmm.md's table).
//! The host's TCP/IP does the protocol, and the host socket's buffers hold
//! what is sent and what came; the guest keeps the sockets' state as
//! programs see it. The kernel is ours and makes its calls right; the
//! sockaddrs it gives go to the host's calls where `outside` says (the
//! host's own addresses only at the gateway; a datagram's sendto's as its
//! program gave it, which the host's Linux checks as the program's own
//! would), only DIAL's family otherwise ours to check: an internet
//! socket; where else they go is the host network's to say, as for a
//! container.

use kernook_abi::*;
use kernook_vmm::{Call, Host, Then, outside};
use std::collections::BTreeMap;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// The host's time, in ns since 1970: what responses that bring something
/// from outside carry (stdin's RECV's by `Source::now`), and what
/// a live environment's or a run's clock catches up to when input comes
/// (see the kernel's time.rs).
pub fn host_time() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| d.as_nanos() as u64)
}

/// Where a live host's output goes and its stdin comes from, and when.
pub trait Source {
    /// What the guest sends out on `channel` (`Host::output`).
    fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()>;
    /// Read stdin, at most `buf`'s length (the RECV's `arg`), for a RECV
    /// of it: 0 at its end (at once for a run with none). A source with an
    /// `stdin_fd` responds at once, `WouldBlock` for nothing yet, which the
    /// guest then awaits in a WAIT; one without blocks (the VM waits).
    /// `None` is nothing yet too, and the VM stops once that response is given
    /// (`Ran::Paused`).
    fn stdin(&mut self, _buf: &mut [u8]) -> io::Result<Option<usize>> {
        Ok(Some(0))
    }
    /// What a WAIT awaiting STDIN polls: an fd readable once `stdin` would
    /// not be `WouldBlock` (-1 for a source whose `stdin` never is).
    fn stdin_fd(&self) -> i32 {
        -1
    }
    /// When the input just read came, in ns since 1970, or 0 for no real
    /// time: the guest's wall clock catches up to it (a live environment's
    /// clock moves on between commands, as real time does).
    fn now(&mut self) -> io::Result<u64> {
        Ok(host_time())
    }
    /// A response is being given (all of them, stdin's or not): a live
    /// environment counts them, its journal position (`env::Server`).
    fn responded(&mut self) {}
}

/// A live host: `source`'s output and stdin, `net`, the VM's sockets
/// (none in a new one: in a branch's or a restored VM, a call on a channel
/// dialed before is ECONNRESET), and `give_back`, how long a WAIT idles
/// before the host cuts it short for the guest's free memory (None:
/// never; docs/memory.md).
pub struct Live<S> {
    pub source: S,
    pub net: Net,
    pub give_back: Option<Duration>,
}

/// Frames (32 MiB) a give-back waits for: a step that frees less doesn't
/// cost an idle VM one.
pub const KEEP: u32 = 8192;

impl<S> Live<S> {
    /// Giving back after 10 s idle, the least the design allows: a model's turn
    /// is seconds (Crab's median 3.34 s), so the next command finds its
    /// pages whole (giving back splits the host's 2 MiB pages: a 300 MiB
    /// toucher after 3 s idle took 275 ms, 147 with none), and memory still
    /// goes back soonest (the same 34 MB held after).
    pub fn new(source: S) -> Self {
        Live { source, net: Net::default(), give_back: Some(Duration::from_secs(10)) }
    }
}

impl<S: Source> Host for Live<S> {
    fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.source.output(channel, bytes)
    }

    /// A RECV of stdin, read by `stdin` (which may stop the VM), with the
    /// time from `now`; the rest from `net`, a WAIT polling `stdin_fd` for
    /// STDIN, cut short to `give_back` once at least `KEEP` frames were
    /// freed: if nothing came by then, the guest gives back.
    fn respond(&mut self, mut call: Call, response: &mut [u8]) -> io::Result<(usize, Then)> {
        self.source.responded();
        if let Call::Wait { timeout, freed, .. } = &mut call
            && let Some(idle) = self.give_back.map(|idle| idle.as_nanos() as u64)
            && *freed >= KEEP
            && *timeout > idle
        {
            *timeout = idle;
        }
        let Call::Stdin(most) = call else {
            return Ok((self.net.respond(call, response, self.source.stdin_fd()), Then::Run));
        };
        // Read into a buffer of ours, then copied: a pipe's read straight
        // into guest memory took 9% longer than the copy (the measurements).
        let mut bytes = [0; MAX_RECV];
        let mut none_yet = || {
            write_response(response, -libc::EAGAIN as i64, 0);
            RESPONSE_HEAD
        };
        let n = match self.source.stdin(&mut bytes[..most]) {
            Ok(Some(n)) => n,
            Ok(None) => return Ok((none_yet(), Then::Stop)),
            // A source with nothing to poll (`stdin_fd`) has no "none yet" else.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && self.source.stdin_fd() >= 0 => {
                return Ok((none_yet(), Then::Run));
            }
            Err(e) => return Err(e),
        };
        response[RESPONSE_HEAD..][..n].copy_from_slice(&bytes[..n]);
        write_response(response, n as i64, self.source.now()?);
        Ok((RESPONSE_HEAD + n, Then::Run))
    }
}

/// A guest's host sockets, by the channel the guest dialed. They reach
/// wherever the host's do, but the host's own addresses (`outside`).
#[derive(Default)]
pub struct Net {
    channels: BTreeMap<u32, Dialed>,
    /// Where the guest's listeners are on the host, if anywhere: the
    /// address `nook run -d --addr` gave, in 127/8 (none: its servers are
    /// its own, a listen's DIAL EACCES).
    pub listen_at: Option<Ipv4Addr>,
}

/// A dialed channel: its socket; an epoll of it alone, edge-triggered,
/// readable once something came since a WAIT's response last had EDGE for it
/// (a poll, level-triggered, can't see more bytes come to a socket
/// readable already); and what it is.
struct Dialed {
    socket: OwnedFd,
    edges: OwnedFd,
    kind: Kind,
}

/// The most host listeners a VM holds: a guest's listen past them is
/// EMFILE, so it can't take the host's ports without end.
pub const MAX_LISTENERS: usize = 64;

/// A dialed channel's socket: a stream's; a datagram one's, whose RECVs
/// bring the sender; or a listener's, whose RECVs accept.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Stream,
    Datagram,
    Listener,
}

impl Net {
    /// On `channel`, a TCP connection to the sockaddr `at`, going on in
    /// the background, or a datagram socket of `at`'s family and of
    /// `protocol` (UDP's 0, or ICMP's), whose sends name where to (the host
    /// binds it at its first); and its edges' epoll.
    fn dial(
        &mut self,
        channel: u32,
        datagram: bool,
        protocol: i32,
        family: i32,
        at: &[u8],
    ) -> Result<(), i64> {
        let ty = if datagram { libc::SOCK_DGRAM } else { libc::SOCK_STREAM };
        let flags = ty | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let fd = os(unsafe { libc::socket(family, flags, protocol) })?;
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        let e = if datagram { 0 } else { connect(fd, at) };
        if e != 0 && e != -libc::EINPROGRESS as i64 {
            return Err(e);
        }
        self.watch(channel, socket, if datagram { Kind::Datagram } else { Kind::Stream })
    }

    /// On `channel`, a TCP listener at the sockaddr_in `at`'s port, on
    /// `listen_at` (the kernel's 127.0.0.1 replaced), non-blocking: a RECV
    /// accepts. SO_REUSEADDR, as servers set it, so a guest's server
    /// listening again binds past its old connections' TIME_WAIT.
    fn listen(&mut self, channel: u32, at: &[u8]) -> Result<(), i64> {
        let address = self.listen_at.ok_or(-libc::EACCES as i64)?;
        let mut at = at.to_vec();
        at[4..8].copy_from_slice(&address.octets());
        let listeners = self.channels.values().filter(|d| d.kind == Kind::Listener).count();
        if listeners == MAX_LISTENERS {
            return Err(-libc::EMFILE as i64);
        }
        let ty = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let socket = unsafe { OwnedFd::from_raw_fd(os(libc::socket(libc::AF_INET, ty, 0))?) };
        let fd = socket.as_raw_fd();
        let on: i32 = 1;
        let (level, name, len) = (libc::SOL_SOCKET, libc::SO_REUSEADDR, size_of::<i32>() as _);
        os(unsafe { libc::setsockopt(fd, level, name, (&raw const on).cast(), len) })?;
        os(unsafe { libc::bind(fd, at.as_ptr().cast(), at.len() as libc::socklen_t) })?;
        os(unsafe { libc::listen(fd, libc::SOMAXCONN) })?;
        self.watch(channel, socket, Kind::Listener)
    }

    /// A connection waiting on the listener `fd`, taken on `channel`: the
    /// result (the channel, or -EAGAIN for none yet), and the peer's
    /// sockaddr in SOCKADDR_IN6_SIZE bytes of `out`.
    fn accept(&mut self, fd: i32, channel: u32, out: &mut [u8]) -> (i64, usize) {
        let mut len = SOCKADDR_IN6_SIZE as libc::socklen_t;
        let flags = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let accepted = unsafe { libc::accept4(fd, out.as_mut_ptr().cast(), &mut len, flags) };
        let watched = os(accepted).and_then(|conn| {
            let socket = unsafe { OwnedFd::from_raw_fd(conn) };
            self.watch(channel, socket, Kind::Stream)
        });
        match watched {
            Ok(()) => (channel as i64, SOCKADDR_IN6_SIZE),
            Err(e) => (e, 0),
        }
    }

    /// `socket` on `channel`, with its edges' epoll.
    fn watch(&mut self, channel: u32, socket: OwnedFd, kind: Kind) -> Result<(), i64> {
        let epoll = os(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
        let edges = unsafe { OwnedFd::from_raw_fd(epoll) };
        let both = (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET) as u32;
        let mut event = libc::epoll_event { events: both, u64: 0 };
        let fd = socket.as_raw_fd();
        os(unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, fd, &mut event) })?;
        self.channels.insert(channel, Dialed { socket, edges, kind });
        Ok(())
    }

    /// Serve a DIAL, a SEND or RECV on a dialed channel (a listener's RECV
    /// accepts), a WAIT, or a HANGUP, the response in `response`; returns
    /// its length. Responses that bring something from outside (a WAIT, a
    /// RECV that isn't -errno) carry the host's time, the rest 0.
    /// A WAIT polls `stdin` (`Source::stdin_fd`) for STDIN.
    pub(crate) fn respond(&mut self, call: Call, response: &mut [u8], stdin: i32) -> usize {
        let out = &mut response[RESPONSE_HEAD..];
        let (wait, recv_) = (matches!(call, Call::Wait { .. }), matches!(call, Call::Recv { .. }));
        let reset = (-libc::ECONNRESET as i64, 0);
        let (result, extra) = match call {
            Call::Dial { channel, datagram, protocol, family, at } => {
                (self.dial(channel, datagram, protocol, family, at).err().unwrap_or(0), 0)
            }
            Call::Listen { channel, at } => (self.listen(channel, at).err().unwrap_or(0), 0),
            Call::Wait { timeout, listed, .. } => self.wait(timeout, listed, out, stdin),
            Call::Hangup { channel, how: HANGUP_CLOSE } => {
                self.channels.remove(&channel);
                (0, 0)
            }
            Call::DialAgain { channel, at } => {
                self.dialed(channel).map_or(reset, |(fd, _)| (connect_again(fd, at), 0))
            }
            Call::Send { channel, to, bytes } => {
                self.dialed(channel).map_or(reset, |(fd, _)| (send(fd, to, bytes), 0))
            }
            Call::Recv { channel, most, peek } => match self.dialed(channel) {
                Some((fd, Kind::Listener)) => self.accept(fd, most as u32, out),
                Some((fd, kind)) => recv(fd, kind == Kind::Datagram, most, peek, out),
                None => reset,
            },
            Call::Hangup { channel, how } => self.dialed(channel).map_or(reset, |(fd, _)| {
                (check(unsafe { libc::shutdown(fd, how as i32) } as _), 0)
            }),
            _ => unreachable!("a call `Vm::run` responds to itself"),
        };
        let outside = wait || recv_ && result >= 0;
        write_response(response, result, if outside { host_time() } else { 0 });
        RESPONSE_HEAD + extra
    }

    /// `channel`'s socket and what it is, if dialed.
    fn dialed(&self, channel: u32) -> Option<(i32, Kind)> {
        self.channels.get(&channel).map(|dialed| (dialed.socket.as_raw_fd(), dialed.kind))
    }

    /// Wait until one of the channels listed has an event it awaits, or the
    /// timeout passes: the ns that passed, and each one's events.
    fn wait(&self, timeout: u64, listed: &[[u8; 8]], out: &mut [u8], stdin: i32) -> (i64, usize) {
        // Two each: the socket, for the POLL* events awaited (EDGE, past
        // them, cut off), and its edges' epoll, for EDGE.
        let pollfd = |fd, events| libc::pollfd { fd, events, revents: 0 };
        let mut fds: Vec<[libc::pollfd; 2]> = (listed.iter())
            .map(|entry| {
                let [channel, events] = read_head::<[u32; 2]>(entry);
                // A channel gone is -1, which poll skips: its response below.
                let (socket, edges) = if channel == STDIN {
                    (stdin, -1) // no edges
                } else {
                    let fds =
                        |dialed: &Dialed| (dialed.socket.as_raw_fd(), dialed.edges.as_raw_fd());
                    self.channels.get(&channel).map_or((-1, -1), fds)
                };
                // Awaiting only an edge, its socket's hangup is no response.
                let socket = if events as i16 == 0 { -1 } else { socket };
                let edge = if events & EDGE != 0 { libc::POLLIN } else { 0 };
                [pollfd(socket, events as i16), pollfd(edges, edge)]
            })
            .collect();
        // (A channel awaiting only an edge has a socket of -1 too.)
        let gone = |[socket, edges]: &[libc::pollfd; 2]| socket.fd < 0 && edges.fd < 0;
        let any_gone = fds.iter().any(gone);
        let ms = match timeout {
            _ if any_gone => 0,
            FOREVER => -1,
            _ => timeout.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
        };
        let start = Instant::now();
        let all = fds.as_flattened_mut();
        // A signal to the host (EINTR) waits again for the time left: an
        // answer early with nothing ready is the guest's cue to give back.
        let n = loop {
            let passed = start.elapsed().as_millis().min(i32::MAX as u128) as i32;
            let left = if ms < 0 { ms } else { (ms - passed).max(0) };
            let n = unsafe { libc::poll(all.as_mut_ptr(), all.len() as libc::nfds_t, left) };
            if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break n;
            }
        };
        // Timed out: exactly the timeout passed, as far as the guest knows.
        let waited = match n {
            0 if !any_gone => timeout,
            _ => (start.elapsed().as_nanos() as u64).min(timeout),
        };
        for (o, pair) in out.as_chunks_mut::<4>().0.iter_mut().zip(&fds) {
            let [socket, edges] = pair;
            // A channel gone (EDGE too), or with an error or a hangup, is
            // ready for what it awaits: for its reader or writer to find;
            // the error and hangup said too (a refused connect's poll is
            // POLLOUT|POLLERR|POLLHUP: Rust's connect_timeout looks for them).
            let (gone, edge) = (gone(pair), edges.revents != 0);
            let failed = gone || socket.revents & (libc::POLLERR | libc::POLLHUP) != 0;
            let revents = socket.revents | if failed { socket.events } else { 0 };
            // Gone says so (POLLNVAL, which no socket of ours gives: a
            // POLLHUP is passed on): the kernel takes its EDGE, the reset, once.
            let revents = revents | if gone { libc::POLLNVAL } else { 0 };
            if edge {
                // Taken: the epoll is readable again at the next edge.
                let mut event = libc::epoll_event { events: 0, u64: 0 };
                unsafe { libc::epoll_wait(edges.fd, &mut event, 1, 0) };
            }
            let edge = edge || gone && edges.events != 0;
            *o = (revents as u16 as u32 | if edge { EDGE } else { 0 }).to_le_bytes();
        }
        (waited.min(i64::MAX as u64) as i64, fds.len() * 4)
    }
}

/// A syscall's return value, or its error as a response's result.
fn os(ret: i32) -> Result<i32, i64> {
    if ret < 0 { Err(check(ret as isize)) } else { Ok(ret) }
}

/// A syscall's return value as a response's result: a count, or -errno.
fn check(ret: isize) -> i64 {
    if ret < 0 { -io::Error::last_os_error().raw_os_error().unwrap() as i64 } else { ret as i64 }
}

/// Connect `fd` to the sockaddr `at` (where `outside` says), or ask again
/// how its connect goes: Linux's answer, as the program's own repeated
/// connect would get it.
fn connect(fd: i32, at: &[u8]) -> i64 {
    let Some(at) = outside(at) else { return -libc::EPERM as i64 };
    check(unsafe { libc::connect(fd, at.as_ptr().cast(), at.len() as libc::socklen_t) } as _)
}

/// Linux's TCP state of a socket closed (include/net/tcp_states.h).
const TCP_CLOSE: u8 = 7;

/// How `fd`'s connect goes, asked again: the repeated connect's answer,
/// but for a connection reset since the peer acknowledged its SYN
/// (TCP_INFO: closed, and bytes acked; a refused one has none), which is
/// done, its bytes and the reset left for the reads, as a program asking
/// when it was done would have found it; a connect() again disconnects a
/// reset socket, dropping what came.
fn connect_again(fd: i32, at: &[u8]) -> i64 {
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
    let (level, name, out) = (libc::IPPROTO_TCP, libc::TCP_INFO, (&raw mut info).cast());
    let got = unsafe { libc::getsockopt(fd, level, name, out, &mut len) };
    let reset = got == 0 && info.tcpi_state == TCP_CLOSE && info.tcpi_bytes_acked > 0;
    if reset { 0 } else { connect(fd, at) }
}

/// Bytes to a stream's peer, or a datagram to the sockaddr before them
/// (where `outside` says; a stream's none): what the socket takes now.
fn send(fd: i32, to: &[u8], bytes: &[u8]) -> i64 {
    let Some(to) = outside(to) else { return -libc::EPERM as i64 };
    let to_len = to.len();
    let (bytes, len, flags) = (bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL);
    check(unsafe {
        libc::sendto(fd, bytes, len, flags, to.as_ptr().cast(), to_len as libc::socklen_t)
    })
}

/// Up to `max` of what came (with MSG_PEEK in `flags`, left for the
/// next), and a datagram's sender before it, its sockaddr in
/// SOCKADDR_IN6_SIZE bytes: the result, and the response's data length.
fn recv(fd: i32, datagram: bool, max: usize, flags: i32, out: &mut [u8]) -> (i64, usize) {
    let sender = if datagram { SOCKADDR_IN6_SIZE } else { 0 };
    let (from, buf) = out.split_at_mut(sender);
    let mut len = sender as libc::socklen_t;
    let (buf, from) = (buf[..max].as_mut_ptr().cast(), from.as_mut_ptr().cast());
    let n = check(unsafe { libc::recvfrom(fd, buf, max, flags, from, &mut len) });
    (n, if n < 0 { 0 } else { sender + n as usize })
}
