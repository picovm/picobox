//! Recording a run: each response it is given, written to its journal
//! as it comes (the format is journal.rs's).

use crate::journal::{Header, Origin, Prefix, frame};
use picobox_abi::*;
use picobox_vmm::live::timed_out;
use picobox_vmm::{Responder, Then};
use std::io::{self, IoSlice, Write};

/// Records a run to `out` while `host` serves it, an event per write, so
/// a journal is whole up to the last event even if the run dies.
pub struct Recorder<H, W: Write> {
    pub(crate) host: H,
    pub(crate) out: W,
    /// The run, from boot (a branch's too: its chain's), which a
    /// checkpoint keeps.
    pub(crate) header: Header,
    /// The journal recorded, by name, and its length so far, as `read`
    /// gives it (a branch's, its parent's up to its end too): a branch of
    /// it starts there. A restore's or a replay's snapshot, which records
    /// nothing itself, has the one it points at. None for a run recorded
    /// to no file.
    pub(crate) journal: Option<Prefix>,
}

impl<H: Responder, W: Write> Recorder<H, W> {
    /// A recording to `out`, the file `journal` names, if any.
    pub fn new(host: H, mut out: W, header: &Header, journal: Option<String>) -> io::Result<Self> {
        let boot = frame(&Origin::Boot(header.clone()));
        out.write_all(&boot)?;
        let journal = journal.map(|name| Prefix { name, end: boot.len() as u64 });
        Ok(Recorder { host, out, header: header.clone(), journal })
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// Record to `out` from now on, a forked copy's own journal, `name`,
    /// a file beside this one's: a header pointing at this one as far as
    /// it is now, then the responses from here. Only a recorded run's.
    pub fn branch(&mut self, mut out: W, name: String) -> io::Result<()> {
        let journal = self.journal.as_mut().expect("a recorded run");
        out.write_all(&frame(&journal.branch()))?;
        self.out = out;
        journal.name = name;
        Ok(())
    }

    /// The journal recorded, if any, and its length so far (`journal`).
    pub fn journal(&self) -> Option<&Prefix> {
        self.journal.as_ref()
    }

    /// The run ended; returns the responder it wrapped.
    pub fn finish(mut self) -> io::Result<H> {
        self.out.flush()?;
        Ok(self.host)
    }
}

impl<H: Responder, W: Write> Responder for Recorder<H, W> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    /// Every response, a stop's too: its head, then its data; a POLL's own
    /// timeout as its channel count alone (`timed_out`), the guest's, which
    /// a replay makes again.
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)> {
        let (head, n, then) = self.host.respond(call, data, give_back)?;
        let mut head_bytes = [0; RESPONSE_HEAD];
        head.write(&mut head_bytes);
        let channels;
        let (written_head, written_data) = if timed_out(&call, head.result, &data[..n]) {
            channels = ((n / size_of::<u32>()) as u32).to_le_bytes();
            (&channels[..], &[][..])
        } else {
            (&head_bytes[..], &data[..n])
        };
        let event_len = written_head.len() + written_data.len();
        let len = (event_len as u32).to_le_bytes();
        // `framed`'s bytes in one writev, the data not copied (a RECV's is
        // up to MAX_RECV): a response is in the file whole or not at all.
        let mut event =
            [IoSlice::new(&len), IoSlice::new(written_head), IoSlice::new(written_data)];
        let mut parts = &mut event[..];
        while !parts.is_empty() {
            let written = match self.out.write_vectored(parts) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                written => written?,
            };
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            IoSlice::advance_slices(&mut parts, written);
        }
        if let Some(journal) = &mut self.journal {
            journal.end += (len.len() + event_len) as u64;
        }
        Ok((head, n, then))
    }
}
