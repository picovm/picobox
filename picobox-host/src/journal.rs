//! Journals: what a run took in, to replay it. A journal is the abi's
//! messages to the guest in order, and nothing from it: first a header,
//! its `Origin` (`frame`), a length (u32) and the bytes: a run's from
//! boot, `BOOT`, the image's name, NUL-ended, and the boot block the guest
//! is handed first (abi's bytes: what ran, when, in how much RAM); a
//! branch's, `BRANCH`, its parent's end (a u64) and name, its image and
//! run its chain's first journal's; then the events, each
//! a response from outside (`Responder::respond`'s, all that comes in, stdin
//! and the network, with the host's time where something came,
//! `time.md`), as written into the hypercall buffer, a length (u32) and
//! those bytes, but a POLL's own timeout, which brings nothing and is held
//! as its channel count alone, a u32 (`timed_out`, `timeout_channels`):
//! replay makes its response again. A branch's file holds only its own
//! events: its journal is its parent's up to the end, then them (`read`),
//! so a journal read starts with its chain's boot header.

use crate::Run;
use picobox_abi::*;
use std::error::Error;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// What a journal ran: enough, with the image, to run it again.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// The image: its manifest digest (hex), as `pbox run` records it.
    pub image: String,
    pub run: Run,
}

/// The journal `name` (beside the file that names it, or a full path) up
/// to `end`, a byte offset in it as `read` gives it: a branch's parent, a
/// checkpoint's journal where it was taken, a recording's so far. A
/// journal only grows, so that much of it never changes; and it is never
/// rewritten or removed while a branch points at it (`journals.md`).
pub struct Prefix {
    pub name: String,
    pub end: u64,
}

impl Prefix {
    /// The journal up to the end, read in `dir` (the branch's) if its
    /// name isn't a full path, below the branches `below` (`read_below`).
    pub fn journal(&self, dir: &Path, below: &mut Vec<FileId>) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut journal = read_below(&dir.join(&self.name), below)?;
        if journal.len() < self.end as usize {
            return Err(format!("{}: cut short", self.name).into());
        }
        journal.truncate(self.end as usize);
        Ok(journal)
    }

    /// The origin of a branch from here, a file beside the journal: it
    /// by its file name, so that a directory moved whole still reads.
    pub(crate) fn branch(&self) -> Origin {
        let name = Path::new(&self.name).file_name().unwrap().to_string_lossy().into_owned();
        Origin::Branch(Prefix { name, end: self.end })
    }
}

/// Where a journal starts: a run from boot, or a branch of its parent
/// (its image and run its chain's first journal's, so not repeated).
pub enum Origin {
    Boot(Header),
    Branch(Prefix),
}

/// An `Origin`'s tag, its frame's first byte.
const BOOT: u8 = 0;
const BRANCH: u8 = 1;

/// `origin` as a journal's first frame, framed by its length (u32):
/// `BOOT`, the image, NUL-ended, then the boot block the run hands its
/// guest first (abi's bytes, `Run::boot_block`), but for the console flag,
/// which isn't the run's (a replay writes its console as it asks), 0; or
/// `BRANCH`, the parent's end, then its name.
pub(crate) fn frame(origin: &Origin) -> Vec<u8> {
    let bytes = match origin {
        Origin::Boot(header) => {
            let boot = header.run.boot_block(false);
            [&[BOOT], header.image.as_bytes(), &[0], &boot].concat()
        }
        Origin::Branch(parent) => {
            [&[BRANCH], &parent.end.to_le_bytes()[..], parent.name.as_bytes()].concat()
        }
    };
    framed(&bytes)
}

