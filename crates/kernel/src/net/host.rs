//! Host channels: internet sockets' connections, which the VMM dials
//! (kernook-abi), a socket of the host's each, so the host's TCP/IP does
//! the protocol and its buffers hold the bytes both ways. A socket call is
//! a call on its channel, answered at once.
//!
//! What a syscall found not ready (a poll, or a receive, send, or connect
//! that would block) is kept for its thread while it blocks, and when no
//! thread can run, `wait` asks the VMM to wait for what the blocked
//! threads wait on, so only such channels make time pass for real; with
//! none, time jumps as usual.

use super::Received;
use crate::{Global, Result, vmm, would_block};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use kernook_abi::{
    AGAIN, CLOSE, DATAGRAM, DIAL, FIRST_DIALED, FOREVER, HANGUP, RECV, SEND, SOCKADDR_IN_SIZE,
    SOCKADDR_IN6_SIZE, STREAM, WAIT,
};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::{POLLIN, POLLOUT};
use linux_raw_sys::net::{AF_INET, MSG_PEEK, SOCK_STREAM};

/// The channels dialed.
static CHANNELS: Global<BTreeSet<u32>> = Global::new(BTreeSet::new());

/// What the current syscall found not ready: channels, and POLL* events.
static FOUND: Global<Vec<(u32, u32)>> = Global::new(Vec::new());
/// What each blocked thread (by tid) waits on, for `wait`.
static WAITING: Global<BTreeMap<u32, Vec<(u32, u32)>>> = Global::new(BTreeMap::new());

/// The longest sockaddr Linux takes (a struct sockaddr_storage): a longer
/// one is EINVAL, not a request past the VMM's buffer.
const SOCKADDR_STORAGE: usize = 128;

/// The current syscall found `channel` not ready for `events`.
fn awaits(channel: u32, events: u32) {
    FOUND.get().push((channel, events));
}

