//! Host channels: internet sockets' connections, which the VMM dials
//! (picobox-abi), a socket of the host's each, so the host's TCP/IP does
//! the protocol and its buffers hold the bytes both ways. A socket call is
//! a call on its channel, responded to at once.
//!
//! What a syscall found not ready (a poll, or a receive, send, or connect
//! that would block) is kept for its thread while it blocks, and when no
//! thread can run, `poll_host` asks the VMM to wait for what the blocked
//! threads wait on, so only such channels make time pass for real; with
//! none, time jumps as usual.
//!
//! Sections, in order:
//! - Channels: those dialed, as the kernel knows them, and dialing one.
//! - Connections: an internet socket's (`Dialed`), in its phases.
//! - Waiting: what blocked threads await, and the POLL that asks for it.

use crate::pipe::copy_front;
use crate::socket::Received;
use crate::wait::{self, BLOCK, Key, would_block};
use crate::{OneCpu, Result, Unchecked, hypercall};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::Cell;
use core::net::SocketAddr;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::*;
use picobox_abi::{Channel, EDGE, FIRST_DIALED, FOREVER, How, Hypercall, MAX_RECV, MAX_SEND};
use picobox_abi::{DialKind, MAX_CHANNELS, SOCKADDR_IN6_SIZE, inet_addr};
use picobox_abi::{FAMILY_LEN, is_own_addr};

// ## Channels

/// The channels dialed, and CONTROL, by number. They are dense: `dial`
/// takes the lowest free number, and None marks a free one. A POLL lists
/// the channels asked about in this order, each once however many threads
/// (or a poll's fds) await it, so it never outgrows the request area. One
/// POLL serves all a poll's channels (or all the blocked threads'), and
/// each socket's `ready` takes its response, because a POLL is a VM exit,
/// and one per socket was most of what idle Chromes' VM did (their
/// epoll_waits retried over ten sockets each).
static CHANNELS: Unchecked<Vec<Option<Readiness>>> = Unchecked::new(Vec::new());

/// The count of all host channels' edges so far, which numbers each edge.
/// Because the count is shared, a socket's next channel (a connect after a
/// refusal, a datagram's lost one dialed again) never repeats a number its
/// EPOLLET entry saw. A count per channel from 0 would repeat one, and the
/// entry would take the new channel's edge for no edge.
static EDGES: OneCpu<Cell<u64>> = OneCpu(Cell::new(0));

/// A channel's readiness, as the POLLs found it: what the next POLL asks
/// of it, and what the last POLL that asked of it found. What each poller
/// asked lives with that poller (its `Await`, its fd's events).
#[derive(Default)]
struct Readiness {
    /// Its last edge's number (POLL's EDGE; `EDGES`), for EPOLLET. An edge
    /// on a channel that is ready already means new bytes (or room), which
    /// no change in what it is ready for would show.
    edge: u64,
    /// The VMM no longer knows the channel (it is a branch's copy of one),
    /// and the EDGE of its reset was its last edge. After that, every POLL
    /// that awaits its EDGE gets EDGE for it, which leaves `edge` as it is,
    /// so an EPOLLET entry sees the reset only once; `poll_host` leaves the
    /// channel out.
    gone: bool,
    /// The events the next POLL awaits of it, every waiter's together (0:
    /// the next POLL doesn't ask of it).
    asked: u32,
    /// What it was ready for at the last POLL that asked of it.
    ready: u32,
}

/// A host channel the kernel holds, hung up and let go when dropped.
pub struct HostChannel {
    pub(crate) id: Channel,
    /// An error a stream's receive took after bytes, for the next receive
    /// or send.
    error: Cell<Option<u32>>,
}

/// What came on CONTROL and isn't read yet: first its first message, from
/// the boot block; then what each RECV brought, up to `MAX_RECV`, so that
/// init's reads of a message's head and then its payload don't each need
/// a RECV (17 µs a RECV).
static AHEAD: Unchecked<VecDeque<u8>> = Unchecked::new(VecDeque::new());

