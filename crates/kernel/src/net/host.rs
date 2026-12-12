//! Host channels: internet sockets' connections, which the VMM dials
//! (kernook-abi), a socket of the host's each, so the host's TCP/IP does
//! the protocol. Bytes go out by SEND; all that comes in, bytes, a
//! connection made or refused, a peer's end, room to send, comes by RECV,
//! into each one's `Channel` here, where reads and polls find it.
//!
//! A receive or poll that finds a channel with nothing looks (a RECV that
//! doesn't wait); what a program found not ready is awaited, and when no
//! thread can run, `wait` asks the VMM to wait for that, so only such
//! channels make time pass for real; with none, time jumps as usual.

use super::Received;
use crate::{Global, Result, vmm, would_block};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use kernook_abi::{
    ADDR_SIZE, Addr, CLOSED, CONNECTED, Credit, DATA, DATAGRAM, FIRST_DIALED, FOREVER, REFUSED,
    RESET, SEND_WINDOW, SENT, STREAM, read_head, sockaddr, socket_addr,
};
use linux_raw_sys::errno::*;
use linux_raw_sys::net::{AF_INET, SHUT_RD, SHUT_RDWR, SHUT_WR, SOCK_STREAM};

/// What a stream channel holds of bytes that came, at most: a RECV gives
/// it no more credit than its room.
const RECV_BUF: usize = 256 << 10;
/// Datagrams a channel holds, at most.
const DATAGRAMS: usize = 64;

/// A host channel, as RECV's messages left it.
#[derive(Default)]
struct Channel {
    stream: bool,
    dial: Dial,
    /// A stream's bytes that came, not yet read.
    bytes: VecDeque<u8>,
    /// A datagram channel's datagrams: the sender's sockaddr, the bytes.
    datagrams: VecDeque<(Vec<u8>, Vec<u8>)>,
    /// After the bytes, their end (CLOSED, or reads shut down: 0) or how
    /// the connection broke (RESET: an errno).
    end: Option<u32>,
    /// What SEND sent that the host hasn't sent on yet (SENT says): at
    /// most SEND_WINDOW.
    unsent: usize,
    /// Writes shut down.
    shut_write: bool,
    /// The last RECV's DATA took all the credit it gave: the host may have
    /// more (a stream's read takes all there is).
    full: bool,
    /// A program found it not ready: `wait` waits for it.
    awaited: bool,
}

#[derive(Default)]
enum Dial {
    Connecting,
    #[default]
    Connected,
    Refused(u32),
}

static CHANNELS: Global<BTreeMap<u32, Channel>> = Global::new(BTreeMap::new());

fn channel(id: u32) -> &'static mut Channel {
    CHANNELS.get().get_mut(&id).unwrap()
}

impl Channel {
    /// How the connection broke, for the first read or write to find, as
    /// Linux gives it: after it, reads find the end and writes EPIPE.
    fn take_error(&mut self) -> Option<u32> {
        let e = self.end.filter(|&e| e != 0)?;
        self.end = Some(0);
        self.shut_write = true;
        Some(e)
    }

    fn has_bytes(&self) -> bool {
        !self.bytes.is_empty() || !self.datagrams.is_empty()
    }

    /// The credit for a RECV: room for what comes, if anything can.
    fn credit(&self) -> u32 {
        let room = if self.end.is_some() {
            0
        } else if self.stream {
            RECV_BUF - self.bytes.len()
        } else if self.datagrams.len() < DATAGRAMS {
            vmm::MAX_RECV - ADDR_SIZE
        } else {
            0
        };
        room.min(vmm::MAX_RECV) as u32
    }

    /// Whether a RECV lists it: it may still bring a message.
    fn listed(&self) -> bool {
        match self.dial {
            Dial::Connecting => true,
            Dial::Refused(_) => false,
            Dial::Connected => self.credit() > 0 || self.unsent > 0 && !self.shut_write,
        }
    }

    /// A message RECV brought for it.
    fn take(&mut self, kind: u16, bytes: &[u8]) {
        let errno = || read_head::<u32>(bytes);
        match kind {
            // The credit as the RECV gave it: DATA comes before the end.
            DATA if self.stream => {
                self.full = bytes.len() == self.credit() as usize;
                self.bytes.extend(bytes);
            }
            DATA => {
                let (from, bytes) = bytes.split_at(ADDR_SIZE);
                let (sa, len) = sockaddr(read_head::<Addr>(from).get().unwrap());
                self.datagrams.push_back((sa[..len].to_vec(), bytes.to_vec()));
            }
            CONNECTED => self.dial = Dial::Connected,
            REFUSED => self.dial = Dial::Refused(errno()),
            // A connect a branch's copy lost (the host doesn't know it).
            RESET if matches!(self.dial, Dial::Connecting) => self.dial = Dial::Refused(errno()),
            // Gone: nothing more comes, and what was sent is let go.
            RESET => {
                self.end = self.end.or(Some(errno()));
                self.unsent = 0;
            }
            CLOSED => self.end = self.end.or(Some(0)),
            SENT => self.unsent -= errno() as usize,
            _ => unreachable!("message {kind}"),
        }
        self.awaited = false;
    }
}