/// Thread `tid`'s syscall ended, or `blocked`: then it waits on what it
/// found not ready, until it runs again.
pub fn syscall_end(tid: u32, blocked: bool) {
    // Every syscall ends here: most found nothing, and no thread waits.
    if FOUND.get().is_empty() && WAITING.get().is_empty() {
        return;
    }
    let found = core::mem::take(FOUND.get());
    if blocked {
        WAITING.get().insert(tid, found);
    } else {
        WAITING.get().remove(&tid);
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
    /// An error a receive took after bytes, for the next.
    error: Option<u32>,
}

impl HostSocket {
    pub fn new(family: u32, ty: u32) -> HostSocket {
        let stream = ty == SOCK_STREAM;
        HostSocket { channel: None, stream, family, peer: None, connecting: false, error: None }
    }

    /// Dial `to` on a new channel, the lowest free one (a stream's connect
    /// goes on); an error dials nothing.
    fn dial(&mut self, to: &[u8]) -> Result<()> {
        let channels = CHANNELS.get();
        let id = (FIRST_DIALED..).find(|id| !channels.contains(id)).unwrap();
        let kind = if self.stream { STREAM } else { DATAGRAM };
        vmm::call(DIAL, id, 0, kind, &[to]).0?;
        channels.insert(id);
        self.channel = Some(id);
        Ok(())
    }

    /// A datagram socket's channel, dialed at its first send or connect,
    /// for its family only: its sends name where to.
    fn datagram_channel(&mut self) -> Result<u32> {
        if self.channel.is_none() {
            self.dial(&super::any_addr(self.family))?;
        }
        Ok(self.channel.unwrap())
    }

    /// A stream's connect goes on in the background: a non-blocking one's
    /// poll says when it is done, `connect_error` how (requests' connect
    /// timeouts wait so); a blocking one waits for it. A datagram socket's
    /// only names the peer, for sends without an address.
    pub fn connect(&mut self, addr: &[u8], nonblock: bool) -> Result<u64> {
        if addr.len() > SOCKADDR_STORAGE {
            return Err(EINVAL);
        }
        if !self.stream {
            self.datagram_channel()?;
            self.peer = Some(addr.to_vec());
            return Ok(0);
        }
        if !self.connecting {
            // A first connect, or one after a failure: a new connection.
            self.hangup();
            self.dial(addr)?;
            self.peer = Some(addr.to_vec());
            self.connecting = true;
            awaits(self.channel.unwrap(), POLLOUT);
            return Err(if nonblock { EINPROGRESS } else { crate::BLOCK });
        }
        // Asked again; a blocking connect's retry finds it done.
        match self.connected() {
            Ok(false) => Err(if nonblock { EALREADY } else { crate::BLOCK }),
            Ok(true) if nonblock => Err(EISCONN),
            r => r.map(|_| 0),
        }
    }

    /// How a connect that went on is going: done, going on, or failed (and
    /// then not connected): a DIAL again asks the host, as Linux's
    /// repeated connect answers it.
    fn connected(&mut self) -> Result<bool> {
        let id = self.channel.unwrap();
        let peer = self.peer.clone().unwrap();
        match vmm::call(DIAL, id, 0, AGAIN, &[&peer]).0 {
            Err(EALREADY) => {
                awaits(id, POLLOUT);
                Ok(false)
            }
            Ok(_) | Err(EISCONN) => {
                self.connecting = false;
                Ok(true)
            }
            Err(e) => {
                self.connecting = false;
                self.peer = None;
                Err(e)
            }
        }
    }

    /// How a connect that went on went (SO_ERROR): 0 if done or still going
    /// on, or else its error, and then not connected.
    pub fn connect_error(&mut self) -> u32 {
        if self.connecting { self.connected().err().unwrap_or(0) } else { 0 }
    }

    /// A receive (see `super::recv`): a datagram and its sender, or a
    /// stream's bytes, all there are, up to `out`, as Linux's:
    /// edge-triggered readers (tokio) take a short read as drained, so the
    /// VMM's per-call limit mustn't cut it short.
    pub fn recv(&mut self, out: &mut [u8], nonblock: bool, peek: bool) -> Result<Received> {
        let Some(id) = self.channel else { return Err(would_block(nonblock)) };
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let flags = if peek { MSG_PEEK } else { 0 };
        let from_len = if self.stream { 0 } else { SOCKADDR_IN6_SIZE };
        let mut got = 0;
        loop {
            let max = (out.len() - got).min(vmm::MAX_RECV);
            let n = match vmm::call(RECV, id, max as u32, flags, &[]) {
                (Ok(n), data) => {
                    let (from, bytes) = data.split_at(from_len);
                    out[got..got + n].copy_from_slice(&bytes[..n]);
                    if !self.stream {
                        let v4 = super::is_family(from, AF_INET);
                        let from = from[..if v4 { SOCKADDR_IN_SIZE } else { from_len }].to_vec();
                        return Ok(Received { len: n as u64, from, passed: Default::default() });
                    }
                    n
                }
                // A branch's copy lost a datagram channel: nothing comes on
                // it, and the next send dials again.
                (Err(ECONNRESET), _) if !self.stream => {
                    self.hangup();
                    return Err(would_block(nonblock));
                }
                (Err(EAGAIN), _) if got == 0 => {
                    // Read dry (see below); but only a non-blocking receive
                    // makes the event: two blocked receivers would wake
                    // each other forever.
                    if nonblock {
                        crate::proc::notify();
                    }
                    awaits(id, POLLIN);
                    return Err(would_block(nonblock));
                }
                (Err(EAGAIN), _) => break,
                (Err(e), _) if got == 0 => return Err(e),
                // An error after bytes: the bytes now and the error on the
                // next receive or send, as Linux gives them.
                (Err(e), _) => {
                    self.error = Some(e);
                    break;
                }
            };
            got += n;
            // A peek would see the same bytes again.
            if n < max || got == out.len() || peek {
                break;
            }
        }
        // Read dry: what comes next is a new edge for EPOLLET, even before
        // the next epoll_wait looks (as on Linux). A peek leaves the bytes.
        if got < out.len() && !peek {
            crate::proc::notify();
        }
        Ok(Received { len: got as u64, ..Default::default() })
    }

    /// A send, to `to` if not empty (a datagram's), or else to the peer:
    /// what the host's socket takes now, of what fits in one SEND.
    pub fn send(&mut self, bytes: &[u8], to: &[u8], nonblock: bool) -> Result<u64> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let to = match () {
            _ if self.stream => Vec::new(),
            _ if to.is_empty() => self.peer.clone().ok_or(EDESTADDRREQ)?,
            _ if to.len() > SOCKADDR_STORAGE => return Err(EINVAL),
            _ => to.to_vec(),
        };
        let bytes = &bytes[..bytes.len().min(vmm::MAX_SEND - to.len())];
        loop {
            let id =
                if self.stream { self.channel.ok_or(ENOTCONN)? } else { self.datagram_channel()? };
            match vmm::call(SEND, id, to.len() as u32, 0, &[&to, bytes]).0 {
                // A branch's copy lost a datagram channel: dialed again,
                // datagrams having no connection to lose, so a resolver's
                // retry gets through.
                Err(ECONNRESET) if !self.stream => self.hangup(),
                Err(EAGAIN) => {
                    awaits(id, POLLOUT);
                    return Err(would_block(nonblock));
                }
                r => return r.map(|n| n as u64),
            }
        }
    }

    pub fn shutdown(&self, how: u32) -> Result<()> {
        let id = self.channel.ok_or(ENOTCONN)?;
        vmm::call(HANGUP, id, 0, how, &[]).0.map(drop)
    }

    /// Whether it can be read, and written, now; what it can't be is kept,
    /// for `wait` (a poller that found it not ready waits for either).
    pub fn ready(&mut self) -> (bool, bool) {
        let Some(id) = self.channel else { return (self.stream, true) };
        let events = net_wait(0, &[(id, POLLIN | POLLOUT)])[0];
        awaits(id, (POLLIN | POLLOUT) & !events);
        (events & POLLIN != 0, events & POLLOUT != 0)
    }

    /// Hang up the channel, and let it go.
    fn hangup(&mut self) {
        if let Some(id) = self.channel.take() {
            let _ = vmm::call(HANGUP, id, 0, CLOSE, &[]);
            CHANNELS.get().remove(&id);
        }
    }
}

