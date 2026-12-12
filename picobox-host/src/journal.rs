//! Journals: what a run took in, to replay it. A journal is the abi's
//! messages to the guest in order, and nothing from it: first a header, a
//! length (u32) and the bytes: the image's name, NUL-ended, then the boot
//! block the guest is handed first (abi's bytes: what ran, when, with
//! which seed), then the parent's name, NUL-ended, and its end (a u64):
//! empty and 0 but for a branch's (`header_frame`), then the event its
//! branches were counted by (a u64, 0 if none); then the events, each
//! a response from outside (`Host::respond`'s, all that comes in, stdin
//! and the network, with the host's time where something came,
//! `time.md`), as written into the hypercall buffer, a length (u32) and
//! those bytes, but a POLL's own timeout, which brings nothing and is held
//! as its channel count alone, a u32 (`timed_out`, `timeout_channels`):
//! replay makes its response again; and with `--preempt`, each place the
//! run was preempted, `PREEMPTION` then its `Stop` (`preempt.rs`), which a
//! replay lands on. A branch's file holds only its own
//! events: its journal is its parent's up to the end, then them (`read`).
//! The guest is deterministic, so the same image, command, seed, and
//! inputs give the same output and calls: replay responds from the
//! journal, and checks only that the run asks for exactly the responses
//! recorded, then exits by itself.
//! Neither output, requests, nor the exit are kept: a replay's exit is
//! its own result.

use crate::Run;
use crate::preempt::{Next, Preempts, RCX, RSP, Stop};
use picobox_abi::*;
use picobox_vmm::respond::{Source, timed_out};
use picobox_vmm::{Host, Then, check_response};
use std::borrow::Cow;
use std::error::Error;
use std::fs;
use std::io::{self, IoSlice, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// What a journal ran: enough, with the image, to run it again.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// The image: its manifest digest (hex), as `pbox run` records it.
    pub image: String,
    pub run: Run,
    /// The raw PMU event its guest user-mode conditional branches were
    /// counted by (`preempt::event`), which a replay needs to count alike:
    /// None if they weren't.
    pub counter: Option<u64>,
}

/// Where a branch's journal starts (a checkpoint's is where it was
/// taken): the journal `name` (beside the branch's file, or a full path)
/// up to `end`, a byte offset in it as `read` gives it. The parent only
/// grows, so that much of it never changes; and it is never rewritten or
/// removed while a branch points at it (`journals.md`).
pub struct Parent {
    pub name: String,
    pub end: u64,
}

impl Parent {
    /// The parent's journal up to the end, read in `dir` (the branch's) if
    /// its name isn't a full path, below the branches `below` (`read_below`;
    /// none for a checkpoint's).
    pub fn journal(&self, dir: &Path, below: &mut Vec<FileId>) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut journal = read_below(&dir.join(&self.name), below)?;
        if journal.len() < self.end as usize {
            return Err(format!("{}: cut short", self.name).into());
        }
        journal.truncate(self.end as usize);
        Ok(journal)
    }
}

/// `header` as a journal's first frame, framed by its length (u32): the
/// image, NUL-ended, then the boot block the run hands its guest first
/// (abi's bytes, `Run::boot_block`), but for two fields that aren't the
/// run's: the metadata's place (the image gives it: a replay finds it
/// again) and the console flag (a replay writes its console as it asks), each 0; then
/// `parent`'s name, NUL-ended, and its end (none: empty, and 0).
pub(crate) fn header_frame(header: &Header, parent: Option<&Parent>) -> Vec<u8> {
    let (name, end) = parent.map_or(("", 0), |p| (p.name.as_str(), p.end));
    let boot = header.run.boot_block(0, false);
    let counter = header.counter.unwrap_or(0).to_le_bytes();
    let parts: [&[u8]; 7] =
        [header.image.as_bytes(), &[0], &boot, name.as_bytes(), &[0], &end.to_le_bytes(), &counter];
    framed(&parts.concat())
}

/// The header of a branch's journal, a file beside its parent's
/// (`parent`, a path), which it names by its file name, so that a
/// directory moved whole still reads.
fn branch_header(header: &Header, parent: &str, end: u64) -> Vec<u8> {
    let name = Path::new(parent).file_name().unwrap().to_string_lossy().into_owned();
    header_frame(header, Some(&Parent { name, end }))
}