/// CONTROL's channel, which its reader awaits as a socket's, its first
/// message `first`.
pub fn init(first: Vec<u8>) {
    CHANNELS.get().push(Some(Readiness::default())); // CONTROL is 0
    *AHEAD.get() = first.into();
}

/// Read CONTROL into `out`: what is ahead, or else what the host gives.
/// With nothing yet, it is awaited as a host socket's read is (EAGAIN, or
/// a wait).
pub fn read_control(out: &mut [u8], nonblock: bool) -> Result<usize> {
    let ahead = AHEAD.get();
    // No bytes asked: 0 at once, as Linux's, not a wait for input.
    if out.is_empty() {
        return Ok(0);
    }
    if ahead.is_empty() {
        // The last POLL's POLLIN is used up, whatever this RECV brings;
        // CONTROL is readable again once bytes are ahead or a POLL says so.
        readiness(Channel::CONTROL).ready &= !POLLIN;
        let recv = Hypercall::Recv { channel: Channel::CONTROL, most: MAX_RECV, peek: false };
        let (n, data) = hypercall::call(&recv);
        if n == Err(EAGAIN) {
            wait::await_channel(Channel::CONTROL, POLLIN);
            return Err(would_block(nonblock));
        }
        ahead.extend(&data[..n?]);
    }
    let n = out.len().min(ahead.len());
    copy_front(ahead, &mut out[..n]);
    ahead.drain(..n);
    Ok(n)
}

/// Whether CONTROL can be read now: bytes are ahead, or the last POLL's
/// response said POLLIN and no read has found it empty since. If not, it is
/// awaited. A poll of CONTROL makes no hypercall of its own, so all it knows
/// is that last response.
pub fn control_ready() -> bool {
    let ready = !AHEAD.get().is_empty() || readiness(Channel::CONTROL).ready & POLLIN != 0;
    if !ready {
        wait::await_channel(Channel::CONTROL, POLLIN);
    }
    ready
}

/// Channel `id`'s record in `CHANNELS`.
fn readiness(id: Channel) -> &'static mut Readiness {
    CHANNELS.get()[id.number() as usize].as_mut().unwrap()
}

impl HostChannel {
    /// A connection that the host's listener on this channel accepted, on
    /// a new channel, and its peer; EAGAIN (awaiting one) if none waits.
    /// With no channel free for it (`new_channel` logs it), the connection
    /// is dropped with ENFILE, as one with no fd for it is
    /// (`socket::accept4`), because if it were left queued, the listener
    /// would be readable again at once and a server's poll loop would spin.
    pub fn accept(&self) -> Result<(HostChannel, SocketAddr)> {
        let take = |into| {
            let (accepted, from) = hypercall::call(&Hypercall::Accept { listener: self.id, into });
            if accepted == Err(EAGAIN) {
                wait::await_channel(self.id, POLLIN);
            }
            accepted.map(|_| inet_addr(from).unwrap())
        };
        match new_channel(take) {
            Err(EADDRNOTAVAIL) => {
                let past = Channel::new(PAST_DIALED).unwrap();
                take(past)?;
                let _ = hypercall::call(&Hypercall::Hangup { channel: past, how: How::All });
                Err(ENFILE)
            }
            accepted => accepted,
        }
    }

    /// Whether a connection waits on this listening channel (its response to
    /// the poll's `poll_ready`, which awaits it if not).
    pub fn acceptable(&self) -> bool {
        readiness(self.id).ready & POLLIN != 0
    }

    /// Whether a POLL found the host no longer knows it (POLLNVAL: a
    /// branch's copy's).
    pub fn lost(&self) -> bool {
        readiness(self.id).ready & POLLNVAL != 0
    }
}

impl Drop for HostChannel {
    fn drop(&mut self) {
        let _ = hypercall::call(&Hypercall::Hangup { channel: self.id, how: How::All });
        CHANNELS.get()[self.id.number() as usize] = None;
    }
}

