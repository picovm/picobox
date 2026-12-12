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

use crate::socket::{self, Received};
use crate::{Global, Result, proc, sched, vmm, would_block};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::net::SocketAddr;
use kernook_abi::{
    DIAL, DIAL_AGAIN, DIAL_DATAGRAM, DIAL_STREAM, EDGE, FIRST_DIALED, FOREVER, HANGUP,
    HANGUP_CLOSE, MAX_RECV, RECV, SEND, SOCKADDR_IN6_SIZE, STDIN,
};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::*;

/// The channels dialed, each with when it had its last edge (WAIT's
/// EDGE), for EPOLLET: an edge on a channel ready already is new bytes
/// (or room), which no change of what it is ready for shows.
static CHANNELS: Global<BTreeMap<u32, u64>> = Global::new(BTreeMap::new());
/// `CHANNELS`' mark for a channel the VMM no longer knows (a branch's copy
/// of one), set at its reset's EDGE. The VMM answers EDGE for it at every
/// WAIT after; each sets this same mark again, so `edges` doesn't move and
/// an EPOLLET entry sees the reset once. `wait` leaves such a channel out.
const GONE: u64 = u64::MAX;

/// The host channels the last WAIT listed (the current poll's, for
/// `ask`), sorted, with the events it awaited, and what each is ready
/// for: one WAIT for all of them, and each socket's `ready` takes its
/// answer. A WAIT is a VM exit, and one per socket was most of what idle
/// Chromes' VM did (their epoll_waits retried over ten sockets each:
/// the measurements, "An idle Chrome").
static ASKED: Global<Vec<(u32, u32)>> = Global::new(Vec::new());
static ANSWERS: Global<Vec<u32>> = Global::new(Vec::new());

/// The current syscall found `channel` not ready for `events` (or awaits
/// its next EDGE): what its thread waits on if it blocks (`wait`).
pub fn awaits(channel: u32, events: u32) {
    proc::current().awaits.push((channel, events));
    sched::waits_on(sched::wake_bit(channel as usize));
}

/// An internet socket's connection, which the VMM holds: a channel once
/// it connects (or, a datagram socket's, once it sends), hung up with it.
pub struct Outbound {
    pub(crate) channel: Option<u32>,
    pub(crate) stream: bool,
    family: u32,
    /// The peer's address, once connected (or connecting).
    pub(crate) peer: Option<SocketAddr>,
    /// A connect whose outcome the program hasn't had yet (connect again,
    /// or SO_ERROR, tells it).
    pub(crate) connecting: bool,
    /// An error a receive took after bytes, for the next.
    error: Option<u32>,
}

impl Outbound {
    pub fn new(family: u32, ty: u32) -> Outbound {
        let stream = ty == SOCK_STREAM;
        Outbound { channel: None, stream, family, peer: None, connecting: false, error: None }
    }

    /// Dial `to` on a new channel, the lowest free one (a stream's connect
    /// goes on); an error dials nothing. No more than one WAIT carries
    /// (`vmm::WAIT_ROOM`): one past them could never be waited on. Refused
    /// as a connect is when Linux's local ports run out.
    fn dial(&mut self, to: &[u8]) -> Result<()> {
        let channels = CHANNELS.get();
        if channels.len() == vmm::WAIT_ROOM {
            crate::missing!("more than {} host channels at once", vmm::WAIT_ROOM);
            return Err(EADDRNOTAVAIL);
        }
        let id = (FIRST_DIALED..).find(|id| !channels.contains_key(id)).unwrap();
        let kind = if self.stream { DIAL_STREAM } else { DIAL_DATAGRAM };
        vmm::call(DIAL, id, 0, kind, &[to]).0?;
        channels.insert(id, 0);
        self.channel = Some(id);
        Ok(())
    }

    /// A datagram socket's channel, dialed at its first send or connect,
    /// for its family only (a sockaddr's first field): its sends name
    /// where to.
    fn datagram_channel(&mut self) -> Result<u32> {
        if self.channel.is_none() {
            self.dial(&(self.family as u16).to_le_bytes())?;
        }
        Ok(self.channel.unwrap())
    }