/// RECV for every channel that may bring something, waiting up to
/// `timeout` ns (0: only look; FOREVER: for good), and each message to its
/// channel. Returns whether it asked.
fn receive(timeout: u64) -> bool {
    let mut credits = Vec::new();
    for (&id, ch) in CHANNELS.get().iter_mut() {
        if ch.listed() {
            ch.full = false;
            credits.push(Credit { channel: id, bytes: ch.credit() });
        }
    }
    if credits.is_empty() {
        return false;
    }
    for (id, kind, bytes) in vmm::recv(timeout, &credits, &[]) {
        channel(id).take(kind, bytes);
        crate::proc::notify();
    }
    true
}

/// When no thread can run: wait until a channel a program found not ready
/// has a message, or `timeout` ns (if any) pass, time passing as long as
/// that took. False if no channel is awaited.
pub fn wait(timeout: Option<u64>) -> bool {
    let awaited = CHANNELS.get().values().any(|ch| ch.awaited && ch.listed());
    awaited && receive(timeout.unwrap_or(FOREVER))
}

/// Read a stream channel's bytes into `out` (or with `peek`, copy them),
/// having looked if none came. A receive takes all there is, up to `out`,
/// as Linux's: edge-triggered readers (tokio) take a short read as
/// drained, so RECV's per-call limit mustn't cut it short. Then the end: 0, or how the
/// connection broke, once, as Linux gives it.
fn read_stream(id: u32, out: &mut [u8], nonblock: bool, peek: bool) -> Result<usize> {
    let mut got = 0;
    loop {
        let ch = channel(id);
        let n = ch.bytes.len().min(out.len() - got);
        crate::pipe::copy_front(&ch.bytes, &mut out[got..got + n]);
        if !peek {
            ch.bytes.drain(..n);
        }
        got += n;
        // A peek copies what is here; more would come after it.
        if got == out.len() || peek || !ch.full {
            break;
        }
        receive(0);
    }
    let ch = channel(id);
    if got > 0 {
        return Ok(got);
    }
    if let Some(e) = ch.take_error() {
        return Err(e);
    }
    match ch.end {
        Some(_) => Ok(0),
        None => {
            ch.awaited = true;
            Err(would_block(nonblock))
        }
    }
}

/// An internet socket's connection, which the VMM holds: a channel once
/// it connects (or, a datagram socket's, once it sends), hung up with it.
pub struct HostSocket {
    channel: Option<u32>,
    pub(super) stream: bool,
    family: u32,
    /// The peer's address, once connected (or connecting).
    pub(super) peer: Option<Vec<u8>>,
    /// A connect whose outcome the program hasn't had yet (connect again,
    /// or SO_ERROR, tells it).
    pub(super) connecting: bool,
}

impl HostSocket {
    pub fn new(family: u32, ty: u32) -> HostSocket {
        let stream = ty == SOCK_STREAM;
        HostSocket { channel: None, stream, family, peer: None, connecting: false }
    }

    /// A new channel, the lowest free one, dialed to `to`.
    fn dial(&mut self, to: Addr) -> u32 {
        let channels = CHANNELS.get();
        let id = (FIRST_DIALED..).find(|id| !channels.contains_key(id)).unwrap();
        let kind = if self.stream { STREAM } else { DATAGRAM };
        vmm::dial(id, kind, to);
        let dial = if self.stream { Dial::Connecting } else { Dial::Connected };
        channels.insert(id, Channel { stream: self.stream, dial, ..Default::default() });
        self.channel = Some(id);
        id
    }

    /// A datagram socket's channel, dialed at its first send or connect,
    /// and again if a branch's copy lost it (RESET): datagrams have no
    /// connection to lose, so a resolver's retry gets through.
    fn datagram_channel(&mut self) -> u32 {
        match self.channel {
            Some(id) if channel(id).end.is_none() => id,
            _ => {
                self.hangup();
                let any = if self.family == AF_INET { "0.0.0.0:0" } else { "[::]:0" };
                self.dial(Addr::new(any.parse().unwrap()))
            }
        }
    }

    /// A stream's connect goes on in the background: a non-blocking one's
    /// poll says when it is done, `connect_error` how (requests' connect
    /// timeouts wait so); a blocking one waits for it. A datagram socket's
    /// only names the peer, for sends without an address.
    pub fn connect(&mut self, addr: &[u8], nonblock: bool) -> Result<u64> {
        let to = Addr::new(socket_addr(addr).ok_or(EAFNOSUPPORT)?);
        if !self.stream {
            self.datagram_channel();
            self.peer = Some(addr.to_vec());
            return Ok(0);
        }
        let Some(id) = self.channel.filter(|_| self.connecting) else {
            // A first connect, or one after a failure: a new connection.
            self.hangup();
            self.peer = Some(addr.to_vec());
            self.connecting = true;
            let id = self.dial(to);
            channel(id).awaited = true;
            return Err(if nonblock { EINPROGRESS } else { crate::BLOCK });
        };
        if let Dial::Connecting = channel(id).dial {
            channel(id).awaited = true;
            return Err(if nonblock { EALREADY } else { crate::BLOCK });
        }
        // A blocking connect's retry finds it done.
        match self.connect_error() {
            0 if nonblock => Err(EISCONN),
            0 => Ok(0),
            e => Err(e),
        }
    }