/// `bytes` framed as a journal's events are (a checkpoint's header too):
/// their length (u32), then them (read back by `field`).
fn framed(bytes: &[u8]) -> Vec<u8> {
    [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
}

/// Records a run to `out` while `host` serves it, an event per write, so
/// a journal is whole up to the last event even if the run dies.
pub struct Record<H, W: Write> {
    host: H,
    out: W,
    header: Header,
    /// The journal's length so far, as `read` gives it (a branch's,
    /// its parent's up to its end too): a branch of it starts there.
    end: u64,
    /// A preemption raised and the kernel's clock then, its event held
    /// until the kernel is known to have yielded there (`Preempts::settle`).
    raised: Option<(Stop, u64)>,
}

impl<H: Host, W: Write> Record<H, W> {
    pub fn new(host: H, mut out: W, header: &Header) -> io::Result<Self> {
        let frame = header_frame(header, None);
        out.write_all(&frame)?;
        Ok(Record { host, out, header: header.clone(), end: frame.len() as u64, raised: None })
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Record to `out` from now on, a forked copy's own journal, a file
    /// beside this one's, `parent`: a header pointing at `parent` as far
    /// as it is now, then the responses from here.
    pub fn branch(&mut self, mut out: W, parent: &str) -> io::Result<()> {
        out.write_all(&branch_header(&self.header, parent, self.end))?;
        self.out = out;
        Ok(())
    }

    /// The journal's length so far (`end`).
    pub fn end(&self) -> u64 {
        self.end
    }

    /// The run ended; returns the host.
    pub fn finish(mut self) -> io::Result<H> {
        self.out.flush()?;
        Ok(self.host)
    }
}

impl<H: Preempts, W: Write> Preempts for Record<H, W> {
    fn next_stop(&mut self) -> Next {
        self.host.next_stop()
    }

    fn still(&self) -> std::time::Duration {
        self.host.still()
    }

    fn kick_in_handler(&self) -> bool {
        self.host.kick_in_handler()
    }

    /// Held until settled.
    fn preempted(&mut self, stop: &Stop, clock: u64) -> io::Result<()> {
        self.raised = Some((stop.clone(), clock));
        self.host.preempted(stop, clock)
    }

    /// Where the run was preempted, an event of its own, if the kernel
    /// yielded there (its clock moved: a yield is charged); one that
    /// didn't changed nothing, and a replay needs none.
    fn settle(&mut self, clock: u64) -> io::Result<()> {
        if let Some((stop, then)) = self.raised.take()
            && clock != then
        {
            let event = framed(&preemption_event(&stop));
            self.out.write_all(&event)?;
            self.end += event.len() as u64;
        }
        self.host.settle(clock)
    }
}

impl<H: Host, W: Write> Host for Record<H, W> {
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
        self.end += (len.len() + event_len) as u64;
        Ok((head, n, then))
    }
}

/// The journal at `path` whole, as one file holding it all would: a
/// branch's is its parent's up to its end (read so in turn), then the
/// responses in its file. The one reader of a journal's file: replay,
/// `--at`, a restore, and `pbox journal` take its bytes.
pub fn read(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    read_below(path, &mut Vec::new())
}

/// A file as its device and inode, whatever name reaches it.
pub type FileId = (u64, u64);

/// `read`, for the parent of the branches `below` (their files): one of
/// them again is a cycle, a branch moved over its parent's name (`mv
/// j.abc j`), refused rather than followed until the stack overflows.
fn read_below(path: &Path, below: &mut Vec<FileId>) -> Result<Vec<u8>, Box<dyn Error>> {
    let named = |e| format!("{}: {e}", path.display());
    let file = fs::metadata(path).map_err(named)?;
    let id = (file.dev(), file.ino());
    if below.contains(&id) {
        return Err(format!("{}: a branch of itself", path.display()).into());
    }
    below.push(id);
    let bytes = fs::read(path).map_err(named)?;
    let mut responses = &bytes[..];
    let Some(parent) = header(field(&mut responses)?)?.1 else { return Ok(bytes) };
    let mut journal = parent.journal(path.parent().unwrap(), below)?;
    journal.extend_from_slice(responses);
    Ok(journal)
}

/// Where a branch's own events begin in what `read` gives of it: the
/// byte its parent's part ends at (`Parent::end`), from its own file's
/// bytes `file`; none for a journal not a branch.
pub fn parent_end(file: &[u8]) -> Result<Option<usize>, Box<dyn Error>> {
    let mut responses = file;
    Ok(header(field(&mut responses)?)?.1.map(|parent| parent.end as usize))
}

/// Split a journal (as `read` gives it) into its header and the responses
/// after.
pub fn parse(journal: &[u8]) -> Result<(Header, &[u8]), Box<dyn Error>> {
    let mut responses = journal;
    Ok((header(field(&mut responses)?)?.0, responses))
}

/// A header frame's bytes (past its length) back into its `Header`, its
/// boot block by abi's `read_boot` (its run in the entrypoint's EXEC,
/// CONTROL's first message), and
/// its parent.
pub(crate) fn header(bytes: &[u8]) -> Result<(Header, Option<Parent>), Box<dyn Error>> {
    let nul = bytes.iter().position(|&b| b == 0).ok_or("not a journal")?;
    let after_image = &bytes[nul + 1..];
    let (after_image, counter) = after_image.split_last_chunk::<8>().ok_or("not a journal")?;
    let counter = Some(u64::from_le_bytes(*counter)).filter(|&event| event != 0);
    let (block, parent_end) = after_image.split_last_chunk::<8>().ok_or("not a journal")?;
    if block.len() < size_of::<Boot>() {
        return Err("not a journal".into());
    }
    let (boot, control) = read_boot(block);
    let (&flags, payload) = control[picobox_init::HEAD..].split_first().ok_or("not a journal")?;
    let (argc, envc, strings) = picobox_init::command(payload);
    let mut strings = strings.split(|&b| b == 0).map(|s| String::from_utf8(s.to_vec()));
    let mut take = |n| strings.by_ref().take(n).collect::<Result<Vec<_>, _>>();
    let cwd = take(1)?.concat();
    let user = take(1)?.concat();
    let run = Run {
        cmd: take(argc)?,
        env: take(envc)?,
        cwd,
        user,
        boot_time_ns: boot.boot_time_ns,
        seed: boot.seed,
        ram: boot.ram,
        serve: flags & picobox_init::BACKGROUND != 0,
    };
    let after = &block[size_of::<Boot>() + control.len()..];
    let name = String::from_utf8(after.strip_suffix(&[0]).ok_or("not a journal")?.to_vec())?;
    let parent = (!name.is_empty()).then(|| Parent { name, end: u64::from_le_bytes(*parent_end) });
    Ok((Header { image: String::from_utf8(bytes[..nul].to_vec())?, run, counter }, parent))
}

/// An event of a journal: a response and its data, or a POLL's own
/// timeout, its channel count (`timeout_channels`).
#[derive(Debug, PartialEq)]
pub enum Event<'a> {
    Response(Response, &'a [u8]),
    Timeout(u32),
    Preemption(Stop),
}

/// A preemption's event begins with this, where a response's op is: no
/// call's.
const PREEMPTION: u32 = u32::MAX;

/// A preemption's event's bytes: `PREEMPTION`, the count, the registers.
fn preemption_event(stop: &Stop) -> Vec<u8> {
    let words = [stop.branches].into_iter().chain(stop.regs);
    let words = words.flat_map(u64::to_le_bytes);
    PREEMPTION.to_le_bytes().into_iter().chain(words).collect()
}

/// The stop a preemption's event holds, if `event` is one.
fn preemption(event: &[u8]) -> Option<Stop> {
    let (tag, words) = event.split_first_chunk::<4>()?;
    if u32::from_le_bytes(*tag) != PREEMPTION {
        return None;
    }
    let mut words = words.as_chunks::<8>().0.iter().map(|w| u64::from_le_bytes(*w));
    let branches = words.next()?;
    let regs = words.collect::<Vec<_>>().try_into().ok()?;
    Some(Stop { branches, regs })
}

/// A journal's events (after its header), in order: the whole ones, so
/// their count is an index (`Replay::until`), such as after the commands
/// so far of a journal still being written.
pub fn events(mut events: &[u8]) -> impl Iterator<Item = Event<'_>> {
    std::iter::from_fn(move || {
        let bytes = field(&mut events).ok()?;
        if let Some(stop) = preemption(bytes) {
            return Some(Event::Preemption(stop));
        }
        Some(match timeout_channels(bytes) {
            Some(channels) => Event::Timeout(channels),
            None => Event::Response(Response::read(bytes), &bytes[RESPONSE_HEAD..]),
        })
    })
}