    /// A stream's connect goes on in the background: a non-blocking one's
    /// poll says when it is done, SO_ERROR how (requests' connect
    /// timeouts wait so); a blocking one waits for it. A datagram socket's
    /// only names the peer, for sends without an address.
    pub fn connect(&mut self, addr: SocketAddr, nonblock: bool) -> Result<u64> {
        if !self.stream {
            self.datagram_channel()?;
            self.peer = Some(addr);
            return Ok(0);
        }
        if !self.connecting {
            // A first connect, or one after a failure: a new connection.
            self.hangup();
            self.dial(&socket::sockaddr(addr))?;
            self.peer = Some(addr);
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
    pub fn connected(&mut self) -> Result<bool> {
        let id = self.channel.unwrap();
        match vmm::call(DIAL, id, 0, DIAL_AGAIN, &[&socket::sockaddr(self.peer.unwrap())]).0 {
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

    /// A receive (see `socket::recv`): a datagram and its sender, or a
    /// stream's bytes, all there are, up to `out`, as Linux's:
    /// edge-triggered readers (tokio) take a short read as drained, so the
    /// VMM's per-call limit mustn't cut it short. With `more`, bytes went
    /// to this receive already (`socket::recvmsg`'s next part): what there
    /// is now, and an error kept for the next.
    pub fn recv(
        &mut self,
        out: &mut [u8],
        nonblock: bool,
        peek: bool,
        more: bool,
    ) -> Result<Received> {
        let Some(id) = self.channel else {
            // A stream never connected; a datagram socket waits for one sent to it.
            return Err(if self.stream { ENOTCONN } else { would_block(nonblock) });
        };
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let flags = if peek { MSG_PEEK } else { 0 };
        let from_len = if self.stream { 0 } else { SOCKADDR_IN6_SIZE };
        let mut got = 0;
        loop {
            let max = (out.len() - got).min(MAX_RECV);
            let n = match vmm::call(RECV, id, max as u32, flags, &[]) {
                (Ok(n), data) => {
                    let (from, bytes) = data.split_at(from_len);
                    out[got..got + n].copy_from_slice(&bytes[..n]);
                    if !self.stream {
                        let from = socket::sockaddr(socket::inet_addr(from).unwrap());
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
                (Err(EAGAIN), _) if got == 0 && !more => {
                    awaits(id, POLLIN);
                    return Err(would_block(nonblock));
                }
                (Err(EAGAIN), _) => break,
                (Err(e), _) if got == 0 && !more => return Err(e),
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
        Ok(Received { len: got as u64, ..Default::default() })
    }

    /// A send, to `to` if not empty (a datagram's), or else to the peer:
    /// what the host's socket takes now, of what fits in one SEND.
    pub fn send(&mut self, bytes: &[u8], to: &[u8], nonblock: bool) -> Result<u64> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let to = if self.stream {
            Vec::new()
        } else if to.is_empty() {
            socket::sockaddr(self.peer.ok_or(EDESTADDRREQ)?)
        } else {
            to.to_vec()
        };
        let bytes = &bytes[..bytes.len().min(vmm::MAX_SEND - to.len())];
        loop {
            let id =
                if self.stream { self.channel.ok_or(EPIPE)? } else { self.datagram_channel()? };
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

    /// Whether it can be read, and written, now (its channel's answer to
    /// the poll's `ask`), and its error or hangup; what it can't be is
    /// kept, for `wait` (a poller that found it not ready waits for either).
    pub fn ready(&mut self) -> ((bool, bool), u32) {
        // A datagram socket's before it sends (a stream's is `socket::ready`'s).
        let Some(id) = self.channel else { return ((false, true), 0) };
        let at = ASKED.get().binary_search_by_key(&id, |&(id, _)| id).unwrap();
        let events = ANSWERS.get()[at];
        awaits(id, (POLLIN | POLLOUT) & !events);
        ((events & POLLIN != 0, events & POLLOUT != 0), events & (POLLERR | POLLHUP))
    }

    /// Hang up the channel, and let it go.
    fn hangup(&mut self) {
        if let Some(id) = self.channel.take() {
            let _ = vmm::call(HANGUP, id, 0, HANGUP_CLOSE, &[]);
            CHANNELS.get().remove(&id);
        }
    }
}

impl Drop for Outbound {
    fn drop(&mut self) {
        self.hangup();
    }
}

/// Ask the VMM once what `channels` (a poll's, a channel maybe more than
/// once) are ready for now, for their sockets' `ready`.
pub fn ask(channels: impl Iterator<Item = u32>) {
    wait_for(0, channels.map(|id| (id, POLLIN | POLLOUT | EDGE)));
}

/// When no thread can run: wait until a channel the blocked threads wait
/// on (`awaited`, theirs together) is ready, or `timeout` ns (if any)
/// pass. The ready ones' keys (`sched::wake_bit`; 0: none), whose waiters the
/// scheduler wakes; None if no channel was awaited (no WAIT made).
pub fn wait(timeout: Option<u64>, awaited: impl Iterator<Item = (u32, u32)>) -> Option<u64> {
    // A gone channel's reset, taken, was all it had (an EPOLLET entry
    // awaits more). STDIN is never in CHANNELS.
    let known = |id| id == STDIN || CHANNELS.get().get(&id).is_some_and(|&e| e != GONE);
    let awaited = awaited.filter(|&(id, _)| known(id));
    let ready = wait_for(timeout.unwrap_or(FOREVER), awaited);
    (!ASKED.get().is_empty()).then_some(ready)
}

/// One WAIT for `channels` and the events each awaits, a channel listed
/// twice (two threads' waits, a poll's two fds of a socket) once, for
/// both's events, so many threads waiting on the same channels don't
/// outgrow HYPERCALL_BUF; the answers in ANSWERS. The ready ones' keys
/// (`sched::wake_bit`; 0: none).
fn wait_for(timeout: u64, channels: impl Iterator<Item = (u32, u32)>) -> u64 {
    let (asked, answers) = (ASKED.get(), ANSWERS.get());
    asked.clear();
    asked.extend(channels);
    answers.clear();
    if asked.is_empty() {
        return 0;
    }
    asked.sort_unstable();
    asked.dedup_by(|(id, events), (kept, all)| {
        let duplicate = id == kept;
        if duplicate {
            *all |= *events;
        }
        duplicate
    });
    answers.extend(vmm::wait(timeout, asked));
    let mut ready = 0;
    for (&(id, _), &events) in asked.iter().zip(answers.iter()) {
        let key = sched::wake_bit(id as usize);
        if events & EDGE != 0 {
            // A thread may wait for it (an EPOLLET entry, poll.rs), which
            // the VMM won't answer again: the edge is taken.
            sched::wake(key);
            let last = if events & POLLNVAL != 0 { GONE } else { sched::wake_count() };
            *CHANNELS.get().get_mut(&id).unwrap() = last;
        }
        if events != 0 {
            ready |= key;
        }
    }
    ready
}

/// When channel `id` had its last edge (the event count then, so a
/// channel dialed again doesn't repeat one): an EPOLLET entry on its
/// socket reports what is ready again once it moved.
pub fn edges(id: u32) -> u64 {
    CHANNELS.get()[&id]
}