/// Dial on a new channel, the lowest free one, as `call` asks (a stream's
/// connect goes on); an error dials nothing. There are no more channels,
/// CONTROL's among them, than one POLL carries (`MAX_CHANNELS`), because
/// one past them could never be waited on (CONTROL's reader awaits CONTROL
/// beside them). Past that, the dial is refused as a connect is when
/// Linux's local ports run out.
fn dial(call: impl FnOnce(Channel) -> Hypercall<'static>) -> Result<HostChannel> {
    new_channel(|id| hypercall::call(&call(id)).0).map(|(channel, _)| channel)
}

/// The first channel past those dialed (CONTROL takes one of a POLL's
/// places). It is never waited on, so an accept with no channel free takes
/// its connection here only to drop it.
const PAST_DIALED: u32 = FIRST_DIALED + MAX_CHANNELS as u32 - 1;

/// The lowest channel free, once `open` (a dial or an accept on it) made
/// it the VMM's, and what `open` brought; an error opens none.
fn new_channel<T>(open: impl FnOnce(Channel) -> Result<T>) -> Result<(HostChannel, T)> {
    let channels = CHANNELS.get();
    let free = |id: &u32| channels.get(*id as usize).is_none_or(Option::is_none);
    let Some(id) = (FIRST_DIALED..PAST_DIALED).find(free) else {
        missing!("more than {} host channels at once", PAST_DIALED - FIRST_DIALED);
        return Err(EADDRNOTAVAIL);
    };
    let channel = Channel::new(id).unwrap();
    let opened = open(channel)?;
    channels.resize_with(channels.len().max(id as usize + 1), || None);
    channels[id as usize] = Some(Readiness::default());
    Ok((HostChannel { id: channel, error: Cell::default() }, opened))
}

// ## Connections

/// An internet socket's connection, which the VMM holds, in its phases: a
/// channel once a stream connects (or a datagram socket sends or
/// connects), hung up as the phase holding it goes.
pub enum Dialed {
    /// A stream before its connect.
    Unconnected,
    /// A stream's connect whose outcome the program hasn't had yet (a poll
    /// finding it `established`, connect again, or SO_ERROR tells it). It is
    /// not connected, though the host's socket may be, with its bytes coming
    /// already.
    Connecting(HostChannel, SocketAddr),
    Connected(HostChannel, SocketAddr),
    /// A stream whose connect failed, with the program told. It has no
    /// peer; its channel is still the host's socket (a receive, send, or
    /// poll asks it) until another connect dials anew.
    Failed(HostChannel),
    /// A datagram socket: a channel once it sends or connects, and the
    /// peer a connect named, for sends without an address. Until it has a
    /// channel its receivers and pollers wait on its socket's number (the
    /// `ino` its calls are given), and the send (another thread's) that
    /// dials the channel wakes them.
    /// `ping`: an ICMP datagram socket (Linux's ping socket), not UDP.
    Datagram {
        channel: Option<HostChannel>,
        peer: Option<SocketAddr>,
        ping: bool,
    },
}

/// Put a guest's TCP listener on the host's loopback too, at `port`.
/// Returns its channel, or none if the host can't listen there (a port the
/// host has taken, which is logged), and the listener is then the guest's
/// alone. It is also none, unlogged, for a VM whose listeners are its own
/// (EACCES: `--no-publish`); EMFILE past the VMM's most listeners.
pub fn listen(port: u16) -> Result<Option<HostChannel>> {
    match dial(|channel| Hypercall::Listen { channel, port }) {
        Ok(listener) => Ok(Some(listener)),
        Err(EMFILE) => Err(EMFILE),
        Err(EACCES) => Ok(None),
        Err(e) => {
            missing!("a listen on the host's port {port} (errno {e})");
            Ok(None)
        }
    }
}

impl Dialed {
    pub fn new(ty: u32, ping: bool) -> Dialed {
        match ty {
            SOCK_STREAM => Dialed::Unconnected,
            _ => Dialed::Datagram { channel: None, peer: None, ping },
        }
    }

    pub fn channel(&self) -> Option<&HostChannel> {
        match self {
            Dialed::Connecting(c, _) | Dialed::Connected(c, _) | Dialed::Failed(c) => Some(c),
            Dialed::Datagram { channel, .. } => channel.as_ref(),
            Dialed::Unconnected => None,
        }
    }