/// The commands among a journal's events, as a history of them would
/// show them: each RECV on CONTROL (the kernel's, for init's read) that begins
/// with an EXEC message, at its index, its host time (ns since 1970),
/// with its arguments. The server
/// gives one message at a time, so a RECV starts at one; an EXEC longer
/// than the kernel's RECV (`MAX_RECV`) spans two, its arguments cut
/// short: the two are not joined, a known loss.
pub fn commands(recorded: &[u8]) -> Vec<(usize, u64, Vec<String>)> {
    let read = |(at, event): (usize, Event)| match event {
        Event::Response(Response { op: RECV, channel: CONTROL, time, .. }, data)
            if data.first() == Some(&picobox_init::EXEC) =>
        {
            let message = data.get(picobox_init::HEAD..).unwrap_or_default();
            Some((at, time, crate::env::argv(message)))
        }
        _ => None,
    };
    events(recorded).enumerate().filter_map(read).collect()
}

/// A journal as a person reads it (`pbox journal`), with no VM: a line
/// per thing to recognize, each at its index (the events before it,
/// as `--at` counts): stdin's inputs, a stdin with none yet (where a stop
/// or a wait was), stdin's end, a DIAL's or LISTEN's result, and each run of reads on
/// one dialed channel as one line (its bytes counting peeks and a
/// datagram's sender too); POLLs and other responses with no data left
/// out. `verbose`: every response instead, a POLL's own timeout (its
/// channel count, `timed_out`) as "timeout".
pub fn show(journal: &[u8], verbose: bool) -> Result<String, Box<dyn Error>> {
    let (_, all) = parse(journal)?;
    let first = events(all)
        .find_map(|event| match event {
            Event::Response(Response { time, .. }, _) if time > 0 => Some(time),
            _ => None,
        })
        .unwrap_or(0);
    let secs = |t: u64| (t.saturating_sub(first)) as f64 / 1e9;
    let mut out = String::new();
    let mut reads: Option<ReadRun> = None;
    let flush = |reads: &mut Option<ReadRun>, out: &mut String| {
        if let Some(ReadRun { at, channel, reads, bytes, first, last }) = reads.take() {
            let span = secs(last) - secs(first);
            *out +=
                &format!("{at:>8}  RECV on {channel}: {reads} reads, {bytes} bytes, {span:.3} s\n");
        }
    };
    for (at, event) in events(all).enumerate() {
        let (Response { op, channel, result, time }, data) = match event {
            Event::Response(response, data) => (response, data),
            Event::Timeout(channels) => {
                if verbose {
                    let len = channels as usize * size_of::<u32>();
                    out += &format!(
                        "{at:>8} {:>10} {:<14} {:>8} {len:>6} \n",
                        "-", "POLL on 0", "timeout"
                    );
                }
                continue;
            }
            Event::Preemption(stop) => {
                // Its thread by its stack, and how far a `rep` it stopped had to go.
                let (rip, rsp, rcx) = (stop.rip(), stop.regs[RSP], stop.regs[RCX]);
                let place = format!("rip {rip:x}, rsp {rsp:x}, rcx {rcx}");
                out += &format!("{at:>8}  preempted at {} branches, {place}\n", stop.branches);
                continue;
            }
        };
        if verbose {
            let t = if time > 0 { format!("{:.3}", secs(time)) } else { "-".into() };
            let call = call_name(op, channel);
            let head = data[..data.len().min(32)].escape_ascii();
            out += &format!("{at:>8} {t:>10} {call:<14} {result:>8} {:>6} {head}\n", data.len());
            continue;
        }
        let line = match (op, channel) {
            (RECV, CONTROL) if result > 0 => format!("stdin {:?}", String::from_utf8_lossy(data)),
            (RECV, CONTROL) if result == -libc::EAGAIN as i64 => {
                "stdin none yet (a stop, or a wait)".into()
            }
            (RECV, CONTROL) if result == 0 => "stdin closed".into(),
            (DIAL | LISTEN, _) => {
                format!("{} on {channel}: {result}", OP_NAMES[op as usize])
            }
            (RECV | ACCEPT, _) if result > 0 => {
                match &mut reads {
                    Some(run) if run.channel == channel => {
                        run.reads += 1;
                        run.bytes += data.len();
                        run.last = time;
                    }
                    _ => {
                        flush(&mut reads, &mut out);
                        let bytes = data.len();
                        reads =
                            Some(ReadRun { at, channel, reads: 1, bytes, first: time, last: time });
                    }
                }
                continue;
            }
            _ => continue,
        };
        flush(&mut reads, &mut out);
        out += &format!("{at:>8}  {line}\n");
    }
    flush(&mut reads, &mut out);
    Ok(out)
}