    /// How a connect that went on went (SO_ERROR): 0 if done or still going
    /// on, or else its error, and then not connected.
    pub fn connect_error(&mut self) -> u32 {
        let Some(id) = self.channel.filter(|_| self.connecting) else { return 0 };
        if let Dial::Connecting = channel(id).dial {
            receive(0);
        }
        match channel(id).dial {
            Dial::Connecting => 0,
            Dial::Connected => {
                self.connecting = false;
                0
            }
            Dial::Refused(e) => {
                self.connecting = false;
                self.peer = None;
                e
            }
        }
    }

    /// A receive (see `super::recv`): a stream's bytes (`read_stream`), or
    /// a datagram.
    pub fn recv(&mut self, out: &mut [u8], nonblock: bool, peek: bool) -> Result<Received> {
        let Some(id) = self.channel else { return Err(would_block(nonblock)) };
        if let Dial::Refused(e) = channel(id).dial {
            return Err(e);
        }
        if !channel(id).has_bytes() {
            receive(0);
        }
        if self.stream {
            let len = read_stream(id, out, nonblock, peek)? as u64;
            return Ok(Received { len, ..Default::default() });
        }
        let ch = channel(id);
        let Some((from, bytes)) = ch.datagrams.front() else {
            ch.awaited = true;
            return Err(would_block(nonblock));
        };
        let len = bytes.len().min(out.len());
        out[..len].copy_from_slice(&bytes[..len]);
        let from = from.clone();
        if !peek {
            ch.datagrams.pop_front();
        }
        Ok(Received { len: len as u64, from, passed: Default::default() })
    }

    /// A send, to `to` if not empty, or else to the peer: what fits in the
    /// stream's window and one SEND.
    pub fn send(&mut self, bytes: &[u8], to: &[u8], nonblock: bool) -> Result<u64> {
        if !self.stream {
            let to = if to.is_empty() { self.peer.as_deref().ok_or(EDESTADDRREQ)? } else { to };
            let to = Addr::new(socket_addr(to).ok_or(EAFNOSUPPORT)?);
            let id = self.datagram_channel();
            let bytes = &bytes[..bytes.len().min(vmm::MAX_SEND - ADDR_SIZE)];
            vmm::send(id, &[to.bytes(), bytes]);
            return Ok(bytes.len() as u64);
        }
        let Some(id) = self.channel else { return Err(ENOTCONN) };
        let ch = channel(id);
        if let Some(e) = ch.take_error() {
            return Err(e);
        }
        if ch.shut_write || matches!(ch.dial, Dial::Refused(_)) {
            return Err(EPIPE);
        }
        if ch.unsent == SEND_WINDOW {
            receive(0);
        }
        let ch = channel(id);
        if !matches!(ch.dial, Dial::Connected) || ch.unsent == SEND_WINDOW {
            ch.awaited = true;
            return Err(would_block(nonblock));
        }
        let n = bytes.len().min(SEND_WINDOW - ch.unsent).min(vmm::MAX_SEND);
        ch.unsent += n;
        vmm::send(id, &[&bytes[..n]]);
        Ok(n as u64)
    }

    /// Shutting reads is their end; shutting writes, EPIPE for the next.
    pub fn shutdown(&mut self, how: u32) -> Result<()> {
        let id = self.channel.ok_or(ENOTCONN)?;
        let ch = channel(id);
        if !matches!(ch.dial, Dial::Connected) {
            return Err(ENOTCONN);
        }
        if how != SHUT_WR {
            ch.end = ch.end.or(Some(0));
        }
        ch.shut_write |= how != SHUT_RD;
        vmm::hangup(id, how);
        Ok(())
    }

    /// Whether it can be read, and written, now, looking first if not; a
    /// poller that found it not ready awaits it. An error or the peer's
    /// end is for whoever reads or writes to find.
    pub fn ready(&mut self) -> (bool, bool) {
        let Some(id) = self.channel else { return (self.stream, true) };
        let ready = |ch: &Channel| {
            let failed = matches!(ch.dial, Dial::Refused(_)) || ch.end.is_some_and(|e| e != 0);
            let connected = matches!(ch.dial, Dial::Connected);
            let read = ch.has_bytes() || ch.end.is_some() || failed;
            let write = failed || connected && (ch.unsent < SEND_WINDOW || !ch.stream);
            (read, write)
        };
        if ready(channel(id)) != (true, true) {
            receive(0);
        }
        let (read, write) = ready(channel(id));
        channel(id).awaited = !(read && write);
        (read, write)
    }

    /// Hang up the channel, both ways, and let it go.
    fn hangup(&mut self) {
        if let Some(id) = self.channel.take() {
            vmm::hangup(id, SHUT_RDWR);
            CHANNELS.get().remove(&id);
        }
    }
}

impl Drop for HostSocket {
    fn drop(&mut self) {
        self.hangup();
    }
}