    /// A datagram socket (numbered `ino`) with no channel waits for a send
    /// to dial one.
    fn awaits_channel(&self, ino: u64) {
        if matches!(self, Dialed::Datagram { .. }) {
            wait::wait_on(Key::Object(ino));
        }
    }

    /// A branch's copy lost a datagram channel: let go, the next send
    /// dials again.
    fn lost(&mut self) {
        if let Dialed::Datagram { channel, .. } = self {
            *channel = None;
        }
    }

    /// A stream's connect goes on in the background: a non-blocking one's
    /// poll says when it is done, and SO_ERROR how (requests' connect
    /// timeouts wait this way); a blocking one waits for it. A datagram
    /// socket's connect names the peer for sends without an address: a UDP
    /// socket's host socket connects to it at its first send's DIAL, or now,
    /// dialed again, if it has its channel; a ping socket's never does.
    pub fn connect(&mut self, family: u32, addr: SocketAddr, nonblock: bool) -> Result<u64> {
        match self {
            Dialed::Datagram { channel, peer, ping } => {
                if !*ping && let Some(channel) = channel {
                    let kind = DialKind::Udp { v6: family == AF_INET6, to: Some(addr) };
                    hypercall::call(&Hypercall::Dial { channel: channel.id, kind }).0?;
                }
                *peer = Some(addr);
                Ok(0)
            }
            // Asked again; a blocking connect's retry finds it done.
            Dialed::Connecting(..) => match self.connected() {
                Ok(false) => Err(if nonblock { EALREADY } else { BLOCK }),
                Ok(true) if nonblock => Err(EISCONN),
                r => r.map(|_| 0),
            },
            // A first connect, or one after a failure: a new connection,
            // the failed one's channel hung up first.
            _ => {
                *self = Dialed::Unconnected;
                let kind = DialKind::Tcp { to: addr };
                let channel = dial(|channel| Hypercall::Dial { channel, kind })?;
                wait::await_channel(channel.id, POLLOUT);
                *self = Dialed::Connecting(channel, addr);
                Err(if nonblock { EINPROGRESS } else { BLOCK })
            }
        }
    }

    /// How a connect that went on is going: done, going on, or failed (and
    /// then not connected). It is done if a POLL found it `established`,
    /// reset if a POLL found it gone (POLLNVAL: a branch's copy's, where a
    /// DIAL would dial anew), and otherwise the host is asked again (a DIAL
    /// on its channel), as Linux's repeated connect answers it.
    pub fn connected(&mut self) -> Result<bool> {
        let phase = core::mem::replace(self, Dialed::Unconnected);
        let Dialed::Connecting(channel, peer) = phase else { unreachable!("not connecting") };
        let again = Hypercall::Dial { channel: channel.id, kind: DialKind::Tcp { to: peer } };
        let events = readiness(channel.id).ready;
        let status = match events {
            events if established(events) => Ok(0),
            events if events & POLLNVAL != 0 => Err(ECONNRESET),
            _ => hypercall::call(&again).0,
        };
        let (phase, result) = match status {
            Err(EALREADY) => {
                wait::await_channel(channel.id, POLLOUT);
                (Dialed::Connecting(channel, peer), Ok(false))
            }
            Ok(_) | Err(EISCONN) => (Dialed::Connected(channel, peer), Ok(true)),
            Err(e) => (Dialed::Failed(channel), Err(e)),
        };
        *self = phase;
        result
    }