impl Drop for HostSocket {
    fn drop(&mut self) {
        self.hangup();
    }
}

/// Ask the VMM to wait, up to `timeout` ns (time passing as long as that
/// took), until one of `channels` (each a channel and the POLL* events
/// awaited) is ready: what each is ready for (an error or a hangup counts
/// as what it awaits, for whoever reads or writes to find).
fn net_wait(timeout: u64, channels: &[(u32, u32)]) -> Vec<u32> {
    let mut data = timeout.to_le_bytes().to_vec();
    for (id, events) in channels {
        data.extend(id.to_le_bytes());
        data.extend(events.to_le_bytes());
    }
    let (_, answer) = vmm::call(WAIT, 0, 0, 0, &[&data]);
    let events = answer.as_chunks::<4>().0[..channels.len()].iter();
    events.map(|e| u32::from_le_bytes(*e)).collect()
}

/// When no thread can run: wait until a channel one of the threads
/// `blocked` (by tid) waits on is ready, or `timeout` ns (if any) pass.
/// False if they wait on none.
pub fn wait(timeout: Option<u64>, blocked: &[u32]) -> bool {
    let waiting = WAITING.get();
    waiting.retain(|tid, _| blocked.contains(tid));
    let mut awaited = BTreeMap::new();
    for &(id, events) in waiting.values().flatten() {
        if CHANNELS.get().contains(&id) {
            *awaited.entry(id).or_insert(0) |= events;
        }
    }
    if awaited.is_empty() {
        return false;
    }
    let awaited: Vec<(u32, u32)> = awaited.into_iter().collect();
    let ready = net_wait(timeout.unwrap_or(FOREVER), &awaited);
    if ready.iter().any(|&ready| ready != 0) {
        crate::proc::notify();
    }
    true
}