/// `bytes` framed as a journal's events are (its header too):
/// their length (u32), then them (read back by `field`).
fn framed(bytes: &[u8]) -> Vec<u8> {
    [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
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
    let Origin::Branch(parent) = origin(field(&mut responses)?)? else { return Ok(bytes) };
    let mut journal = parent.journal(path.parent().unwrap(), below)?;
    journal.extend_from_slice(responses);
    Ok(journal)
}

/// Where a branch's file's own events begin in the journal `read` gives
/// (its parent's end), or None for a journal from boot: picobox-ui shows a
/// branch's own events.
pub fn parent_end(file: &[u8]) -> Result<Option<usize>, Box<dyn Error>> {
    let mut responses = file;
    Ok(match origin(field(&mut responses)?)? {
        Origin::Branch(parent) => Some(parent.end as usize),
        Origin::Boot(_) => None,
    })
}

/// Split a journal (as `read` gives it, starting with its chain's boot)
/// into its header and the responses after.
pub fn parse(journal: &[u8]) -> Result<(Header, &[u8]), Box<dyn Error>> {
    let mut responses = journal;
    let Origin::Boot(header) = origin(field(&mut responses)?)? else {
        return Err("a branch's own file, not read whole".into());
    };
    Ok((header, responses))
}

/// A header frame's bytes (past its length) back into its `Origin`.
pub(crate) fn origin(bytes: &[u8]) -> Result<Origin, Box<dyn Error>> {
    match bytes.split_first() {
        Some((&BOOT, boot)) => Ok(Origin::Boot(header(boot)?)),
        Some((&BRANCH, branch)) => {
            let (end, name) = branch.split_first_chunk::<8>().ok_or("not a journal")?;
            let name = String::from_utf8(name.to_vec())?;
            Ok(Origin::Branch(Prefix { name, end: u64::from_le_bytes(*end) }))
        }
        _ => Err("not a journal".into()),
    }
}

/// A boot's header bytes (past its tag) back into its `Header`, its boot
/// block by abi's `read_boot` (its run in the entrypoint's EXEC,
/// CONTROL's first message).
fn header(bytes: &[u8]) -> Result<Header, Box<dyn Error>> {
    let nul = bytes.iter().position(|&b| b == 0).ok_or("not a journal")?;
    let block = &bytes[nul + 1..];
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
        ram: boot.ram,
        serve: flags & picobox_init::BACKGROUND != 0,
    };
    Ok(Header { image: String::from_utf8(bytes[..nul].to_vec())?, run })
}

/// An event of a journal: a response and its data, or a POLL's own
/// timeout, its channel count (`timeout_channels`).
#[derive(Debug, PartialEq)]
pub enum Event<'a> {
    Response(Response, &'a [u8]),
    Timeout(u32),
}