    /// A receive (see `socket::recv`): a datagram and its sender, or all of
    /// a stream's bytes there are, up to `out`, as on Linux. Edge-triggered
    /// readers (tokio) take a short read as drained, so the VMM's per-call
    /// limit mustn't cut it short. `got` bytes are in `out` already
    /// (`socket::recvmsg`'s next part); with some, it takes what there is
    /// now, and keeps an error for the next call.
    pub fn recv(
        &mut self,
        out: &mut [u8],
        nonblock: bool,
        peek: bool,
        mut got: usize,
        ino: u64,
    ) -> Result<Received> {
        let stream = !matches!(self, Dialed::Datagram { .. });
        let Some(channel) = self.channel() else {
            // A stream never connected; a datagram socket waits for one sent to it.
            self.awaits_channel(ino);
            return Err(if stream { ENOTCONN } else { would_block(nonblock) });
        };
        if let Some(e) = channel.error.take() {
            return Err(e);
        }
        let from_len = if stream { 0 } else { SOCKADDR_IN6_SIZE };
        loop {
            let most = (out.len() - got).min(MAX_RECV);
            let n = match hypercall::call(&Hypercall::Recv { channel: channel.id, most, peek }) {
                (Ok(n), data) => {
                    let (from, bytes) = data.split_at(from_len);
                    out[got..got + n].copy_from_slice(&bytes[..n]);
                    if !stream {
                        let (from, from_len) = picobox_abi::sockaddr(inet_addr(from).unwrap());
                        let from = from[..from_len].to_vec();
                        return Ok(Received { len: n as u64, from, passed: Default::default() });
                    }
                    n
                }
                // Nothing comes on a lost datagram channel.
                (Err(ECONNRESET), _) if !stream => {
                    self.lost();
                    self.awaits_channel(ino);
                    return Err(would_block(nonblock));
                }
                (Err(EAGAIN), _) if got == 0 => {
                    wait::await_channel(channel.id, POLLIN);
                    return Err(would_block(nonblock));
                }
                (Err(EAGAIN), _) => break,
                (Err(e), _) if got == 0 => return Err(e),
                // An error after bytes: the bytes now and the error on the
                // next receive or send, as Linux gives them.
                (Err(e), _) => {
                    channel.error.set(Some(e));
                    break;
                }
            };
            got += n;
            // A peek would see the same bytes again.
            if n < most || got == out.len() || peek {
                break;
            }
        }
        Ok(Received { len: got as u64, ..Default::default() })
    }

    /// A send, to `to` if it names an address (a datagram's, the program's
    /// sockaddr, as `datagram_to` reads it), or else to the peer. Returns
    /// what the host's socket takes now, of what fits in one SEND. A
    /// datagram socket's channel is for `family`.
    pub fn send(
        &mut self,
        family: u32,
        bytes: &[u8],
        to: &[u8],
        nonblock: bool,
        ino: u64,
    ) -> Result<u64> {
        if let Some(e) = self.channel().and_then(|c| c.error.take()) {
            return Err(e);
        }
        let to = match self {
            Dialed::Datagram { peer, .. } => match datagram_to(family, to)? {
                None => Some((*peer).ok_or(EDESTADDRREQ)?),
                to => to,
            },
            _ => None,
        };
        // The guest's own address is its own, so a datagram to it never goes
        // to the host, whose sockets would take it to the host's loopback.
        // Nothing inside takes one, so it fails with EPERM, as when a cgroup
        // hook refuses it.
        if to.is_some_and(is_own_addr) {
            return Err(EPERM);
        }
        let room = MAX_SEND - if to.is_some() { SOCKADDR_IN6_SIZE } else { 0 };
        let bytes = &bytes[..bytes.len().min(room)];
        loop {
            let channel = match self {
                // A datagram socket's channel is dialed at its first send,
                // for its family only (a sockaddr's first field); a UDP
                // socket's is connected to its peer if it has one. Its sends
                // name where to.
                Dialed::Datagram { channel, peer, ping } => {
                    if channel.is_none() {
                        let v6 = family == AF_INET6;
                        let kind = if *ping {
                            DialKind::Icmp { v6 }
                        } else {
                            DialKind::Udp { v6, to: *peer }
                        };
                        *channel = Some(dial(|channel| Hypercall::Dial { channel, kind })?);
                        wait::wake(Key::Object(ino), wait::Wake::Sync);
                    }
                    channel.as_ref().unwrap().id
                }
                _ => self.channel().ok_or(EPIPE)?.id,
            };
            match hypercall::call(&Hypercall::Send { channel, to, bytes }).0 {
                // Dialed again, datagrams having no connection to lose, so
                // a resolver's retry gets through.
                Err(ECONNRESET) if matches!(self, Dialed::Datagram { .. }) => self.lost(),
                Err(EAGAIN) => {
                    wait::await_channel(channel, POLLOUT);
                    return Err(would_block(nonblock));
                }
                r => return r.map(|n| n as u64),
            }
        }
    }

