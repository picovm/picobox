//! Replaying a journal: its run again, offline, given the responses it recorded.
//! The guest is deterministic, so the same image, command, and
//! inputs give the same output and calls: replay responds from the
//! journal, and checks only that the run asks for exactly the responses
//! recorded, then exits by itself.
//! Neither output, requests, nor the exit are kept: a replay's exit is
//! its own result.

use crate::journal::{Event, call_name, diverged, event, field, parse};
use picobox_abi::*;
use picobox_vmm::live::HostIo;
use picobox_vmm::{Responder, Then};
use std::error::Error;
use std::io;

/// Replays a journal's events: input comes from them; output goes to
/// `host` (a `HostIo` whose stdin is never read), unchecked.
pub struct Replay<'a, H> {
    pub(crate) host: H,
    /// The whole journal, its header first, and what is left of it.
    journal: &'a [u8],
    events: &'a [u8],
    /// The responses given so far: the index.
    at: usize,
    /// The index the VM stops at (`until`).
    until: Option<usize>,
}

impl<'a, H: HostIo> Replay<'a, H> {
    pub fn new(host: H, journal: &'a [u8]) -> Result<Self, Box<dyn Error>> {
        let (_, events) = parse(journal)?;
        Ok(Replay { host, journal, events, at: 0, until: None })
    }

    /// The replay of a VM already at `index` (a checkpoint's): its
    /// responses up to there given, the next is the one after.
    pub fn starting_at(mut self, index: usize) -> io::Result<Self> {
        for _ in 0..index {
            field(&mut self.events)?;
        }
        Ok(Replay { at: index, ..self })
    }

    /// The journal's length as far as the VM was given it, as `read`
    /// gives it: a recording going on from here is a branch of the
    /// journal there, so it can't go on from responses its VM wasn't given.
    pub fn end(&self) -> u64 {
        (self.journal.len() - self.events.len()) as u64
    }

    /// Stop the run after its `index`-th response (`Ran::Stopped`), at
    /// whatever call that was, the journal read up to it: then `rest` is
    /// what is left of it. An index is a count of events (`events`).
    pub fn until(self, index: usize) -> Self {
        Replay { until: Some(index), ..self }
    }

    pub fn rest(&self) -> &'a [u8] {
        self.events
    }

    /// The run exited, which it must only once every response is taken;
    /// returns the host.
    pub fn finish(self) -> io::Result<H> {
        if !self.events.is_empty() {
            return Err(diverged("the program exited early"));
        }
        Ok(self.host)
    }
}

impl<H: HostIo> Responder for Replay<'_, H> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    /// From the journal, if it responds to this call (its op and channel, in
    /// the response's head): the VM's sockets are never used (the outside
    /// world isn't there); its op and channel must be the call's, and it
    /// must fit the call (`fits`), or the run diverged (or the journal is
    /// corrupted). A POLL's own timeout's
    /// event, its channel count, stands for its response: nothing ready on
    /// so many channels, no host time (a POLL awaiting another count fails
    /// `fits`; another call, given a POLL's on channel 0, fails as one).
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        _: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)> {
        if self.events.is_empty() {
            return Err(diverged("the program asked for input past its end"));
        }
        let nothing_ready;
        let (got, recorded) = match event(&mut self.events)? {
            Event::Response(got, recorded) => (got, recorded),
            Event::Timeout(channels) => {
                nothing_ready = vec![0; channels as usize * size_of::<u32>()];
                (Response { op: POLL, channel: 0, result: 0, time: 0 }, &nothing_ready[..])
            }
        };
        let asked = Response::to(&call, 0, 0);
        if (asked.op, asked.channel) != (got.op, got.channel) {
            let at = self.at;
            let asked = call_name(asked.op, asked.channel);
            let got = call_name(got.op, got.channel);
            return Err(diverged(&format!(
                "event {at}: the run asked {asked}, the recording's response was {got}"
            )));
        }
        if !fits(&call, &got, recorded.len()) {
            let at = self.at;
            let why =
                format!("event {at}: a response to {call:?} the guest can't be handed: {got:?}");
            return Err(diverged(&why));
        }
        self.at += 1;
        let to = data.get_mut(..recorded.len()).ok_or_else(|| diverged("a smaller buffer"))?;
        to.copy_from_slice(recorded);
        let then = if self.until == Some(self.at) { Then::Stop } else { Then::Run };
        Ok((got, recorded.len(), then))
    }
}

/// Whether a recorded `response` (its head, and `len` bytes of data) fits
/// `call` as the run asks it now: a read's count at most what it asked, an
/// accept's channel the one it named, a POLL's data a word for each pair,
/// and the host's time only where input comes (`can_bring_input`). A run
/// that asks otherwise than the recorded one did has diverged.
fn fits(call: &Hypercall, response: &Response, len: usize) -> bool {
    let result = response.result;
    let fits = match *call {
        Hypercall::Recv { most, .. } => result <= most as i64,
        Hypercall::Accept { into, .. } => result < 0 || result == into.number() as i64,
        Hypercall::Poll { channels, .. } => result >= 0 && len == channels.len() * size_of::<u32>(),
        _ => true,
    };
    fits && (response.time == 0 || call.can_bring_input())
}