/// A run of reads on one channel, a line of `show`'s: its index, its
/// count and bytes, and its first and last read's time.
struct ReadRun {
    at: usize,
    channel: u32,
    reads: usize,
    bytes: usize,
    first: u64,
    last: u64,
}

/// A call as a person reads it: its op's name, and its channel.
fn call_name(op: u32, channel: u32) -> String {
    format!("{} on {channel}", OP_NAMES.get(op as usize).unwrap_or(&"?"))
}

/// The next `n` bytes of `events`.
fn take<'a>(events: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if events.len() < n {
        return Err(diverged("the journal is cut short"));
    }
    let (taken, rest) = events.split_at(n);
    *events = rest;
    Ok(taken)
}

/// The next field of `events`: its length, then its bytes. One cut
/// short is left in `events`, whole, so what is left still starts at it.
fn field<'a>(events: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let mut rest = *events;
    let n = u32::from_le_bytes(take(&mut rest, 4)?.try_into().unwrap());
    let bytes = take(&mut rest, n as usize)?;
    *events = rest;
    Ok(bytes)
}

/// Replays a journal's events: input comes from them; output goes to
/// `host` (a `Source` whose stdin is never read), unchecked.
pub struct Replay<'a, H> {
    host: H,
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
    /// go on from responses its VM wasn't given.
    pub fn record<L: Host, W: Write>(
        self,
        host: L,
        mut out: W,
        parent: &str,
    ) -> io::Result<Record<L, W>> {
        let end = (self.journal.len() - self.events.len()) as u64;
        out.write_all(&branch_header(&self.header, parent, end))?;
        Ok(Record { host, out, header: self.header, end, raised: None })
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

/// The channel count a POLL's own timeout's event holds (`timed_out`), if
/// `event` is one: 4 bytes, shorter than any response's head.
fn timeout_channels(event: &[u8]) -> Option<u32> {
    event.try_into().ok().map(u32::from_le_bytes)
}

/// The bytes a POLL's own timeout's event stands for (`timed_out`):
/// nothing ready on its `channels`, no host time. A POLL awaiting another
/// count fails `check_response`; a call other than a POLL, given a POLL's
/// on channel 0 still, fails as another call.
fn timeout_event(channels: u32) -> Vec<u8> {
    let mut event = vec![0; RESPONSE_HEAD + channels as usize * size_of::<u32>()];
    Response { op: POLL, channel: 0, result: 0, time: 0 }.write(&mut event);
    event
}

fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

impl<H: Source> Preempts for Replay<'_, H> {
    /// The next event's stop, if it is a preemption's, unless the run
    /// stops before it (`until`).
    fn next_stop(&mut self) -> Next {
        let mut events = self.events;
        let stop = field(&mut events).ok().and_then(preemption);
        match stop {
            Some(stop) if self.until != Some(self.at) => Next::At(stop),
            _ => Next::NotYet,
        }
    }

    /// Landed on the next event's preemption: taken.
    fn preempted(&mut self, stop: &Stop, _clock: u64) -> io::Result<()> {
        let event = field(&mut self.events)?;
        if preemption(event).as_ref() != Some(stop) {
            return Err(diverged(&format!("event {}: preempted where the run wasn't", self.at)));
        }
        self.at += 1;
        Ok(())
    }
}