    /// Shut it down as Linux's SHUT_RD, SHUT_WR, or SHUT_RDWR in `how` say.
    pub fn shutdown(&mut self, how: u32) -> Result<()> {
        let channel = self.channel().ok_or(ENOTCONN)?.id;
        let how = match how {
            SHUT_RD => How::Read,
            SHUT_WR => How::Write,
            _ => How::Both,
        };
        hypercall::call(&Hypercall::Hangup { channel, how }).0.map(drop)
    }

    /// Whether it can be read, and written, now (its channel's response to
    /// the poll's `poll_ready`, which awaits what it isn't), and its error or
    /// hangup.
    pub fn ready(&mut self, ino: u64) -> ((bool, bool), u32) {
        // A datagram socket's before it sends (a stream's is `socket::ready`'s).
        let Some(channel) = self.channel() else {
            self.awaits_channel(ino);
            return ((false, true), 0);
        };
        let events = readiness(channel.id).ready;
        // Here the program is told its connect is done (`connected` asks
        // nothing then), so it is connected from now on, whatever a later
        // POLL that doesn't ask for POLLOUT responds.
        if matches!(self, Dialed::Connecting(..)) && established(events) {
            let _ = self.connected();
        }
        ((events & POLLIN != 0, events & POLLOUT != 0), events & (POLLERR | POLLHUP))
    }
}

/// Whether a stream's connect that went on is done, judged by a POLL's
/// `events` for its channel: it is writable, as a stream is only once
/// established, with no error or hangup (a refusal's POLLOUT has both, and
/// its errno is the host's to say), and not gone (POLLNVAL: a branch's
/// copy's, which the host's ECONNRESET fails). If it was reset since, it
/// was still done, as the host's connect again would answer.
fn established(events: u32) -> bool {
    events & (POLLOUT | POLLERR | POLLHUP | POLLNVAL) == POLLOUT
}

/// Where a datagram socket of `family` sends, given the program's sendto
/// sockaddr `to`, as a UDP socket on Linux takes it:
/// None for the peer (no address, or AF_UNSPEC on IPv6); AF_UNSPEC as
/// AF_INET on IPv4; a sockaddr too short `EINVAL`; another family
/// `EAFNOSUPPORT` on IPv4, `EINVAL` on IPv6. No request can carry a
/// non-internet address, so these are the kernel's to answer.
fn datagram_to(family: u32, to: &[u8]) -> Result<Option<SocketAddr>> {
    if to.is_empty() {
        return Ok(None);
    }
    let short = if family == AF_INET { size_of::<sockaddr_in>() } else { FAMILY_LEN };
    if to.len() < short {
        return Err(EINVAL);
    }
    let mut to = to.to_vec();
    match (family, u16::from_le_bytes([to[0], to[1]]) as u32) {
        (AF_INET6, AF_UNSPEC) => return Ok(None),
        (AF_INET, AF_UNSPEC) => to[..FAMILY_LEN].copy_from_slice(&(AF_INET as u16).to_le_bytes()),
        (_, AF_INET | AF_INET6) => {}
        (AF_INET6, _) => return Err(EINVAL),
        _ => return Err(EAFNOSUPPORT),
    }
    inet_addr(&to).map(Some).ok_or(EINVAL)
}

// ## Waiting

/// A blocked thread's host channel and the POLL* events it waits for.
#[derive(Clone, Copy)]
pub struct Await {
    pub channel: Channel,
    pub(crate) events: u32,
}