/// A journal's events (after its header), in order: the whole ones, so
/// their count is an index (`Replay::until`), such as after the commands
/// so far of a journal still being written.
pub fn events(mut events: &[u8]) -> impl Iterator<Item = Event<'_>> {
    std::iter::from_fn(move || {
        let bytes = field(&mut events).ok()?;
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
            Some((at, time, crate::argv(message)))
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
pub(crate) fn call_name(op: u32, channel: u32) -> String {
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
pub(crate) fn field<'a>(events: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let mut rest = *events;
    let n = u32::from_le_bytes(take(&mut rest, 4)?.try_into().unwrap());
    let bytes = take(&mut rest, n as usize)?;
    *events = rest;
    Ok(bytes)
}

/// The channel count a POLL's own timeout's event holds (`timed_out`), if
/// `event` is one: 4 bytes, shorter than any response's head.
pub(crate) fn timeout_channels(event: &[u8]) -> Option<u32> {
    event.try_into().ok().map(u32::from_le_bytes)
}

/// The bytes a POLL's own timeout's event stands for (`timed_out`):
/// nothing ready on its `channels`, no host time. A POLL awaiting another
/// count fails `check_response`; a call other than a POLL, given a POLL's
/// on channel 0 still, fails as another call.
pub(crate) fn timeout_event(channels: u32) -> Vec<u8> {
    let mut event = vec![0; RESPONSE_HEAD + channels as usize * size_of::<u32>()];
    Response { op: POLL, channel: 0, result: 0, time: 0 }.write(&mut event);
    event
}

pub(crate) fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Recorder;
    use crate::replay::Replay;
    use picobox_vmm::live::{Input, Live, Source};
    use picobox_vmm::{Exit, Ran, Responder, Then};
    use std::fs::File;
    use std::io::Write;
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
    fn guest(host: &mut dyn Responder) -> io::Result<Ran> {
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
            ram: 1 << 30,
            serve: true,
        };
        Header { image: "ab".into(), run }
    }

    /// The header of a journal of `header()` from boot.
    fn boot_frame() -> Vec<u8> {
        frame(&Origin::Boot(header()))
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
            let parent = Prefix { name: parent.into(), end: 0 };
            fs::write(dir.join(file), frame(&Origin::Branch(parent))).unwrap();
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

    /// No arguments, one empty one, and several read back as written.
    #[test]
    fn header_round_trips() {
        let cmds = [vec![], vec![String::new()], vec!["a b".into(), String::new()]];
        for cmd in cmds {
            let mut h = header();
            h.run.cmd = cmd;
            let mut journal = Vec::new();
            Recorder::new(Live::new(Fake::default()), &mut journal, &h, None).unwrap();
            assert_eq!(parse(&journal).unwrap().0, h);
        }
    }

    /// A header's bytes are a file's: any console byte reads (a replay writes
    /// its console as it asks), and one cut short is not a journal, not a panic.
    #[test]
    fn a_header_of_any_bytes_reads_or_fails() {
        let frame = boot_frame();
        let boot = frame.iter().skip(5).position(|&b| b == 0).unwrap() + 5 + 1;
        let mut console = frame.clone();
        console[boot + std::mem::offset_of!(Boot, console)] = 2;
        assert_eq!(parse(&console).unwrap().0, header());
        let short = &frame[4..boot + size_of::<Boot>() - 1];
        assert!(origin(short).is_err());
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

    /// A recording from a replay's index (a checkpoint's, `Replay::end`)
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
            let end =
                Replay::new(Fake::default(), &journal).unwrap().starting_at(at).unwrap().end();
            let name = parent.to_str().unwrap().to_owned();
            let out: Box<dyn Write> = Box::new(io::sink());
            let host = Live::new(Fake::default());
            let there = Some(Prefix { name, end });
            let mut rec = Recorder { host, out, header: header(), journal: there };
            let branch = dir.join(format!("p.{at}"));
            let name = branch.to_str().unwrap().to_owned();
            rec.branch(Box::new(File::create(&branch).unwrap()), name).unwrap();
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
    fn take_input(host: &mut dyn Responder) {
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
        let name = |path: &Path| path.to_str().unwrap().to_owned();
        let out = File::create(&p).unwrap();
        let mut rec = Recorder::new(Live::new(fake), out, &header(), Some(name(&p))).unwrap();
        take_input(&mut rec);
        let mut copy = fs::read(&p).unwrap();
        rec.branch(File::create(&a).unwrap(), name(&a)).unwrap();
        take_input(&mut rec);
        copy.extend(own(&a));
        rec.branch(File::create(&b).unwrap(), name(&b)).unwrap();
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

    /// A branch's file starts with its parent alone, the run not in it:
    /// read, its journal starts with the parent's boot header, the run
    /// and image a replay or `pbox journal` finds; that read written out
    /// (`pbox journal --flatten`) is a journal from boot of its own, the
    /// same events, needing no other file.
    #[test]
    fn a_branch_holds_its_parent_alone() {
        let dir = scratch("origin");
        let [p, a, flat_file] = ["p", "p.a", "flat"].map(|name| dir.join(name));
        let fake = Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() };
        let name = |path: &Path| path.to_str().unwrap().to_owned();
        let out = File::create(&p).unwrap();
        let mut rec = Recorder::new(Live::new(fake), out, &header(), Some(name(&p))).unwrap();
        take_input(&mut rec);
        let end = rec.journal().unwrap().end;
        rec.branch(File::create(&a).unwrap(), name(&a)).unwrap();
        let Ran::Exited(_) = guest(&mut rec).unwrap() else { panic!("paused") };
        rec.finish().unwrap();
        let file = fs::read(&a).unwrap();
        let parent = Prefix { name: "p".into(), end };
        assert!(file.starts_with(&frame(&Origin::Branch(parent))));
        let boot = header().run.boot_block(false);
        assert!(!file.windows(boot.len()).any(|bytes| bytes == boot), "the run in a branch");
        assert_eq!(parent_end(&file).unwrap(), Some(end as usize));
        assert_eq!(parent_end(&fs::read(&p).unwrap()).unwrap(), None);
        let flat = read(&a).unwrap();
        assert!(flat.starts_with(&boot_frame()));
        let (found, rest) = parse(&flat).unwrap();
        assert_eq!(found, header());
        assert_eq!(events(rest).count(), 3);
        fs::write(&flat_file, &flat).unwrap();
        fs::remove_file(&p).unwrap();
        assert_eq!(read(&flat_file).unwrap(), flat);
        assert_eq!(replay(&flat).unwrap(), b"> x\n> yz\n");
        fs::remove_dir_all(&dir).unwrap();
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
            boot_frame(),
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
            boot_frame(),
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
    fn poll_once(host: &mut dyn Responder) -> (Response, Vec<u8>) {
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
        let mut rec = Recorder::new(Live::new(fake), &mut journal, &header(), None).unwrap();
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
        let journal = [boot_frame(), framed(&1u32.to_le_bytes())].concat();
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
