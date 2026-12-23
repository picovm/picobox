//! Recording a run: each response it is given, written to its journal
//! as it comes (the format is journal.rs's).

use crate::journal::{Header, Prefix};
use crate::live::is_timed_out;
use picobox_abi::*;
use picobox_vmm::{Answer, Responder};
use std::io::{self, Write};

/// Optionally record the responses from `host`, one event per write, so
/// a journal is whole up to the last event even if the run dies.
pub struct Recorder<H, W: Write> {
    pub(crate) host: H,
    pub(crate) recording: Option<Recording<W>>,
    /// The run, from boot (a branch's too: its chain's), which a
    /// checkpoint keeps.
    pub(crate) header: Header,
}

/// A sink and its logical end. Only a named journal can have descendants.
pub(crate) struct Recording<W> {
    out: W,
    pub(crate) prefix: Option<Prefix>,
}

impl<W: Write> Recording<W> {
    pub(crate) fn branch(mut out: W, name: String, parent: Prefix, index: u64) -> io::Result<Self> {
        out.write_all(&parent.branch_frame(index))?;
        let prefix = Prefix { name, end: parent.end };
        Ok(Self { out, prefix: Some(prefix) })
    }
}

impl<H: Responder, W: Write> Recorder<H, W> {
    /// Record to a writer, optionally naming its journal for future branches.
    pub fn new(host: H, mut out: W, header: Header, name: Option<String>) -> io::Result<Self> {
        let boot = header.boot_frame();
        out.write_all(&boot)?;
        let prefix = name.map(|name| Prefix { name, end: boot.len() as u64 });
        Ok(Self { host, header, recording: Some(Recording { out, prefix }) })
    }

    /// The run ended; returns the responder it wrapped.
    pub fn finish(mut self) -> io::Result<H> {
        if let Some(rec) = &mut self.recording {
            rec.out.flush()?;
        }
        Ok(self.host)
    }
}

impl<H: Responder, W: Write> Responder for Recorder<H, W> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    /// Every response, a stop's too: its head, then its data; a POLL's own
    /// timeout as its channel count alone (`is_timed_out`), the guest's, which
    /// a replay makes again.
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<Answer> {
        let answer = self.host.respond(call, data, give_back)?;
        let Some(Recording { out, prefix }) = &mut self.recording else { return Ok(answer) };
        let data = &data[..answer.len];
        let mut head = [0; RESPONSE_HEAD];
        answer.response.write(&mut head);
        let channels;
        let (written_head, written_data) = if is_timed_out(&call, answer.response.result, data) {
            channels = ((data.len() / size_of::<u32>()) as u32).to_le_bytes();
            (&channels[..], &[][..])
        } else {
            (&head[..], data)
        };
        let event_len = written_head.len() + written_data.len();
        let len = (event_len as u32).to_le_bytes();
        crate::write_parts(out, [&len, written_head, written_data])?;
        if let Some(journal) = prefix {
            journal.end += (len.len() + event_len) as u64;
        }
        Ok(answer)
    }
}
