//! Journals: what a run took in, to replay it. A journal is the abi's
//! messages to the guest in order, and nothing from it: first a header, a
//! length (u32) and the bytes: the image's name, NUL-ended, then the boot
//! block the guest is handed first (abi's bytes: what ran, when, with
//! which seed), then the parent's name, NUL-ended, and its end (a u64):
//! empty and 0 but for a branch's (`header_record`); then each response
//! from outside (`Host::respond`'s, all that comes in, stdin and the
//! network, with the host's time where something came, `time.md`), as
//! written into the hypercall buffer, a length (u32) and those bytes. A
//! branch's file holds only its own responses: its journal is its
//! parent's up to the end, then them (`read`). The guest is
//! deterministic, so the same image, command, seed, and inputs give the
//! same output and calls: replay responds from the journal, and checks only that
//! the run asks for exactly the responses recorded, then exits by itself.
//! Neither output, requests, nor the exit are kept: a replay's exit is
//! its own result.

use crate::Run;
use crate::respond::Source;
use kernook_abi::*;
use kernook_vmm::{Call, Host, Then};
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// What a journal ran: enough, with the image, to run it again.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// The image: its manifest digest (hex), as `nook run` records it, or a
    /// reference.
    pub image: String,
    pub run: Run,
}

/// Where a branch's journal starts (a checkpoint's is where it was
/// taken): the journal `name` (beside the branch's file, or a full path)
/// up to `end`, a byte offset in it as `read` gives it. The parent only
/// grows, so that much of it never changes; and it is never rewritten or
/// removed while a branch points at it (`journals.md`).
#[derive(Clone, Debug, PartialEq)]
pub struct Parent {
    pub name: String,
    pub end: u64,
}

impl Parent {
    /// The parent's journal up to the end, read in `dir` (the branch's) if
    /// its name isn't a full path.
    pub fn journal(&self, dir: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut journal = read(&dir.join(&self.name))?;
        if journal.len() < self.end as usize {
            return Err(format!("{}: cut short", self.name).into());
        }
        journal.truncate(self.end as usize);
        Ok(journal)
    }
}

/// `header` as a journal's first record, framed by its length (u32): the
/// image, NUL-ended, then the boot block the run hands its guest first
/// (abi's bytes, `Run::boot_block`), but for two fields that aren't the
/// run's: the metadata's place (the image names it) and the log level (a
/// replay logs as it asks), each 0; then `parent`'s name, NUL-ended, and
/// its end (none: empty, and 0).
pub fn header_record(header: &Header, parent: Option<&Parent>) -> Vec<u8> {
    let (name, end) = parent.map_or(("", 0), |p| (p.name.as_str(), p.end));
    let boot = header.run.boot_block(0, false);
    let parts: [&[u8]; 6] =
        [header.image.as_bytes(), &[0], &boot, name.as_bytes(), &[0], &end.to_le_bytes()];
    framed(&parts.concat())
}

/// The header of a branch's journal, a file beside its parent's
/// (`parent`, a path), which it names by its file name, so that a
/// directory moved whole still reads.
fn branch_header(header: &Header, parent: &str, end: u64) -> Vec<u8> {
    let name = Path::new(parent).file_name().unwrap().to_string_lossy().into_owned();
    header_record(header, Some(&Parent { name, end }))
}

