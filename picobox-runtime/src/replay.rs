//! Replaying a journal: its run again, offline, given the responses it
//! recorded. The guest is deterministic, so the same image, command, and
//! inputs give the same output and calls: replay checks only that the run
//! asks for exactly the responses recorded, then exits by itself.

use crate::journal::{Event, call_name, diverged, event, parse};
use crate::live::HostIo;
use picobox_abi::*;
use picobox_vmm::{Answer, Responder};
use std::error::Error;
use std::io::{self, BufRead, Read};

/// Replays a journal's events: input comes from them; output goes to
/// `host` (a `HostIo` whose stdin is never read), unchecked.
pub struct Replay<H, R> {
    pub(crate) host: H,
    events: R,
    /// The responses given so far: the index.
    at: u64,
    /// The index the VM stops at (`until`).
    until: Option<u64>,
}

impl<'a, H: HostIo> Replay<H, &'a [u8]> {
    pub fn new(host: H, journal: &'a [u8]) -> Result<Self, Box<dyn Error>> {
        let (_, events) = parse(journal)?;
        Ok(Self::from_events(host, events, 0))
    }

    pub fn rest(&self) -> &'a [u8] {
        self.events
    }
}

impl<H: HostIo, R: BufRead> Replay<H, R> {
    /// Responses starting at event `at`.
    pub(crate) fn from_events(host: H, events: R, at: u64) -> Self {
        Replay { host, events, at, until: None }
    }

    /// Stop the run after its `index`-th response (`RunOutcome::Paused`), at
    /// whatever call that was, the journal read up to it: then `rest` is
    /// what is left of it. An index is a count of events (`events`).
    pub fn until(self, index: u64) -> Self {
        Replay { until: Some(index), ..self }
    }

    /// The run exited, which it must only once every response is taken;
    /// returns the host.
    pub fn finish(mut self) -> io::Result<H> {
        if !self.events.fill_buf()?.is_empty() {
            return Err(diverged("the program exited early"));
        }
        Ok(self.host)
    }
}

impl<H: HostIo, R: BufRead> Responder for Replay<H, R> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    /// From the journal: the VM's sockets are never used. The response's op
    /// and channel must be the call's, and it must fit the call (`fits`),
    /// or the run diverged. A POLL's own timeout's event, its channel
    /// count, stands for its response: nothing ready on so many channels,
    /// no host time.
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        _: &mut dyn FnMut(),
    ) -> io::Result<Answer> {
        if self.events.fill_buf()?.is_empty() {
            return Err(diverged("the program asked for input past its end"));
        }
        let frame = event(&mut self.events).map_err(truncated)?;
        let (got, len) = match frame {
            Event::Response(head, len) => (head, len),
            Event::Timeout(channels) => {
                let len = channels as usize * size_of::<u32>();
                (Response { op: POLL, channel: 0, result: 0, time: 0 }, len)
            }
        };
        let Some(to) = data.get_mut(..len) else {
            // Keep rest() at a frame boundary even when the call diverges.
            if matches!(frame, Event::Response(..)) {
                io::copy(&mut self.events.by_ref().take(len as u64), &mut io::sink())?;
            }
            return Err(diverged("a smaller buffer"));
        };
        if matches!(frame, Event::Timeout(_)) {
            to.fill(0);
        } else {
            self.events.read_exact(to).map_err(truncated)?;
        }
        let at = self.at;
        let asked = Response::to(&call, 0, 0);
        if (asked.op, asked.channel) != (got.op, got.channel) {
            let asked = call_name(asked.op, asked.channel);
            let got = call_name(got.op, got.channel);
            return Err(diverged(&format!(
                "event {at}: the run asked {asked}, the recording's response was {got}"
            )));
        }
        if !fits(&call, &got, len) {
            let why =
                format!("event {at}: a response to {call:?} the guest can't be handed: {got:?}");
            return Err(diverged(&why));
        }
        self.at += 1;
        self.host.responded();
        Ok(Answer { response: got, len, pause: self.until == Some(self.at) })
    }
}

fn truncated(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::UnexpectedEof => diverged("the journal is cut short"),
        _ => error,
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