/// Ask the VMM once what `channels` (a poll's, a channel maybe more than
/// once, each with the POLL* events its fd asks for) are ready for, of
/// what their fds ask, for their sockets' `ready` to read. A select for
/// reading on a writable socket is then a timeout, not an answer
/// (network.md). For an EPOLLET entry, the POLL asks for its edge too. The
/// calling thread then awaits, for each fd, what that fd asked and the
/// channel isn't ready for: what it waits on if it blocks (`poll_host`).
pub fn poll_ready(channels: impl Iterator<Item = (Channel, u32)> + Clone) {
    // Asked for neither (an error or hangup alone), the host is asked both.
    let wanted = |events| match events & (POLLIN | POLLOUT) {
        0 => POLLIN | POLLOUT,
        wanted => wanted,
    };
    for (id, events) in channels.clone() {
        let edge = if events & EPOLLET != 0 { EDGE } else { 0 };
        readiness(id).asked |= wanted(events) | edge;
    }
    // None asked (a poll of files alone): none to await, nor walk again.
    if poll_channels(0, false).is_none() {
        return;
    }
    // Walked again, each fd read anew, so a program changing its pollfds
    // meanwhile changes only what it awaits. A channel ready for all it was
    // asked (an fd asking for an error or hangup alone, its socket ready
    // both ways) awaits its next edge rather than nothing, which no POLL
    // waits for.
    for (id, events) in channels {
        let unready = wanted(events) & !readiness(id).ready;
        wait::await_channel(id, if unready == 0 { EDGE } else { unready });
    }
}

/// What a `poll_host` came to.
pub enum Waited {
    /// A channel was ready: look again, for the time left.
    Ready,
    /// The timeout passed, nothing ready.
    TimedOut,
    /// No channel was awaited: no POLL made.
    NothingAwaited,
}

/// When no thread can run: wait until a channel the blocked threads wait
/// on (`awaited`, theirs together) is ready, or `timeout` ns (if any)
/// pass, waking the ready ones' waiters.
pub fn poll_host(timeout: Option<u64>, awaited: impl Iterator<Item = Await>) -> Waited {
    for Await { channel: id, events } in awaited {
        // Not asked about: a channel closed since (its slot freed), or one
        // `gone`, whose reset was its last edge (an EPOLLET entry may
        // still await more of it).
        let Some(channel) = CHANNELS.get()[id.number() as usize].as_mut() else { continue };
        if !channel.gone {
            channel.asked |= events;
        }
    }
    let Some(ready) = poll_channels(timeout.unwrap_or(FOREVER), true) else {
        return Waited::NothingAwaited;
    };
    if ready { Waited::Ready } else { Waited::TimedOut }
}

/// Make one POLL for the channels asked about, each for the events asked,
/// and keep their responses; if `wake`, wake the ready ones' waiters (and
/// an edge's waiters, whatever the edge is). Returns whether any was
/// ready, or None if none was asked about (no POLL made).
fn poll_channels(timeout: u64, wake: bool) -> Option<bool> {
    let asked = || {
        let numbered = CHANNELS.get().iter_mut().zip(0..);
        let held = numbered.filter_map(|(c, id)| Some((id, c.as_mut()?)));
        held.filter(|(_, c)| c.asked != 0)
    };
    asked().next()?;
    let responses = hypercall::poll(timeout, asked().map(|(id, c)| (id, c.asked)));
    let mut ready = false;
    for ((id, channel), response) in asked().zip(responses) {
        let events = u32::from_le_bytes(*response);
        channel.asked = 0;
        channel.ready = events;
        // A thread may wait for an edge (an EPOLLET entry, poll.rs), which
        // the VMM won't respond to again: the edge is taken.
        let edge = events & EDGE != 0;
        if edge || (wake && events != 0) {
            wait::wake(Key::Channel(id), wait::Wake::Sync);
        }
        if edge {
            if !channel.gone {
                EDGES.update(|n| n + 1);
                channel.edge = EDGES.get();
            }
            channel.gone |= events & POLLNVAL != 0;
        }
        ready |= events != 0;
    }
    Some(ready)
}

/// Channel `id`'s last edge's number: an EPOLLET entry on its socket
/// reports what is ready again once it moved.
pub fn edges(id: Channel) -> u64 {
    readiness(id).edge
}
