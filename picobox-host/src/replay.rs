//! Replaying a journal: its run again, offline, given the responses it recorded.
//! The guest is deterministic, so the same image, command, and
//! inputs give the same output and calls: replay responds from the
//! journal, and checks only that the run asks for exactly the responses
//! recorded, then exits by itself.
//! Neither output, requests, nor the exit are kept: a replay's exit is
//! its own result.

use crate::journal::{
    Header, Parent, branch_header, call_name, diverged, field, parse, timeout_channels,
    timeout_event,
};
use crate::record::Record;
use picobox_abi::*;
use picobox_vmm::live::Source;
use picobox_vmm::{Responder, Then, check_response};
use std::borrow::Cow;
use std::error::Error;
use std::io::{self, Write};

/// Replays a journal's events: input comes from them; output goes to
/// `host` (a `Source` whose stdin is never read), unchecked.
pub struct Replay<'a, H> {
    pub(crate) host: H,
    /// The whole journal, its header first, and what is left of it.
    journal: &'a [u8],
    header: Header,
    events: &'a [u8],
    /// The responses given so far: the index.
    at: usize,
    /// The index the VM stops at (`until`).
    until: Option<usize>,
}

impl<'a, H: Source> Replay<'a, H> {
    pub fn new(host: H, journal: &'a [u8]) -> Result<Self, Box<dyn Error>> {
        let (header, events) = parse(journal)?;
        Ok(Replay { host, journal, header, events, at: 0, until: None })
    }

    /// The replay of a VM already at `index` (a checkpoint's): its
    /// responses up to there given, the next is the one after.
    pub fn from(mut self, index: usize) -> io::Result<Self> {
        for _ in 0..index {
            field(&mut self.events)?;
        }
        Ok(Replay { at: index, ..self })
    }

    /// A recording going on from here to `out`, a file beside the
    /// journal `parent` (the one replayed), served by `host`: a branch of
    /// it as far as the VM was given it, its header pointing there, then
    /// `host`'s responses. Only a replay makes one, so a recording can't
    /// go on from responses its VM wasn't given. Its journal, which its
    /// branches point at, is `parent` there (a snapshot's: it runs
    /// nothing).
    pub fn record<L: Responder, W: Write>(
        self,
        host: L,
        mut out: W,
        parent: &str,
    ) -> io::Result<Record<L, W>> {
        let end = (self.journal.len() - self.events.len()) as u64;
        out.write_all(&branch_header(&self.header, parent, end))?;
        let journal = Some(Parent { name: parent.into(), end });
        Ok(Record { host, out, header: self.header, journal })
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

impl<H: Source> Responder for Replay<'_, H> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    /// From the journal, if it responds to this call (its op and channel, in
    /// the response's head): the VM's sockets are never used (the outside
    /// world isn't there); one that doesn't fit the call (`check_response`) is a
    /// corrupted journal's, or a diverged run's. A POLL's own timeout's
    /// event, its channel count, is made a response here (`timeout_event`).
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        _: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)> {
        if self.events.is_empty() {
            return Err(diverged("the program asked for input past its end"));
        }
        let event = field(&mut self.events)?;
        let bytes: Cow<[u8]> = match timeout_channels(event) {
            Some(channels) => timeout_event(channels).into(),
            None => event.into(),
        };
        let (asked, got) = (Response::to(&call, 0, 0), Response::read(&bytes));
        if (asked.op, asked.channel) != (got.op, got.channel) {
            let at = self.at;
            let asked = call_name(asked.op, asked.channel);
            let got = call_name(got.op, got.channel);
            return Err(diverged(&format!(
                "event {at}: the run asked {asked}, the recording's response was {got}"
            )));
        }
        let recorded = &bytes[RESPONSE_HEAD..];
        let at = self.at;
        check_response(&call, &got, recorded.len())
            .map_err(|e| diverged(&format!("event {at}: {e}")))?;
        self.at += 1;
        let to = data.get_mut(..recorded.len()).ok_or_else(|| diverged("a smaller buffer"))?;
        to.copy_from_slice(recorded);
        let then = if self.until == Some(self.at) { Then::Stop } else { Then::Run };
        Ok((got, recorded.len(), then))
    }
}
