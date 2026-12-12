//! Host sockets: an internet socket's calls go to the VMM at the socket
//! level (worldline-abi's NET_* requests), which makes them on a socket of
//! the host's, so the host's TCP/IP does the protocol.
//!
//! Poll and epoll ask the VMM whether a host socket is ready (`ready`).
//! What a program found not ready (a poll, or a receive or send that would
//! block) is kept, and when no thread can run, `wait` asks the VMM to wait
//! for that, so only such sockets make time pass for real; with none, time
//! jumps as usual.

use super::{Received, Socket, SocketRef, State};
use crate::{Global, Result, host, would_block};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{MSG_PEEK, SOCK_STREAM};
use worldline_abi::{
    ANSWER_HEAD, IO_BUF_SIZE, NET_CLOSE, NET_CONNECT, NET_RECV, NET_RECV_HEAD, NET_SEND,
    NET_SHUTDOWN, NET_SOCKET, NET_WAIT, REQUEST_HEAD,
};

/// A sockaddr's length (u32), before the sockaddr, in a NET_SEND request
/// and a NET_RECV answer.
const ADDR_LEN: usize = size_of::<u32>();
/// The most one NET_RECV answer holds.
const MAX_RECV: usize = IO_BUF_SIZE - ANSWER_HEAD - NET_RECV_HEAD;

/// The VMM's socket, closed with it.
pub struct HostSocket {
    id: u32,
    /// SOCK_STREAM's: a receive takes all there is (`recv`).
    stream: bool,
    /// The peer's address, once connected (or connecting).
    peer: Option<Vec<u8>>,
    /// The connect is in progress (a non-blocking one's).
    connecting: bool,
    /// The POLL* events a program found it not ready for, for `wait`.
    awaited: u32,
    /// An error a receive took after data, for the next.
    error: Option<u32>,
}

impl HostSocket {
    /// A host socket of `family` and `ty`, or None if the host refuses the
    /// family.
    pub fn open(family: u32, ty: u32) -> Result<Option<HostSocket>> {
        let id = match host::call(NET_SOCKET, ty, &[&family.to_le_bytes()]).0 {
            Ok(id) => id as u32,
            Err(EAFNOSUPPORT) => return Ok(None),
            Err(e) => return Err(e),
        };
        let stream = ty == SOCK_STREAM;
        Ok(Some(HostSocket { id, stream, peer: None, connecting: false, awaited: 0, error: None }))
    }

    /// The peer's address, once connected or connecting.
    pub fn peer(&self) -> Option<&[u8]> {
        self.peer.as_deref()
    }

    /// The peer's address once connected: connecting isn't connected, as
    /// Linux's SYN_SENT.
    pub fn connected_peer(&self) -> Option<&[u8]> {
        if self.connecting { None } else { self.peer() }
    }

    /// Whether a connect is done for good: a stream connects once, where a
    /// datagram socket may connect again, to another peer.
    pub fn connected_stream(&self) -> bool {
        self.stream && self.connected_peer().is_some()
    }

    /// Forget the peer (a connect to AF_UNSPEC).
    pub fn disconnect(&mut self) {
        self.peer = None;
        self.connecting = false;
    }

    /// A blocking socket's connect blocks in the VMM; a non-blocking one's
    /// goes on: its poll says when it is done, `connect_error` how
    /// (requests' connect timeouts wait so).
    pub fn connect(&mut self, addr: &[u8], nonblock: bool) -> Result<u64> {
        let dont_wait: u32 = if nonblock { 1 } else { 0 };
        let r = host::call(NET_CONNECT, self.id, &[&dont_wait.to_le_bytes(), addr]).0;
        self.connecting = matches!(r, Err(EINPROGRESS | EALREADY));
        // EISCONN: asked again, a connect that went on is done.
        let connected = r.is_ok() || r == Err(EISCONN);
        self.peer = if connected || self.connecting { Some(addr.to_vec()) } else { None };
        r.map(|_| 0)
    }

    /// How a connect that went on went (SO_ERROR): 0 if done or still going
    /// on, or else its error, and then not connected. Connecting again asks.
    pub fn connect_error(&mut self) -> u32 {
        if !self.connecting {
            return 0;
        }
        let peer = self.peer.clone().unwrap();
        match self.connect(&peer, true) {
            Ok(_) | Err(EISCONN | EALREADY | EINPROGRESS) => 0,
            Err(e) => e,
        }
    }

