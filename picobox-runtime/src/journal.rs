//! Journals: what a run took in, to replay it: the abi's messages to the
//! guest in order, and nothing from it.
//!
//! First a header framed by its length (u32): a
//! run from boot's `BOOT`, a publish byte, the image's name, NUL-ended, and the boot block
//! the guest is handed first. A branch has its parent's kind, byte offset and event
//! index (both u64), then its filename. Then the events, each a response from outside
//! (`Responder::respond`'s: stdin, the network, and the host's time where
//! something came, `time.md`) as written into the call area, a length
//! (u32) and those bytes; but a POLL's own timeout, which brings nothing,
//! is held as its channel count alone, a u32 (`is_timed_out`, `event`),
//! and replay makes its response again. A branch's file holds only its
//! own events: its journal is its parent's up to the end, then them
//! (`read`).

use crate::{BootConfig, Exec};
use picobox_abi::*;
use std::error::Error;
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// What a journal ran: enough, with the image, to run it again.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// The image: its manifest digest (hex), as `pbox run` records it.
    pub image: String,
    pub run: BootConfig,
    /// Whether branches should request a host address for guest listeners.
    pub publish: bool,
}

/// The journal `name` (beside the file that names it, or a full path) up
/// to `end`, a byte offset in it as `read` gives it: a branch's parent, a
/// checkpoint's journal where it was taken, a recording's so far. A
/// journal only grows, so that much of it never changes; and it is never
/// rewritten or removed while a branch points at it (`journals.md`).
pub struct Prefix {
    pub name: String,
    pub end: u64,
    /// Only a generated branch name has a suffix to replace. A user
    /// can give a boot journal any extension, even another VM's name.
    pub(crate) is_branch: bool,
}

/// A fixed position recorded by both a branch and a checkpoint.
pub(crate) struct Cut {
    pub journal: Prefix,
    pub index: u64,
}

/// A header frame's first byte.
const BOOT: u8 = 0;
const BRANCH: u8 = 1;
const NESTED: u8 = 2;

impl Header {
    /// Image and boot block, with the console off for replay.
    pub(crate) fn boot_frame(&self) -> Vec<u8> {
        let boot = self.run.boot_block(false);
        framed(&[&[BOOT, self.publish as u8], self.image.as_bytes(), &[0], &boot].concat())
    }
}

impl Prefix {
    /// A branch or checkpoint names its parent by filename so the
    /// directory can move as a whole.
    pub(crate) fn branch_frame(&self, index: u64) -> Vec<u8> {
        let tag = if self.is_branch { NESTED } else { BRANCH };
        let name = Path::new(&self.name).file_name().unwrap();
        let end = self.end.to_le_bytes();
        framed(&[&[tag], &end[..], &index.to_le_bytes(), name.as_encoded_bytes()].concat())
    }
}