/// `bytes` framed as a journal's records are (a checkpoint's header too):
/// their length (u32), then them (read back by `field`).
fn framed(bytes: &[u8]) -> Vec<u8> {
    [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
}

/// Records a run to `out` while `host` serves it, a record per write, so
/// a journal is whole up to the last record even if the run dies.
pub struct Record<H, W: Write> {
    host: H,
    out: W,
    header: Header,
    /// The journal's length so far, as `read` gives it (a branch's,
    /// its parent's up to its end too): a branch of it starts there.
    end: u64,
}

impl<H: Host, W: Write> Record<H, W> {
    pub fn new(host: H, mut out: W, header: &Header) -> io::Result<Self> {
        let record = header_record(header, None);
        out.write_all(&record)?;
        Ok(Record { host, out, header: header.clone(), end: record.len() as u64 })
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

    /// This journal so far, the file `name` (a full path: a checkpoint
    /// may be written anywhere), as a checkpoint's parent.
    pub fn so_far(&self, name: &str) -> Parent {
        Parent { name: name.into(), end: self.end }
    }

    /// The run ended; returns the host.
    pub fn finish(mut self) -> io::Result<H> {
        self.out.flush()?;
        Ok(self.host)
    }
}

impl<H: Host, W: Write> Host for Record<H, W> {
    fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    /// Every response, a stop's too.
    fn respond(&mut self, call: Call, response: &mut [u8]) -> io::Result<(usize, Then)> {
        let (n, then) = self.host.respond(call, response)?;
        // One write: a response is in the file whole or not at all.
        let record = framed(&response[..n]);
        self.out.write_all(&record)?;
        self.end += record.len() as u64;
        Ok((n, then))
    }
}

/// The journal at `path` whole, as one file holding it all would: a
/// branch's is its parent's up to its end (read so in turn), then the
/// responses in its file. The one reader of a journal's file: replay,
/// `--at`, a checkpoint's branch, and `nook journal` take its bytes.
pub fn read(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut responses = &bytes[..];
    let Some(parent) = header(field(&mut responses)?)?.1 else { return Ok(bytes) };
    let mut journal = parent.journal(path.parent().unwrap())?;
    journal.extend_from_slice(responses);
    Ok(journal)
}

/// Split a journal (as `read` gives it) into its header and the responses
/// after.
pub fn parse(journal: &[u8]) -> Result<(Header, &[u8]), Box<dyn Error>> {
    let mut responses = journal;
    Ok((header(field(&mut responses)?)?.0, responses))
}

/// A header record's bytes (past its length) back into its `Header`, its
/// boot block by abi's `read_boot`, and its parent.
pub fn header(bytes: &[u8]) -> Result<(Header, Option<Parent>), Box<dyn Error>> {
    let nul = bytes.iter().position(|&b| b == 0).ok_or("not a journal")?;
    let (block, end) = bytes[nul + 1..].split_last_chunk::<8>().ok_or("not a journal")?;
    if block.len() < size_of::<Boot>() {
        return Err("not a journal".into());
    }
    let (boot, strings) = read_boot(block);
    let mut strings = strings.map(|s| String::from_utf8(s.to_vec()));
    let mut take = |n| strings.by_ref().take(n as usize).collect::<Result<Vec<_>, _>>();
    let run = Run {
        cmd: take(boot.argc)?,
        env: take(boot.envc)?,
        cwd: take(1)?.concat(),
        boot_time_ns: boot.boot_time_ns,
        seed: boot.seed,
        ram: boot.ram,
    };
    let name = take(1)?.concat();
    let parent = (!name.is_empty()).then(|| Parent { name, end: u64::from_le_bytes(*end) });
    Ok((Header { image: String::from_utf8(bytes[..nul].to_vec())?, run }, parent))
}

/// How many whole responses a journal's responses (after its header) hold: a
/// position (`Replay::until`), such as after the commands so far of a
/// journal still being written.
pub fn responses(mut records: &[u8]) -> usize {
    let mut n = 0;
    while field(&mut records).is_ok() {
        n += 1;
    }
    n
}

/// A journal as a person reads it (`nook journal`), with no VM: a line
/// per thing to recognize, each at its position (the responses before it,
/// as `--at` counts): stdin's inputs, a stdin with none yet (where a stop
/// or a wait was), stdin's end, a DIAL's result, and each run of reads on
/// one dialed channel as one line (its bytes counting peeks and a
/// datagram's sender too); WAITs and other empty responses left out.
/// `verbose`: every response instead.
pub fn show(journal: &[u8], verbose: bool) -> Result<String, Box<dyn Error>> {
    let (_, mut records) = parse(journal)?;
    let mut responses = Vec::new();
    while let Ok(bytes) = field(&mut records) {
        responses.push((read_head::<Response>(bytes), &bytes[RESPONSE_HEAD..]));
    }
    let times: Vec<u64> = responses.iter().map(|(a, _)| a.time).filter(|&t| t > 0).collect();
    let first = times.first().copied().unwrap_or(0);
    let secs = |t: u64| (t.saturating_sub(first)) as f64 / 1e9;
    let mut out = String::new();
    // A run of reads: its position, channel, count, bytes, and first and last time.
    let mut reads: Option<(usize, u32, usize, usize, u64, u64)> = None;
    let flush = |reads: &mut Option<_>, out: &mut String| {
        if let Some((at, channel, n, bytes, t0, t1)) = reads.take() {
            let span = secs(t1) - secs(t0);
            *out += &format!("{at:>8}  RECV on {channel}: {n} reads, {bytes} bytes, {span:.3} s\n");
        }
    };
    for (at, (response, data)) in responses.iter().enumerate() {
        let Response { op, channel, result, time } = *response;
        if verbose {
            let t = if time > 0 { format!("{:.3}", secs(time)) } else { "-".into() };
            let call = call_name(op, channel);
            let head = data[..data.len().min(32)].escape_ascii();
            out += &format!("{at:>8} {t:>10} {call:<14} {result:>8} {:>6} {head}\n", data.len());
            continue;
        }
        let line = match (op, channel) {
            (RECV, STDIN) if result > 0 => format!("stdin {:?}", String::from_utf8_lossy(data)),
            (RECV, STDIN) if result == -libc::EAGAIN as i64 => {
                "stdin none yet (a stop, or a wait)".into()
            }
            (RECV, STDIN) if result == 0 => "stdin closed".into(),
            (DIAL, _) => format!("DIAL on {channel}: {result}"),
            (RECV, _) if result > 0 => {
                match &mut reads {
                    Some((_, c, n, b, _, t1)) if *c == channel => {
                        (*n, *b, *t1) = (*n + 1, *b + data.len(), time)
                    }
                    _ => {
                        flush(&mut reads, &mut out);
                        reads = Some((at, channel, 1, data.len(), time, time));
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

/// A call as a person reads it: its op's name, and its channel.
pub fn call_name(op: u32, channel: u32) -> String {
    format!("{} on {channel}", OP_NAMES.get(op as usize).unwrap_or(&"?"))
}

/// The next `n` bytes of `records`.
fn take<'a>(records: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if records.len() < n {
        return Err(diverged("the journal is cut short"));
    }
    let (taken, rest) = records.split_at(n);
    *records = rest;
    Ok(taken)
}

/// The next field of `records`: its length, then its bytes. One cut
/// short is left in `records`, whole, so what is left still starts at it.
fn field<'a>(records: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let mut rest = *records;
    let n = u32::from_le_bytes(take(&mut rest, 4)?.try_into().unwrap());
    let bytes = take(&mut rest, n as usize)?;
    *records = rest;
    Ok(bytes)
}

/// Replays a journal's records: input comes from them; output goes to
/// `host` (a `Source` whose stdin is never read), unchecked.
pub struct Replay<'a, H> {
    host: H,
    /// The whole journal, its header first, and what is left of it.
    journal: &'a [u8],
    header: Header,
    records: &'a [u8],
    /// The responses given so far: the position.
    at: usize,
    /// The position the VM stops at (`until`).
    until: Option<usize>,
    /// The channels the run listens on, whose RECVs accept: the
    /// recording's response to one must be a connection.
    listeners: BTreeSet<u32>,
}

impl<'a, H: Source> Replay<'a, H> {
    pub fn new(host: H, journal: &'a [u8]) -> Result<Self, Box<dyn Error>> {
        let (header, records) = parse(journal)?;
        Ok(Replay {
            host,
            journal,
            header,
            records,
            at: 0,
            until: None,
            listeners: BTreeSet::new(),
        })
    }

    /// The replay of a VM already at `position` (a checkpoint's): its
    /// responses up to there given, the next is the one after.
    pub fn from(mut self, position: usize) -> io::Result<Self> {
        for _ in 0..position {
            field(&mut self.records)?;
        }
        Ok(Replay { at: position, ..self })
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
        let end = (self.journal.len() - self.records.len()) as u64;
        out.write_all(&branch_header(&self.header, parent, end))?;
        Ok(Record { host, out, header: self.header, end })
    }

    /// Stop the run after its `position`-th response (`Ran::Paused`), at
    /// whatever call that was, the journal read up to it: then `rest` is
    /// what is left of it. A position is a count of responses (`responses`).
    pub fn until(self, position: usize) -> Self {
        Replay { until: Some(position), ..self }
    }

    pub fn rest(&self) -> &'a [u8] {
        self.records
    }

    /// The run exited, which it must only once every response is taken;
    /// returns the host.
    pub fn finish(self) -> io::Result<H> {
        if !self.records.is_empty() {
            return Err(diverged("the program exited early"));
        }
        Ok(self.host)
    }
}

fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

impl<H: Source> Host for Replay<'_, H> {
    fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    /// From the journal, if it responds to this call (its op and channel, in
    /// the response's head as the request left them): the VM's sockets are
    /// never used (the outside world isn't there).
    fn respond(&mut self, call: Call, response: &mut [u8]) -> io::Result<(usize, Then)> {
        if self.records.is_empty() {
            return Err(diverged("the program asked for input past its end"));
        }
        let bytes = field(&mut self.records)?;
        let (asked, got): (Response, Response) = (read_head(response), read_head(bytes));
        if (asked.op, asked.channel) != (got.op, got.channel) {
            let (at, asked, got) =
                (self.at, call_name(asked.op, asked.channel), call_name(got.op, got.channel));
            return Err(diverged(&format!(
                "position {at}: the run asked {asked}, the recording's response was {got}"
            )));
        }
        // A diverged run's RECV may ask for less than the recording's
        // brought: the kernel copies `result` bytes into a buffer of `arg`.
        let most = read_head::<Request>(response).arg;
        if asked.op == RECV && got.result > most as i64 {
            let (at, n) = (self.at, got.result);
            return Err(diverged(&format!(
                "position {at}: the run asked for {most} bytes, the recording's response has {n}"
            )));
        }
        // An accept's response is the channel asked for and the peer, an
        // IPv4 sockaddr (a diverged run's may be a stream's bytes).
        let family = bytes.get(RESPONSE_HEAD..RESPONSE_HEAD + 2);
        let connection =
            got.result == most as i64 && family == Some(&(libc::AF_INET as u16).to_le_bytes());
        match call {
            Call::Listen { channel, .. } if got.result == 0 => _ = self.listeners.insert(channel),
            Call::Hangup { channel, how: HANGUP_CLOSE } => _ = self.listeners.remove(&channel),
            Call::Recv { channel, .. }
                if self.listeners.contains(&channel) && got.result >= 0 && !connection =>
            {
                let at = self.at;
                return Err(diverged(&format!(
                    "position {at}: the run accepted on {channel}, the recording's response was no connection"
                )));
            }
            _ => {}
        }
        self.at += 1;
        let to = response.get_mut(..bytes.len()).ok_or_else(|| diverged("a smaller buffer"))?;
        to.copy_from_slice(bytes);
        let then = if self.until == Some(self.at) { Then::Stop } else { Then::Run };
        Ok((bytes.len(), then))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::respond::Live;
    use kernook_vmm::{Exit, Ran};
    use std::fs::File;

    /// Stands in for a VM's host: stdin from a list, output kept.
    #[derive(Default)]
    struct Fake {
        inputs: Vec<&'static [u8]>,
        output: Vec<u8>,
    }

    impl Source for Fake {
        fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
            if channel != LOG {
                self.output.extend(bytes);
            }
            Ok(())
        }
        fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            let input = self.inputs.remove(0);
            buf[..input.len()].copy_from_slice(input);
            Ok(Some(input.len()))
        }
    }

    /// A call's request: `op` on `channel`.
    fn request(op: u32, channel: u32) -> [u8; size_of::<Request>()] {
        let mut head = [0; size_of::<Request>()];
        write_head(&mut head, Request { op, channel, arg: 16, flags: 0 });
        head
    }

    /// A guest that echoes, prefixed, each response it gets (a RECV of
    /// stdin's), until an empty one, or a pause.
    fn guest(host: &mut dyn Host) -> io::Result<Ran> {
        let mut buf = [0u8; 64];
        loop {
            // The request in the buffer the response goes to, as the VMM has it.
            buf[..REQUEST_HEAD].copy_from_slice(&request(RECV, STDIN));
            let (n, Then::Run) = host.respond(Call::Stdin(16), &mut buf)? else {
                return Ok(Ran::Paused);
            };
            if n == RESPONSE_HEAD {
                return Ok(Ran::Exited(Exit::Code(3)));
            }
            host.output(STDOUT, b"> ")?;
            host.output(STDOUT, &buf[RESPONSE_HEAD..n])?;
        }
    }

    fn header() -> Header {
        let run = Run {
            cmd: vec!["sh".into()],
            env: vec!["A=b".into()],
            cwd: "/".into(),
            boot_time_ns: 7,
            seed: 3,
            ram: 1 << 30,
        };
        Header { image: "ab".into(), run }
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

    /// A journal's record of a response to `op` on `channel`: `result`,
    /// at `time`, and `data`.
    fn response(op: u32, channel: u32, result: i64, time: u64, data: &[u8]) -> Vec<u8> {
        let mut response = vec![0; RESPONSE_HEAD];
        write_head(&mut response, Response { op, channel, result, time });
        response.extend(data);
        framed(&response)
    }

    /// One call of a replay of `records`, with a buffer of `size`.
    fn ask(replay: &mut Replay<Fake>, size: usize) -> io::Result<(usize, Then)> {
        let mut buf = vec![0; size];
        buf[..REQUEST_HEAD].copy_from_slice(&request(RECV, STDIN));
        replay.respond(Call::Stdin(16), &mut buf)
    }

    /// No arguments, one empty one, and several read back as written.
    #[test]
    fn header_round_trips() {
        for cmd in [vec![], vec![String::new()], vec!["a b".into(), String::new()]] {
            let mut h = header();
            h.run.cmd = cmd;
            let mut journal = Vec::new();
            Record::new(Live::new(Fake::default()), &mut journal, &h).unwrap();
            assert_eq!(parse(&journal).unwrap().0, h);
        }
    }

    /// A header's bytes are a file's: any log byte reads (a replay logs as
    /// it asks), and one cut short is not a journal, not a panic.
    #[test]
    fn a_header_of_any_bytes_reads_or_fails() {
        let record = header_record(&header(), None);
        let boot = record.iter().skip(4).position(|&b| b == 0).unwrap() + 4 + 1;
        let mut logs = record.clone();
        logs[boot + std::mem::offset_of!(Boot, log)] = 2;
        assert_eq!(parse(&logs).unwrap().0, header());
        let short = &record[4..boot + size_of::<Boot>() - 1];
        assert!(super::header(short).is_err());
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
        let responded = [2, 3, 0].map(|n| (RESPONSE_HEAD + n, Then::Run));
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
        let err = ask(&mut replay, RESPONSE_HEAD).unwrap_err();
        assert!(err.to_string().ends_with("a smaller buffer"), "{err}");
    }

    /// A recorded RECV that brought more than the run's RECV asks for is a
    /// divergence there, not more bytes than the kernel's buffer holds.
    #[test]
    fn a_longer_receive_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        ask(&mut replay, 64).unwrap();
        let mut buf = [0; 64];
        write_head(&mut buf, Request { op: RECV, channel: STDIN, arg: 2, flags: 0 });
        let err = replay.respond(Call::Stdin(2), &mut buf).unwrap_err();
        let want = "position 1: the run asked for 2 bytes, the recording's response has 3";
        assert!(err.to_string().ends_with(want), "{err}");
    }

    /// A replay stops after its n-th response when asked (a branch there),
    /// the rest of the journal after it; the journal's responses are
    /// positions, as many as are whole.
    #[test]
    fn a_replay_stops_at_a_position() {
        let journal = record();
        let records = parse(&journal).unwrap().1;
        let mut stopped = Replay::new(Fake::default(), &journal).unwrap().until(2);
        assert_eq!(guest(&mut stopped).unwrap(), Ran::Paused);
        assert_eq!(stopped.host.output, b"> x\n");
        assert_eq!(responses(stopped.rest()), 1);
        assert_eq!(responses(records), 3);
        // The last response's length, cut short.
        assert_eq!(responses(&records[..records.len() - 1]), 2);
    }

    /// A directory of its own for a test's files, empty.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kernook-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A replay from a position (a checkpoint's) records on as a branch of
    /// the journal replayed, its file holding none of it: read, the
    /// journal's first bytes up to there, its header and that many
    /// responses.
    #[test]
    fn a_recording_goes_on_from_a_replays_position() {
        let journal = record();
        let dir = scratch("position");
        let parent = dir.join("p");
        fs::write(&parent, &journal).unwrap();
        for at in 0..=3 {
            let replay = Replay::new(Fake::default(), &journal).unwrap().from(at).unwrap();
            let branch = dir.join(format!("p.{at}"));
            let out = File::create(&branch).unwrap();
            replay.record(Live::new(Fake::default()), out, parent.to_str().unwrap()).unwrap();
            assert_eq!(responses(&own(&branch)), 0);
            let read = read(&branch).unwrap();
            assert!(journal.starts_with(&read));
            assert_eq!(responses(parse(&read).unwrap().1), at);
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

    /// One RECV of stdin, served by `host`.
    fn take_input(host: &mut dyn Host) {
        let mut buf = [0u8; 64];
        buf[..REQUEST_HEAD].copy_from_slice(&request(RECV, STDIN));
        host.respond(Call::Stdin(16), &mut buf).unwrap();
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
        assert_eq!(responses(&own(&b)), 1);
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
        let mut buf = [0; 64];
        buf[..REQUEST_HEAD].copy_from_slice(&request(WAIT, 5));
        let err =
            replay.respond(Call::Wait { timeout: 0, freed: 0, listed: &[] }, &mut buf).unwrap_err();
        let want = "position 1: the run asked WAIT on 5, the recording's response was RECV on 0";
        assert!(err.to_string().ends_with(want), "{err}");
    }

    /// A diverged run that accepts on a listener where the recording
    /// received a stream's bytes on that channel number fails there, not
    /// handing the bytes to the kernel as a peer's address.
    #[test]
    fn an_accept_given_no_connection_is_caught() {
        let journal = [
            header_record(&header(), None),
            response(DIAL, 4, 0, 1, b""),
            response(RECV, 4, 5, 1, b"hello"),
        ]
        .concat();
        let mut replay = Replay::new(Fake::default(), &journal).unwrap();
        let mut buf = [0; 64];
        let mut ask = |op, arg, call| {
            write_head(&mut buf, Request { op, channel: 4, arg, flags: 0 });
            replay.respond(call, &mut buf).map(drop)
        };
        ask(DIAL, 0, Call::Listen { channel: 4, at: &[] }).unwrap();
        let err = ask(RECV, 5, Call::Recv { channel: 4, most: 5, peek: 0 }).unwrap_err();
        let want = "position 1: the run accepted on 4, the recording's response was no connection";
        assert!(err.to_string().ends_with(want), "{err}");
    }

    /// What `nook journal` shows of a journal: its lines (WAITs left out,
    /// two reads on one channel one line); with -v, each response, here
    /// positions 2 and 3.
    #[test]
    fn a_journal_shows() {
        let s = 1_000_000_000;
        let journal = [
            header_record(&header(), None),
            response(RECV, STDIN, 3, s, b"ls\n"),
            response(DIAL, 4, 0, 0, b""),
            response(WAIT, 0, 0, 2 * s, &[1, 0, 0, 0]),
            response(RECV, 4, 5, 2 * s, b"hello"),
            response(RECV, 4, 2, 3 * s, b"!!"),
            response(RECV, STDIN, -libc::EAGAIN as i64, 0, b""),
            response(RECV, STDIN, 0, 0, b""),
        ]
        .concat();
        let shown = "       0  stdin \"ls\\n\"
       1  DIAL on 4: 0
       3  RECV on 4: 2 reads, 7 bytes, 1.000 s
       5  stdin none yet (a stop, or a wait)
       6  stdin closed
";
        assert_eq!(show(&journal, false).unwrap(), shown);
        let every = "       2      1.000 WAIT on 0             0      4 \\x01\\x00\\x00\\x00
       3      1.000 RECV on 4             5      5 hello
";
        let verbose = show(&journal, true).unwrap();
        let lines: String = verbose.lines().skip(2).take(2).map(|l| format!("{l}\n")).collect();
        assert_eq!(lines, every);
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record();
        let err = replay(&journal[..journal.len() - 6]).unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