    /// A receive (see `super::recv`); a stream's takes all there is, up to
    /// `out`, as Linux's: edge-triggered readers (tokio) take a short read
    /// as drained, so the VMM's per-call limit mustn't cut it short.
    pub fn recv(&mut self, out: &mut [u8], nonblock: bool, peek: bool) -> Result<Received> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let mut got = 0;
        let mut from = Vec::new();
        let flags = if peek { MSG_PEEK } else { 0 };
        loop {
            let max = (out.len() - got).min(MAX_RECV);
            let asked: [&[u8]; 2] = [&(max as u32).to_le_bytes(), &flags.to_le_bytes()];
            let (n, data) = match host::call(NET_RECV, self.id, &asked) {
                (Ok(n), data) => (n, data),
                (Err(EAGAIN), _) if got == 0 => {
                    // Read dry (see below); but only a non-blocking receive
                    // makes the event: two blocked receivers would wake each
                    // other forever.
                    if nonblock {
                        crate::proc::notify();
                    }
                    self.awaited |= POLLIN;
                    return Err(would_block(nonblock));
                }
                (Err(EAGAIN), _) => break,
                (Err(e), _) if got == 0 => return Err(e),
                // An error after data: return the data now and the error on
                // the next receive, as Linux does.
                (Err(e), _) => {
                    self.error = Some(e);
                    break;
                }
            };
            let (head, bytes) = data.split_at(NET_RECV_HEAD);
            out[got..got + n].copy_from_slice(&bytes[..n]);
            got += n;
            let addr_len = u32::from_le_bytes(*head.first_chunk().unwrap()) as usize;
            from = head[ADDR_LEN..ADDR_LEN + addr_len].to_vec();
            let host_has_no_more = n < max;
            let out_full = got == out.len();
            // A datagram is one call; another peek would see the same bytes.
            if host_has_no_more || out_full || !self.stream || peek {
                break;
            }
        }
        // Read dry: what comes next is a new edge for EPOLLET, even before
        // the next epoll_wait looks (as on Linux). A peek leaves the bytes.
        if got < out.len() && !peek {
            crate::proc::notify();
        }
        Ok(Received { len: got as u64, from, passed: Default::default() })
    }

    /// A send, to `to` if not empty, or else to the peer: what fits in one
    /// request.
    pub fn send(&mut self, bytes: &[u8], to: &[u8], nonblock: bool) -> Result<u64> {
        let room = IO_BUF_SIZE - REQUEST_HEAD - ADDR_LEN - to.len();
        let bytes = &bytes[..bytes.len().min(room)];
        let to_len = (to.len() as u32).to_le_bytes();
        match host::call(NET_SEND, self.id, &[&to_len, to, bytes]).0 {
            Err(EAGAIN) => {
                self.awaited |= POLLOUT;
                Err(would_block(nonblock))
            }
            r => r.map(|n| n as u64),
        }
    }

    pub fn shutdown(&self, how: u32) -> Result<()> {
        host::call(NET_SHUTDOWN, self.id, &[&how.to_le_bytes()]).0.map(drop)
    }

    /// Whether it can be read, and written, now; what it can't be is kept,
    /// for `wait` (a poller that found it not ready waits for either).
    pub fn ready(&mut self) -> (bool, bool) {
        let (_, events) = net_wait(0, &[(self.id, POLLIN | POLLOUT)]);
        self.awaited = (POLLIN | POLLOUT) & !events[0];
        (events[0] & POLLIN != 0, events[0] & POLLOUT != 0)
    }
}

impl Drop for HostSocket {
    fn drop(&mut self) {
        let _ = host::call(NET_CLOSE, self.id, &[]);
    }
}

/// Ask the VMM to wait, up to `timeout` ns, until one of `sockets` (each
/// a host socket's id and the POLL* events awaited) is ready: how long
/// that took, and what each is ready for.
fn net_wait(timeout: u64, sockets: &[(u32, u32)]) -> (Result<usize>, Vec<u32>) {
    let mut data = timeout.to_le_bytes().to_vec();
    for (id, events) in sockets {
        data.extend(id.to_le_bytes());
        data.extend(events.to_le_bytes());
    }
    let (passed, answer) = host::call(NET_WAIT, 0, &[&data]);
    let ready = answer.as_chunks::<4>().0.iter().map(|e| ready_for(u32::from_le_bytes(*e)));
    (passed, ready.collect())
}

/// What the VMM said a socket is ready for: an error or a hangup is for
/// whoever reads or writes to find.
fn ready_for(events: u32) -> u32 {
    if events & (POLLERR | POLLHUP) == 0 { events } else { POLLIN | POLLOUT }
}

/// Every socket with a host socket, for `wait` to find those a program
/// waits on (dropped ones are swept as more come).
static SOCKETS: Global<Vec<Weak<RefCell<Socket>>>> = Global::new(Vec::new());

pub fn track(socket: &SocketRef) {
    let sockets = SOCKETS.get();
    sockets.retain(|s| s.strong_count() > 0);
    sockets.push(Rc::downgrade(socket));
}

/// When no thread can run: wait until a socket a program found not ready
/// is ready, or `timeout` ns (if any) pass. Returns how long that took, or
/// None if no socket awaits anything.
pub fn wait(timeout: Option<u64>) -> Option<u64> {
    let mut waiting = Vec::new(); // the sockets
    let mut awaited = Vec::new(); // their ids and events
    for socket in SOCKETS.get().iter().filter_map(Weak::upgrade) {
        let awaits = match &socket.borrow().state {
            State::Host(host) if host.awaited != 0 => Some((host.id, host.awaited)),
            _ => None,
        };
        if let Some(awaits) = awaits {
            awaited.push(awaits);
            waiting.push(socket);
        }
    }
    if waiting.is_empty() {
        return None;
    }
    let (passed, events) = net_wait(timeout.unwrap_or(u64::MAX), &awaited);
    let passed = passed.expect("the VMM can't wait for the network") as u64;
    for (socket, &ready) in waiting.iter().zip(&events) {
        if let State::Host(host) = &mut socket.borrow_mut().state {
            host.awaited &= !ready;
        }
    }
    if events.iter().any(|&ready| ready != 0) {
        crate::proc::notify();
    }
    Some(passed)
}