/// `bytes` framed as a journal's events are (its header too):
/// their length (u32), then them (read back by `field`).
fn framed(bytes: &[u8]) -> Vec<u8> {
    [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
}

/// Read the boot header and leave a buffered stream of its events.
pub fn open(path: &Path) -> Result<(Header, impl io::BufRead), Box<dyn Error>> {
    let mut events = History::open(path, 0, u64::MAX)?;
    let header = read_header(&mut events)?;
    Ok((header, events))
}

/// The journal at `path` whole, as one file holding it all would: a
/// branch's is its parent's up to its end (read so in turn), then the
/// responses in its file.
pub fn read(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bytes = Vec::new();
    History::open(path, 0, u64::MAX)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn read_field(input: &mut dyn Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    let mut bytes = Vec::new();
    input.take(len as u64).read_to_end(&mut bytes)?;
    if bytes.len() != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}

/// A backwards walk collects the file ranges to read forwards. Keep only
/// the current file open even for a long chain of branches.
pub(crate) struct History {
    file: fs::File,
    later: Vec<(PathBuf, u64, u64)>,
    position: u64,
    end: u64,
    pub is_branch: bool,
}

fn open_file(path: &Path) -> io::Result<fs::File> {
    fs::File::open(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

impl History {
    /// Start at a checkpoint's logical byte offset, or zero for the boot
    /// header. Ignore generations that begin beyond the requested event.
    pub fn open(path: &Path, start: u64, target: u64) -> Result<BufReader<Self>, Box<dyn Error>> {
        let mut path = path.to_owned();
        let mut later = Vec::new();
        let mut end = None;
        let mut is_branch = false;
        loop {
            let mut file = open_file(&path)?;
            let meta = file.metadata()?;
            if !meta.is_file() && start == 0 && end.is_none() {
                // A journal streamed to stdin has no parents or known end.
                return Ok(BufReader::new(Self {
                    file,
                    later,
                    position: 0,
                    end: u64::MAX,
                    is_branch,
                }));
            }
            let header = read_field(&mut file)?;
            let parent = parent(&header)?;
            if end.is_none() {
                is_branch = parent.is_some();
            }
            let (base, index, offset) = match &parent {
                None => (0, 0, 0),
                Some(p) => (p.journal.end, p.index, 4 + header.len() as u64),
            };
            let available = base + (meta.len() - offset);
            let until = end.unwrap_or(available);
            if until > available || start > until {
                return Err(format!("{}: cut short", path.display()).into());
            }
            if start >= base {
                file.seek(SeekFrom::Start(offset + (start - base)))?;
                let history = Self { file, later, position: start, end: until, is_branch };
                return Ok(BufReader::with_capacity(64 << 10, history));
            }
            if base < until && index < target {
                later.push((path.clone(), offset, until));
            }
            end = Some(until.min(base));
            path.set_file_name(parent.unwrap().journal.name);
        }
    }

    /// The next frame's logical byte offset, excluding any read-ahead.
    pub fn offset(input: &BufReader<Self>) -> u64 {
        input.get_ref().position - input.buffer().len() as u64
    }
}

impl Read for History {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position == self.end {
            let Some((path, offset, end)) = self.later.pop() else { return Ok(0) };
            self.file = open_file(&path)?;
            self.file.seek(SeekFrom::Start(offset))?;
            self.end = end;
        }
        let n = (&self.file).take(self.end - self.position).read(buf)?;
        if n == 0 && !buf.is_empty() && self.end != u64::MAX {
            return Err(diverged("the journal is cut short"));
        }
        self.position += n as u64;
        Ok(n)
    }
}

pub(crate) fn read_header(input: &mut impl Read) -> Result<Header, Box<dyn Error>> {
    boot_header(&read_field(input)?).ok_or_else(|| "a branch's own file, not read whole".into())
}

/// Split a journal (as `read` gives it, starting with its chain's boot)
/// into its header and the responses after.
pub fn parse(journal: &[u8]) -> Result<(Header, &[u8]), Box<dyn Error>> {
    let mut responses = journal;
    let header = read_header(&mut responses)?;
    Ok((header, responses))
}

/// Follow the parent without decoding a root's command and environment.
pub(crate) fn parent(bytes: &[u8]) -> Result<Option<Cut>, Box<dyn Error>> {
    match bytes.split_first() {
        Some((&BOOT, _)) => Ok(None),
        Some((&tag @ (BRANCH | NESTED), branch)) => {
            let (end, rest) = branch.split_first_chunk::<8>().unwrap();
            let (index, name) = rest.split_first_chunk::<8>().unwrap();
            let name = String::from_utf8(name.to_vec()).unwrap();
            let journal = Prefix { name, end: u64::from_le_bytes(*end), is_branch: tag == NESTED };
            Ok(Some(Cut { journal, index: u64::from_le_bytes(*index) }))
        }
        _ => Err("not a journal".into()),
    }
}

fn entrypoint(command: control::Command<'_>) -> Exec {
    let control::Command { argc, envc, strings, .. } = command;
    let mut strings = strings.split(|&b| b == 0).map(|s| String::from_utf8(s.to_vec()).unwrap());
    let cwd = strings.next().unwrap();
    let user = strings.next().unwrap();
    let mut take = |n| strings.by_ref().take(n).collect::<Vec<_>>();
    Exec { cwd, user, argv: take(argc), env: take(envc) }
}

/// A boot frame back into its `Header`, its boot
/// block by abi's `read_boot` (its run in the entrypoint's EXEC,
/// CONTROL's first message).
pub(crate) fn boot_header(frame: &[u8]) -> Option<Header> {
    let [BOOT, publish, bytes @ ..] = frame else { return None };
    let nul = bytes.iter().position(|&b| b == 0).unwrap();
    let (boot, control) = read_boot(&bytes[nul + 1..]);
    let entry = control::Command::read(&control[control::HEAD..]).unwrap();
    let run =
        BootConfig { exec: entrypoint(entry), boot_time_ns: boot.boot_time_ns, ram: boot.ram };
    let image = String::from_utf8(bytes[..nul].to_vec()).unwrap();
    Some(Header { image, run, publish: *publish != 0 })
}

/// A response with its payload (or its length before the payload is read),
/// or a POLL timeout, which records only the number of channels.
#[derive(Debug, PartialEq)]
pub enum Event<T> {
    Response(Response, T),
    Timeout(u32),
}

/// Read just the framing so replay can receive the payload directly into
/// the VM's call area, while inspection can borrow or skip it.
pub(crate) fn event(input: &mut impl Read) -> io::Result<Event<usize>> {
    let mut word = [0; 4];
    input.read_exact(&mut word)?;
    let len = u32::from_le_bytes(word) as usize;
    if len == 4 {
        input.read_exact(&mut word)?;
        return Ok(Event::Timeout(u32::from_le_bytes(word)));
    }
    let len = len.checked_sub(RESPONSE_HEAD).ok_or(io::ErrorKind::InvalidData)?;
    let mut head = [0; RESPONSE_HEAD];
    input.read_exact(&mut head)?;
    Ok(Event::Response(Response::read(&head), len))
}

/// Whole events after the boot header, up to the last complete response.
pub fn events(mut input: &[u8]) -> impl Iterator<Item = Event<&[u8]>> {
    std::iter::from_fn(move || {
        Some(match event(&mut input).ok()? {
            Event::Response(head, len) => Event::Response(head, input.split_off(..len)?),
            Event::Timeout(channels) => Event::Timeout(channels),
        })
    })
}

/// Print one line per whole event after the boot header, relative to
/// the first host timestamp. A journal may still be growing.
pub fn show(mut input: impl Read, mut out: impl io::Write) -> io::Result<()> {
    let mut first = None;
    let mut data = Vec::new();
    for at in 0u64.. {
        match event(&mut input) {
            Ok(Event::Response(Response { op, channel, result, time }, len)) => {
                data.clear();
                (&mut input).take(len as u64).read_to_end(&mut data)?;
                if data.len() < len {
                    break;
                }
                let t = if time > 0 {
                    let elapsed = time.saturating_sub(*first.get_or_insert(time));
                    format!("{:.3}", elapsed as f64 / 1e9)
                } else {
                    "-".into()
                };
                let call = call_name(op, channel);
                let head = data[..len.min(32)].escape_ascii();
                writeln!(out, "{at:>8} {t:>10} {call:<14} {result:>8} {len:>6} {head}")?;
            }
            Ok(Event::Timeout(channels)) => {
                let len = channels as usize * size_of::<u32>();
                writeln!(
                    out,
                    "{at:>8} {:>10} {:<14} {:>8} {len:>6} ",
                    "-", "POLL on 0", "timeout"
                )?;
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A call as a person reads it: its op's name, and its channel.
pub(crate) fn call_name(op: u32, channel: u32) -> String {
    format!("{} on {channel}", OP_NAMES.get(op as usize).unwrap_or(&"?"))
}

pub(crate) fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{HostIo, Input, Live};
    use crate::record::Recorder;
    use crate::replay::Replay;
    use picobox_vmm::{Answer, Exit, Ran, Responder};
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::{AsRawFd, RawFd};

    /// Stands in for a VM's host: stdin from a list, output kept.
    #[derive(Default)]
    struct Fake {
        inputs: Vec<&'static [u8]>,
        output: Vec<u8>,
        /// What a POLL awaiting CONTROL polls (`HostIo::stdin_fd`).
        stdin_fd: Option<RawFd>,
    }

    impl HostIo for Fake {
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
    fn guest(host: &mut dyn Responder) -> io::Result<Ran> {
        let mut buf = [0u8; 64];
        loop {
            let Answer { len, stop, .. } = host.respond(STDIN_READ, &mut buf, &mut || {})?;
            if stop {
                return Ok(Ran::Stopped);
            }
            if len == 0 {
                return Ok(Ran::Exited(Exit::Code(3)));
            }
            host.output(Channel::STDOUT, b"> ")?;
            host.output(Channel::STDOUT, &buf[..len])?;
        }
    }

    fn header() -> Header {
        let exec = Exec {
            cwd: "/".into(),
            user: "agent".into(),
            argv: vec!["sh".into()],
            env: vec!["A=b".into()],
        };
        let run = BootConfig { exec, boot_time_ns: 7, ram: 1 << 30 };
        Header { image: "ab".into(), run, publish: true }
    }

    /// A run of `guest`.
    fn record() -> Vec<u8> {
        let host = Live::new(Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() });
        let mut journal = Vec::new();
        let mut rec = Recorder::new(host, &mut journal, &header(), None).unwrap();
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
    fn ask(replay: &mut Replay<Fake, &[u8]>, size: usize) -> io::Result<(usize, bool)> {
        let answer = replay.respond(STDIN_READ, &mut vec![0; size], &mut || {})?;
        Ok((answer.len, answer.stop))
    }

    /// No arguments, one empty one, and several read back as written.
    #[test]
    fn header_round_trips() {
        let argvs = [vec![], vec![String::new()], vec!["a b".into(), String::new()]];
        for argv in argvs {
            let mut h = header();
            h.run.exec.argv = argv;
            let mut journal = Vec::new();
            Recorder::new(Live::new(Fake::default()), &mut journal, &h, None).unwrap();
            assert_eq!(parse(&journal).unwrap().0, h);
        }
    }

    /// Any console byte reads (a replay writes its console as it asks).
    #[test]
    fn a_header_of_any_console_reads() {
        let frame = header().boot_frame();
        let boot = frame.len() - header().run.boot_block(false).len();
        let mut console = frame.clone();
        let console_at = size_of::<u64>() + size_of::<u32>(); // after the clock and the length
        console[boot + console_at] = 2;
        assert_eq!(parse(&console).unwrap().0, header());
    }

    /// A file that takes 3 bytes a write, after an interrupted one each
    /// time: what a signal to the VMM (a stop) and a short write do.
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
        let mut rec = Recorder::new(host, &mut choppy, &header(), None).unwrap();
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
        let responded = [2, 3, 0].map(|n| (n, false));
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
        assert_eq!(events(replay.rest()).count(), 2);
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

    /// A recording from a replay's index
    /// goes on as a branch of the journal replayed, its file holding none
    /// of it: read, the journal's first bytes up to there, its header and
    /// that many responses.
    #[test]
    fn a_recording_goes_on_from_a_replays_position() {
        let journal = record();
        let dir = scratch("index");
        let parent = dir.join("p");
        fs::write(&parent, &journal).unwrap();
        for at in 0..=3 {
            let mut replay = Replay::new(Fake::default(), &journal).unwrap();
            for _ in 0..at {
                take_input(&mut replay);
            }
            let end = (journal.len() - replay.rest().len()) as u64;
            let name = parent.to_str().unwrap().to_owned();
            let host = Live::new(Fake::default());
            let there = Some(Prefix { name, end, is_branch: false });
            let mut rec = Recorder { host, out: None, header: header(), journal: there };
            let branch = dir.join(format!("p.{at}"));
            let name = branch.to_str().unwrap().to_owned();
            rec.branch(File::create(&branch).unwrap(), name, at as u64).unwrap();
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
        read_field(&mut responses).unwrap();
        responses.to_vec()
    }

    fn prefix(path: &Path, start: u64, range: std::ops::Range<u64>) -> Vec<u8> {
        let mut input = History::open(path, start, range.end).unwrap();
        let count = range.end - range.start + u64::from(start == 0);
        let mut bytes = Vec::new();
        for _ in 0..count {
            bytes.extend(framed(&read_field(&mut input).unwrap()));
        }
        assert_eq!(History::offset(&input), start + bytes.len() as u64);
        bytes
    }

    #[test]
    fn indexed_read_crosses_a_split_length() {
        let dir = scratch("split");
        let path = dir.join("journal");
        let mut bytes = header().boot_frame();
        // Two bytes of the next length fall in each read.
        let len = (64 << 10) - bytes.len() - 4 - 2;
        bytes.extend(framed(&vec![0; len]));
        bytes.extend(framed(b"second"));
        let end = bytes.len();
        bytes.extend(framed(b"third"));
        fs::write(&path, &bytes).unwrap();
        assert_eq!(prefix(&path, 0, 0..2), bytes[..end]);
        fs::remove_dir_all(dir).unwrap();
    }

    /// One read of stdin, served by `host`.
    fn take_input(host: &mut dyn Responder) {
        host.respond(STDIN_READ, &mut [0u8; 64], &mut || {}).unwrap();
    }

    /// A live branch's journal (a branch of a branch too) holds its own
    /// responses, its header pointing at its parent's as far as it had
    /// come: read, it is the parent's file as it was, then the branch's
    /// responses, whatever the parent wrote after, its directory moved
    /// whole too, and replays as the run; one whose parent is gone fails.
    #[test]
    fn a_branch_reads_as_its_copy() {
        let dir = scratch("chain");
        let [p, a, b] = ["p", "p.a", "p.b"].map(|name| dir.join(name));
        let fake = Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() };
        let name = |path: &Path| path.to_str().unwrap().to_owned();
        let out = File::create(&p).unwrap();
        let mut rec = Recorder::new(Live::new(fake), out, &header(), Some(name(&p))).unwrap();
        take_input(&mut rec);
        let mut copy = fs::read(&p).unwrap();
        let end = rec.journal.as_ref().unwrap().end;
        rec.branch(File::create(&a).unwrap(), name(&a), 1).unwrap();
        take_input(&mut rec);
        let file = fs::read(&a).unwrap();
        let parent = Prefix { name: "p".into(), end, is_branch: false };
        assert!(file.starts_with(&parent.branch_frame(1)));
        let boot = header().run.boot_block(false);
        assert!(!file.windows(boot.len()).any(|bytes| bytes == boot), "the run in a branch");
        copy.extend(own(&a));
        rec.branch(File::create(&b).unwrap(), name(&b), 2).unwrap();
        let Ran::Exited(_) = guest(&mut rec).unwrap() else { panic!("paused") };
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
        // Flattening keeps the boot header and needs no parent after the move.
        assert!(chained.starts_with(&header().boot_frame()));
        let (found, rest) = parse(&chained).unwrap();
        assert_eq!(found, header());
        assert_eq!(events(rest).count(), 3);
        let boot = header().boot_frame();
        assert_eq!(prefix(&b, 0, 0..0), boot);
        assert_eq!(prefix(&b, 0, 0..1), chained[..end as usize]);
        let second = own(&moved.join("p.a"));
        assert_eq!(prefix(&b, end, 1..2), second);
        let suffix = |path: &Path, start| {
            let mut bytes = Vec::new();
            History::open(path, start, u64::MAX).unwrap().read_to_end(&mut bytes).unwrap();
            bytes
        };
        for start in [0, end - 1, end, end + 1, chained.len() as u64] {
            assert_eq!(suffix(&b, start), chained[start as usize..]);
        }
        // Rewinding b into the root skips both intervening tails.
        let early = Prefix { name: name(&b), end, is_branch: true };
        let child = moved.join("p.c");
        fs::write(&child, early.branch_frame(1)).unwrap();
        assert_eq!(read(&child).unwrap(), chained[..end as usize]);
        let flat = moved.join("flat");
        fs::write(&flat, &chained).unwrap();
        File::options().write(true).open(&p).unwrap().set_len(end - 1).unwrap();
        assert!(read(&child).unwrap_err().to_string().contains("cut short"));
        fs::remove_file(&p).unwrap();
        // A checkpoint at the cut needs no earlier bytes.
        assert_eq!(suffix(&b, end), chained[end as usize..]);
        File::options().append(true).open(&b).unwrap().write_all(&framed(b"later")).unwrap();
        assert_eq!(prefix(&b, end, 1..3), chained[end as usize..]);
        let err = read(&b).unwrap_err().to_string();
        assert!(err.starts_with(p.to_str().unwrap()), "{err}");
        assert_eq!(read(&flat).unwrap(), chained);
        assert_eq!(replay(&chained).unwrap(), b"> x\n> yz\n");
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
        assert_eq!(events(replay.rest()).count(), 1);
    }

    /// A corrupted journal whose accept took another channel than the
    /// run named fails there, not handing the kernel a connection on a
    /// channel it didn't open.
    #[test]
    fn an_accept_on_another_channel_is_caught() {
        let journal = [
            header().boot_frame(),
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

    fn display(journal: &[u8]) -> String {
        let mut bytes = Vec::new();
        show(parse(journal).unwrap().1, &mut bytes).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    /// What `pbox journal` shows of a journal: each response, a line each
    /// (a POLL's own timeout's: `timeouts_record_as_their_channel_count`).
    #[test]
    fn a_journal_shows() {
        let s = 1_000_000_000;
        let journal = [
            header().boot_frame(),
            response(RECV, CONTROL, 3, s, b"ls\n"),
            response(POLL, 0, 0, 2 * s, &[1, 0, 0, 0]),
        ]
        .concat();
        let shown = "       0      0.000 RECV on 0             3      3 ls\\n
       1      1.000 POLL on 0             0      4 \\x01\\x00\\x00\\x00\n";
        assert_eq!(display(&journal), shown);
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
        let all: [Event<&[u8]>; 3] =
            [Event::Response(hello, b"hello"), Event::Timeout(2), Event::Response(dial, b"")];
        assert_eq!(events(&responses).collect::<Vec<_>>(), all);
        let cut = &responses[..responses.len() - 1];
        assert_eq!(events(cut).collect::<Vec<_>>(), all[..2]);
    }

    /// A POLL of stdin (CONTROL) for a second, asked of `host`: its
    /// response's head and words.
    fn poll_once(host: &mut dyn Responder) -> (Response, Vec<u8>) {
        let channels = [pair((CONTROL, 1))]; // POLLIN
        let wait = Hypercall::Poll { channels: &channels, timeout: 1_000_000 };
        let mut words = [9; 4];
        let Answer { response, len, .. } = host.respond(wait, &mut words, &mut || {}).unwrap();
        (response, words[..len].to_vec())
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
        let mut rec = Recorder::new(Live::new(fake), &mut journal, &header(), None).unwrap();
        let ran: Vec<_> = (0..3).map(|_| poll_once(&mut rec)).collect();
        let Ran::Exited(_) = guest(&mut rec).unwrap() else { panic!("paused") };
        rec.finish().unwrap();
        let timed_out = Response { op: POLL, channel: 0, result: 0, time: 0 };
        assert_eq!(ran, vec![(timed_out, vec![0; 4]); 3]);
        let events = parse(&journal).unwrap().1;
        assert_eq!(events[..24], [4, 0, 0, 0, 1, 0, 0, 0].repeat(3));
        let shown = display(&journal);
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
        let journal = [header().boot_frame(), framed(&1u32.to_le_bytes())].concat();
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
        let mut rec = Recorder::new(Live::new(fake), &mut journal, &header(), None).unwrap();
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