impl<H: Source> Host for Replay<'_, H> {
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
        if let Next::At(stop) = self.next_stop() {
            let (at, branches) = (self.at, stop.branches);
            let why = format!(
                "event {at}: the run called the host before its preemption at {branches} branches"
            );
            return Err(diverged(&why));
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
        let stopped = self.until == Some(self.at);
        // Stopped for the landing on a preemption next, too, which the run
        // loop arms before the guest runs on (`Preempting::next`).
        let preemption_next = matches!(self.next_stop(), Next::At(_));
        let then = if stopped || preemption_next { Then::Stop } else { Then::Run };
        Ok((got, recorded.len(), then))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use picobox_vmm::respond::{Input, Live};
    use picobox_vmm::{Exit, Ran};
    use std::fs::File;
    use std::os::fd::{AsRawFd, RawFd};

    /// Stands in for a VM's host: stdin from a list, output kept.
    #[derive(Default)]
    struct Fake {
        inputs: Vec<&'static [u8]>,
        output: Vec<u8>,
        /// What a POLL awaiting CONTROL polls (`Source::stdin_fd`).
        stdin_fd: Option<RawFd>,
    }

    impl Source for Fake {
        fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
            if channel != Channel::CONSOLE {
                self.output.extend(bytes);
            }
            Ok(())
        }
        fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
            let input = self.inputs.remove(0);
            buf[..input.len()].copy_from_slice(input);
            Ok(Input::Read(input.len()))
        }
        fn stdin_fd(&self) -> Option<RawFd> {
            self.stdin_fd
        }
    }

    /// A read of stdin, as the kernel asks for one.
    const STDIN_READ: Hypercall = stdin_read(16);

    /// A read of CONTROL (stdin), at most `most`.
    const fn stdin_read(most: usize) -> Hypercall<'static> {
        Hypercall::Recv { channel: Channel::CONTROL, most, peek: false }
    }

    /// A guest that echoes, prefixed, each response it gets (a read of
    /// stdin's), until an empty one, or a pause.
    fn guest(host: &mut dyn Host) -> io::Result<Ran> {
        let mut buf = [0u8; 64];
        loop {
            let (_, n, Then::Run) = host.respond(STDIN_READ, &mut buf, &mut || {})? else {
                return Ok(Ran::Stopped);
            };
            if n == 0 {
                return Ok(Ran::Exited(Exit::Code(3)));
            }
            host.output(Channel::STDOUT, b"> ")?;
            host.output(Channel::STDOUT, &buf[..n])?;
        }
    }

    fn header() -> Header {
        let run = Run {
            cmd: vec!["sh".into()],
            env: vec!["A=b".into()],
            cwd: "/".into(),
            user: "agent".into(),
            boot_time_ns: 7,
            seed: 3,
            ram: 1 << 30,
            serve: true,
        };
        Header { image: "ab".into(), run, counter: None }
    }

    /// A run of `guest`.
    fn record() -> Vec<u8> {
        let host = Live::new(Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() });
        let mut journal = Vec::new();
        let mut rec = Record::new(host, &mut journal, &header()).unwrap();
        let Ran::Exited(_) = guest(&mut rec).unwrap() else { panic!("paused") };
        rec.finish().unwrap();
        journal
    }

    fn replay(journal: &[u8]) -> io::Result<Vec<u8>> {
        assert_eq!(parse(journal).unwrap().0, header());
        let mut replay = Replay::new(Fake::default(), journal).unwrap();
        let Ran::Exited(_) = guest(&mut replay)? else { panic!("paused") };
        Ok(replay.finish()?.output)
    }

    /// A journal's event of a response to `op` on `channel`: `result`,
    /// at `time`, and `data`.
    fn response(op: u32, channel: u32, result: i64, time: u64, data: &[u8]) -> Vec<u8> {
        let mut response = vec![0; RESPONSE_HEAD];
        Response { op, channel, result, time }.write(&mut response);
        response.extend(data);
        framed(&response)
    }

    /// One call of a replay of `events`, with a buffer of `size` for its
    /// data: the data's length, and whether it stops.
    fn ask(replay: &mut Replay<Fake>, size: usize) -> io::Result<(usize, Then)> {
        let (_, n, then) = replay.respond(STDIN_READ, &mut vec![0; size], &mut || {})?;
        Ok((n, then))
    }

    /// A branch whose parent is itself (`mv j.abc j`), a branch of a
    /// branch of it, or itself by another name (a symlink), fails to read,
    /// saying so.
    #[test]
    fn a_branch_of_itself_is_refused() {
        let dir = std::env::temp_dir().join(format!("journal-cycle-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let branch = |file: &str, parent: &str| {
            let parent = Parent { name: parent.into(), end: 0 };
            fs::write(dir.join(file), header_frame(&header(), Some(&parent))).unwrap();
        };
        branch("j", "j");
        branch("a", "b");
        branch("b", "a");
        branch("k", "l");
        std::os::unix::fs::symlink(dir.join("k"), dir.join("l")).unwrap();
        let why = |file: &str| read(&dir.join(file)).unwrap_err().to_string();
        let (own, cycle, linked) = (why("j"), why("a"), why("k"));
        fs::remove_dir_all(&dir).unwrap();
        assert!(own.ends_with("j: a branch of itself"), "{own}");
        assert!(cycle.ends_with("a: a branch of itself"), "{cycle}");
        assert!(linked.ends_with("l: a branch of itself"), "{linked}");
    }

    /// A journal's commands are its RECVs on CONTROL that begin with an
    /// EXEC, at their indexes: not a STDIN there, an EXEC's bytes on
    /// another channel, or a read with none yet.
    #[test]
    fn commands_are_control_execs() {
        let argv = ["echo".to_string(), "hi".to_string()];
        let exec = crate::exec_message(0, "", "", &argv, &[]);
        let stdin = picobox_init::head(picobox_init::STDIN, 0);
        let none_yet = -libc::EAGAIN as i64;
        let recorded = [
            response(RECV, CONTROL, exec.len() as i64, 0, &exec),
            response(RECV, CONTROL, stdin.len() as i64, 0, &stdin),
            response(RECV, 5, exec.len() as i64, 0, &exec),
            response(RECV, CONTROL, none_yet, 0, &[]),
            response(RECV, CONTROL, exec.len() as i64, 0, &exec),
        ]
        .concat();
        assert_eq!(commands(&recorded), [(0, 0, argv.to_vec()), (4, 0, argv.to_vec())]);
    }

    /// No arguments, one empty one, and several read back as written, and
    /// the event a run was counted by.
    #[test]
    fn header_round_trips() {
        let runs = [
            (vec![], None),
            (vec![String::new()], Some(0x11c4)),
            (vec!["a b".into(), String::new()], None),
        ];
        for (cmd, counter) in runs {
            let mut h = header();
            h.run.cmd = cmd;
            h.counter = counter;
            let mut journal = Vec::new();
            Record::new(Live::new(Fake::default()), &mut journal, &h).unwrap();
            assert_eq!(parse(&journal).unwrap().0, h);
        }
    }

    /// A preemption's event reads back as its stop, and as no response or
    /// timeout: its first word is no call's op.
    #[test]
    fn a_preemption_reads_back() {
        let stop = Stop { branches: 1 << 40, regs: std::array::from_fn(|i| i as u64 * 3) };
        let journal = [framed(&preemption_event(&stop)), framed(&[0; 4])].concat();
        assert_eq!(
            events(&journal).collect::<Vec<_>>(),
            [Event::Preemption(stop), Event::Timeout(0)]
        );
    }

    /// A header's bytes are a file's: any console byte reads (a replay writes
    /// its console as it asks), and one cut short is not a journal, not a panic.
    #[test]
    fn a_header_of_any_bytes_reads_or_fails() {
        let frame = header_frame(&header(), None);
        let boot = frame.iter().skip(4).position(|&b| b == 0).unwrap() + 4 + 1;
        let mut console = frame.clone();
        console[boot + std::mem::offset_of!(Boot, console)] = 2;
        assert_eq!(parse(&console).unwrap().0, header());
        let short = &frame[4..boot + size_of::<Boot>() - 1];
        assert!(super::header(short).is_err());
    }

    /// A file that takes 3 bytes a write, after an interrupted one each
    /// time: what a signal to the VMM (--sample, stop) and a short write do.
    #[derive(Default)]
    struct Choppy {
        bytes: Vec<u8>,
        interrupted: bool,
    }

    impl Write for Choppy {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.interrupted = !self.interrupted;
            if self.interrupted {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(3);
            self.bytes.extend(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Interrupted and short writes make the journal a whole one does.
    #[test]
    fn an_interrupted_write_is_retried() {
        let host = Live::new(Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() });
        let mut choppy = Choppy::default();
        let mut rec = Record::new(host, &mut choppy, &header()).unwrap();
        let Ran::Exited(_) = guest(&mut rec).unwrap() else { panic!("paused") };
        rec.finish().unwrap();
        assert_eq!(replay(&choppy.bytes).unwrap(), b"> x\n> yz\n");
    }

    #[test]
    fn replays_the_input() {
        assert_eq!(replay(&record()).unwrap(), b"> x\n> yz\n");
    }

    /// A replay that asks for more than was recorded fails at once.
    #[test]
    fn a_call_past_the_end_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        let responded = [2, 3, 0].map(|n| (n, Then::Run));
        assert_eq!([0, 1, 2].map(|_| ask(&mut replay, 64).unwrap()), responded);
        let err = ask(&mut replay, 64).unwrap_err();
        assert!(err.to_string().ends_with("the program asked for input past its end"), "{err}");
    }

    /// A replay that exits with responses left fails at its exit.
    #[test]
    fn an_early_exit_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        ask(&mut replay, 64).unwrap();
        let Err(err) = replay.finish() else { panic!("an early exit replayed") };
        assert!(err.to_string().ends_with("the program exited early"), "{err}");
    }

    /// A recorded response that doesn't fit the call's buffer fails.
    #[test]
    fn a_smaller_buffer_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        let err = ask(&mut replay, 1).unwrap_err();
        assert!(err.to_string().ends_with("a smaller buffer"), "{err}");
    }

    /// A recorded read that brought more than the run's asks for is a
    /// divergence there (or a corrupted journal), named with the call and
    /// its index, not more bytes than the kernel's buffer holds.
    #[test]
    fn a_longer_receive_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        ask(&mut replay, 64).unwrap();
        let err = replay.respond(stdin_read(2), &mut [0; 64], &mut || {}).unwrap_err();
        let want = "event 1: a response to Recv { channel: Channel(0), most: 2, peek: false } the guest can't be handed";
        assert!(err.to_string().contains(want), "{err}");
    }

    /// A replay stops after its n-th response when asked (a branch there),
    /// the rest of the journal after it; the journal's responses are
    /// indexes, as many as are whole.
    #[test]
    fn a_replay_stops_at_a_position() {
        let journal = record();
        let all = parse(&journal).unwrap().1;
        let mut stopped = Replay::new(Fake::default(), &journal).unwrap().until(2);
        assert_eq!(guest(&mut stopped).unwrap(), Ran::Stopped);
        assert_eq!(stopped.host.output, b"> x\n");
        assert_eq!(events(stopped.rest()).count(), 1);
        assert_eq!(events(all).count(), 3);
        // The last response's length, cut short.
        assert_eq!(events(&all[..all.len() - 1]).count(), 2);
    }

    /// A directory of its own for a test's files, empty.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("picobox-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A replay from an index (a checkpoint's) records on as a branch of
    /// the journal replayed, its file holding none of it: read, the
    /// journal's first bytes up to there, its header and that many
    /// responses.
    #[test]
    fn a_recording_goes_on_from_a_replays_position() {
        let journal = record();
        let dir = scratch("index");
        let parent = dir.join("p");
        fs::write(&parent, &journal).unwrap();
        for at in 0..=3 {
            let replay = Replay::new(Fake::default(), &journal).unwrap().from(at).unwrap();
            let branch = dir.join(format!("p.{at}"));
            let out = File::create(&branch).unwrap();
            replay.record(Live::new(Fake::default()), out, parent.to_str().unwrap()).unwrap();
            assert_eq!(events(&own(&branch)).count(), 0);
            let read = read(&branch).unwrap();
            assert!(journal.starts_with(&read));
            assert_eq!(events(parse(&read).unwrap().1).count(), at);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The responses in the file of the journal `path`, after its header.
    fn own(path: &Path) -> Vec<u8> {
        let bytes = fs::read(path).unwrap();
        let mut responses = &bytes[..];
        field(&mut responses).unwrap();
        responses.to_vec()
    }

    /// One read of stdin, served by `host`.
    fn take_input(host: &mut dyn Host) {
        host.respond(STDIN_READ, &mut [0u8; 64], &mut || {}).unwrap();
    }

    /// A live branch's journal (a branch of a branch too) is a file of its
    /// own responses, its header pointing at its parent's as far as it
    /// had come: read, it is byte for byte the copy a branch made before
    /// (the parent's file as it was, then the branch's responses),
    /// whatever the parent wrote after, its directory moved whole too, and
    /// replays as the run; one whose parent is gone fails, naming it.
    #[test]
    fn a_branch_reads_as_its_copy() {
        let dir = scratch("chain");
        let [p, a, b] = ["p", "p.a", "p.a.b"].map(|name| dir.join(name));
        let fake = Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() };
        let mut rec = Record::new(Live::new(fake), File::create(&p).unwrap(), &header()).unwrap();
        take_input(&mut rec);
        let mut copy = fs::read(&p).unwrap();
        rec.branch(File::create(&a).unwrap(), p.to_str().unwrap()).unwrap();
        take_input(&mut rec);
        copy.extend(own(&a));
        rec.branch(File::create(&b).unwrap(), a.to_str().unwrap()).unwrap();
        take_input(&mut rec);
        rec.finish().unwrap();
        copy.extend(own(&b));
        File::options().append(true).open(&p).unwrap().write_all(&[1; 9]).unwrap();
        let moved = dir.with_extension("moved");
        let _ = fs::remove_dir_all(&moved);
        fs::rename(&dir, &moved).unwrap();
        let [p, b] = [p, b].map(|file| moved.join(file.file_name().unwrap()));
        let chained = read(&b).unwrap();
        assert_eq!(chained, copy);
        assert_eq!(events(&own(&b)).count(), 1);
        assert_eq!(replay(&chained).unwrap(), b"> x\n> yz\n");
        fs::remove_file(&p).unwrap();
        let err = read(&b).unwrap_err().to_string();
        assert!(err.starts_with(p.to_str().unwrap()), "{err}");
        fs::remove_dir_all(&moved).unwrap();
    }

    /// A replay whose run makes another call than the recording's response is for
    /// fails there, naming both.
    #[test]
    fn another_call_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        ask(&mut replay, 64).unwrap();
        let wait = Hypercall::Poll { channels: &[], timeout: 0 };
        let err = replay.respond(wait, &mut [0; 64], &mut || {}).unwrap_err();
        let want = "event 1: the run asked POLL on 0, the recording's response was RECV on 0";
        assert!(err.to_string().ends_with(want), "{err}");
    }

    /// A corrupted journal whose accept took another channel than the
    /// run named fails there, not handing the kernel a connection on a
    /// channel it didn't open.
    #[test]
    fn an_accept_on_another_channel_is_caught() {
        let journal = [
            header_frame(&header(), None),
            response(LISTEN, 5, 0, 0, b""),
            response(ACCEPT, 5, 7, 1, &[0; SOCKADDR_IN6_SIZE]),
        ]
        .concat();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        let [listener, into] = [5, 6].map(|n| Channel::new(n).unwrap());
        replay
            .respond(Hypercall::Listen { channel: listener, port: 80 }, &mut [0; 64], &mut || {})
            .unwrap();
        let err = replay
            .respond(Hypercall::Accept { listener, into }, &mut [0; 64], &mut || {})
            .unwrap_err();
        assert!(err.to_string().contains("event 1: a response to Accept"), "{err}");
    }

    /// What `pbox journal` shows of a journal: its lines (POLLs left out,
    /// two reads on one channel one line); with -v, each response, here
    /// indexes 2 and 3.
    #[test]
    fn a_journal_shows() {
        let s = 1_000_000_000;
        let journal = [
            header_frame(&header(), None),
            response(RECV, CONTROL, 3, s, b"ls\n"),
            response(DIAL, 4, 0, 0, b""),
            response(POLL, 0, 0, 2 * s, &[1, 0, 0, 0]),
            response(RECV, 4, 5, 2 * s, b"hello"),
            response(RECV, 4, 2, 3 * s, b"!!"),
            response(RECV, CONTROL, -libc::EAGAIN as i64, 0, b""),
            response(RECV, CONTROL, 0, 0, b""),
        ]
        .concat();
        let shown = "       0  stdin \"ls\\n\"
       1  DIAL on 4: 0
       3  RECV on 4: 2 reads, 7 bytes, 1.000 s
       5  stdin none yet (a stop, or a wait)
       6  stdin closed
";
        assert_eq!(show(&journal, false).unwrap(), shown);
        let every = "       2      1.000 POLL on 0             0      4 \\x01\\x00\\x00\\x00
       3      1.000 RECV on 4             5      5 hello
";
        let verbose = show(&journal, true).unwrap();
        let lines: String = verbose.lines().skip(2).take(2).map(|l| format!("{l}\n")).collect();
        assert_eq!(lines, every);
    }

    /// A journal's events, each a response with its data or a POLL's own
    /// timeout, in order; one cut short ends them.
    #[test]
    fn a_journals_events() {
        let timeout = [4u32.to_le_bytes(), 2u32.to_le_bytes()].concat();
        let responses =
            [response(RECV, 4, 5, 7, b"hello"), timeout, response(DIAL, 5, 0, 0, b"")].concat();
        let hello = Response { op: RECV, channel: 4, result: 5, time: 7 };
        let dial = Response { op: DIAL, channel: 5, result: 0, time: 0 };
        let all = [Event::Response(hello, b"hello"), Event::Timeout(2), Event::Response(dial, b"")];
        assert_eq!(events(&responses).collect::<Vec<_>>(), all);
        let cut = &responses[..responses.len() - 1];
        assert_eq!(events(cut).collect::<Vec<_>>(), all[..2]);
    }

    /// A POLL of stdin (CONTROL) for a second, asked of `host`: its
    /// response's head and words.
    fn poll_once(host: &mut dyn Host) -> (Response, Vec<u8>) {
        let channels = [pair((CONTROL, 1))]; // POLLIN
        let wait = Hypercall::Poll { channels: &channels, timeout: 1_000_000 };
        let mut words = [9; 4];
        let (head, n, _) = host.respond(wait, &mut words, &mut || {}).unwrap();
        (head, words[..n].to_vec())
    }

    /// A POLL's own timeouts, a run of them before an input, each the
    /// guest's: answered with nothing ready and no host time, recorded as
    /// their channel count alone (8 bytes each, with the length), and made
    /// again by the replay as the run had them, its words too.
    #[test]
    fn timeouts_record_as_their_channel_count() {
        // Stdin a pipe nothing is written to: CONTROL awaited, never ready.
        let (stdin, _writer) = io::pipe().unwrap();
        let fake = Fake {
            inputs: vec![b"x\n", b""],
            stdin_fd: Some(stdin.as_raw_fd()),
            ..Fake::default()
        };
        let mut journal = Vec::new();
        let mut rec = Record::new(Live::new(fake), &mut journal, &header()).unwrap();
        let ran: Vec<_> = (0..3).map(|_| poll_once(&mut rec)).collect();
        let Ran::Exited(_) = guest(&mut rec).unwrap() else { panic!("paused") };
        rec.finish().unwrap();
        let timed_out = Response { op: POLL, channel: 0, result: 0, time: 0 };
        assert_eq!(ran, vec![(timed_out, vec![0; 4]); 3]);
        let events = parse(&journal).unwrap().1;
        assert_eq!(events[..24], [4, 0, 0, 0, 1, 0, 0, 0].repeat(3));
        let shown = show(&journal, true).unwrap();
        let line = "       0          - POLL on 0       timeout      4 \n";
        assert!(shown.starts_with(line), "{shown}");
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        let replayed: Vec<_> = (0..3).map(|_| poll_once(&mut replay)).collect();
        assert_eq!(replayed, ran);
        let Ran::Exited(_) = guest(&mut replay).unwrap() else { panic!("paused") };
        assert_eq!(replay.finish().unwrap().output, b"> x\n");
    }

    /// A timeout's event replayed where the run asks for another call, or
    /// for a POLL awaiting another count of channels, is caught.
    #[test]
    fn a_timeout_replayed_for_another_call_is_caught() {
        let journal = [header_frame(&header(), None), framed(&1u32.to_le_bytes())].concat();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        let err = ask(&mut replay, 64).unwrap_err();
        let want = "event 0: the run asked RECV on 0, the recording's response was POLL on 0";
        assert!(err.to_string().ends_with(want), "{err}");
        let two = [pair((CONTROL, 1)), pair((FIRST_DIALED, 1))];
        let diverged = Hypercall::Poll { channels: &two, timeout: 1_000_000 };
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        let err = replay.respond(diverged, &mut [0; 8], &mut || {}).unwrap_err();
        let want = "event 0: a response to Poll";
        assert!(err.to_string().contains(want), "{err}");
    }

    /// A POLL that finds something ready brings it from outside: its
    /// response keeps the host's time and is journaled whole, head and
    /// words, as the replay gives it back.
    #[test]
    fn a_ready_poll_records_whole_with_host_time() {
        let (stdin, mut writer) = io::pipe().unwrap();
        writer.write_all(b"x").unwrap();
        let fake = Fake { stdin_fd: Some(stdin.as_raw_fd()), ..Fake::default() };
        let mut journal = Vec::new();
        let mut rec = Record::new(Live::new(fake), &mut journal, &header()).unwrap();
        let (head, words) = poll_once(&mut rec);
        rec.finish().unwrap();
        assert!(head.time > 0, "{head:?}");
        assert_eq!(words, 1u32.to_le_bytes());
        let events = parse(&journal).unwrap().1;
        assert_eq!(events.len(), size_of::<u32>() + RESPONSE_HEAD + words.len());
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        assert_eq!(poll_once(&mut replay), (head, words));
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record();
        let err = replay(&journal[..journal.len() - 6]).unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
