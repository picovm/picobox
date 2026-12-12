//! Journals: what a run took in, to replay it. A journal is the abi's
//! messages to the guest in order, and nothing from it: first a header,
//! `H` and its fields, each a length (u32) and the bytes: what ran and
//! when, and from where (see `Header`); then each answer from outside
//! (`Host::call`'s, all that comes in, stdin and the network, with the
//! host's time where something came, `time.md`), as written into the
//! hypercall buffer, a length (u32) and those bytes. The guest is
//! deterministic, so the same image, command, seed, and inputs give the
//! same output and calls: replay answers from the journal, and checks only that
//! the run asks for exactly the answers recorded, then exits by itself.
//! Neither output, requests, nor the exit are kept: a replay's exit is
//! its own result.

use kernook_vmm::{Host, Log, Net, Reply, Run};
use std::error::Error;
use std::io::{self, Write};

/// What a journal ran: enough, with the image, to run it again.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// The image: its manifest digest (hex), as `nook run` records it, or a
    /// reference.
    pub image: String,
    pub run: Run,
    /// What the kernel logged as it ran (`nook run --log`): its log uses
    /// the kernel's heap, so the run is that run only with it, and a
    /// replay boots with it too, whether it shows the log or not
    /// (`host::start`).
    pub log: Log,
}

/// `header` as a journal's first record.
pub fn header_record(header: &Header) -> Vec<u8> {
    // Each string ends in a NUL, which no argument or variable can hold.
    let strings = |v: &[String]| v.iter().flat_map(|s| s.bytes().chain([0])).collect::<Vec<_>>();
    let run = &header.run;
    record(
        b'H',
        &[
            header.image.as_bytes(),
            &strings(&run.cmd),
            &strings(&run.env),
            run.cwd.as_bytes(),
            &run.time.to_le_bytes(),
            &run.seed.to_le_bytes(),
            &run.memory.to_le_bytes(),
            &[header.log as u8],
        ],
    )
}

/// A record: its tag, then each of `parts` with its length.
fn record(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let mut record = vec![tag];
    for part in parts {
        record.extend((part.len() as u32).to_le_bytes());
        record.extend(*part);
    }
    record
}

/// Records a run to `out` while `host` serves it, a record per write, so
/// a journal is whole up to the last record even if the run dies.
pub struct Record<H, W: Write> {
    host: H,
    out: W,
    header: Header,
}

impl<H: Host, W: Write> Record<H, W> {
    pub fn new(host: H, mut out: W, header: &Header) -> io::Result<Self> {
        out.write_all(&header_record(header))?;
        Ok(Record::continued(host, out, header))
    }

    /// A journal's recording continued in `out`, which already holds its
    /// header (`header`) and any answers so far (after a replay of them,
    /// `Replay::until`).
    pub fn continued(host: H, out: W, header: &Header) -> Self {
        Record { host, out, header: header.clone() }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Record to `out` from now on (a forked copy's own journal).
    pub fn set_out(&mut self, out: W) {
        self.out = out;
    }

    /// The run ended; returns the host.
    pub fn finish(mut self) -> io::Result<H> {
        self.out.flush()?;
        Ok(self.host)
    }
}

impl<H: Host, W: Write> Host for Record<H, W> {
    fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.out(channel, bytes)
    }

    /// Every answer, a stop's too.
    fn call(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<Reply> {
        let reply = self.host.call(net, request, answer)?;
        let (Reply::Bytes(n) | Reply::Stop(n)) = reply;
        // One write: an answer is in the file whole or not at all.
        let framed = [&(n as u32).to_le_bytes()[..], &answer[..n]].concat();
        self.out.write_all(&framed)?;
        Ok(reply)
    }
}

/// Split a journal into its header and the records after.
pub fn parse(journal: &[u8]) -> Result<(Header, &[u8]), Box<dyn Error>> {
    let mut records = journal;
    if take(&mut records, 1)? != b"H" {
        return Err("not a journal".into());
    }
    let mut field = || field(&mut records);
    let string = |bytes: &[u8]| String::from_utf8(bytes.to_vec());
    let strings = |bytes: &[u8]| {
        let mut strings: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
        strings.pop(); // after the last NUL
        strings.into_iter().map(string).collect::<Result<Vec<_>, _>>()
    };
    let image = string(field()?)?;
    let run = Run {
        cmd: strings(field()?)?,
        env: strings(field()?)?,
        cwd: string(field()?)?,
        time: u64::from_le_bytes(field()?.try_into()?),
        seed: u32::from_le_bytes(field()?.try_into()?),
        memory: u64::from_le_bytes(field()?.try_into()?),
    };
    let log = [Log::Off, Log::On, Log::Trace][field()?[0] as usize];
    Ok((Header { image, run, log }, records))
}

/// How many whole answers a journal's answers (after its header) hold: a
/// position (`Replay::until`), such as after the commands so far of a
/// journal still being written.
pub fn answers(mut records: &[u8]) -> usize {
    let mut n = 0;
    while field(&mut records).is_ok() {
        n += 1;
    }
    n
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

/// The next field of `records`: its length, then its bytes.
fn field<'a>(records: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let n = u32::from_le_bytes(take(records, 4)?.try_into().unwrap());
    take(records, n as usize)
}

/// Replays a journal's records: input comes from them; output goes to
/// `host`, unchecked.
pub struct Replay<'a, H> {
    host: H,
    records: &'a [u8],
    /// The answers left to give before the VM stops (`until`).
    until: Option<usize>,
}

fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

impl<'a, H: Host> Replay<'a, H> {
    pub fn new(host: H, records: &'a [u8]) -> Self {
        Replay { host, records, until: None }
    }

    /// Stop the run after its `position`-th answer (`Ran::Paused`), at
    /// whatever call that was, the journal read up to it: then `rest` is
    /// what is left of it. A position is a count of answers (`answers`).
    pub fn until(self, position: usize) -> Self {
        Replay { until: Some(position), ..self }
    }

    pub fn rest(&self) -> &'a [u8] {
        self.records
    }

    /// The run exited, which it must only once every answer is taken;
    /// returns the host.
    pub fn finish(self) -> io::Result<H> {
        if !self.records.is_empty() {
            return Err(diverged("the program exited early"));
        }
        Ok(self.host)
    }
}

impl<H: Host> Host for Replay<'_, H> {
    fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.out(channel, bytes)
    }

    /// From the journal, whatever the request: the VM's sockets are never
    /// used (the outside world isn't there).
    fn call(&mut self, _: &mut Net, _: &[u8], answer: &mut [u8]) -> io::Result<Reply> {
        if self.records.is_empty() {
            return Err(diverged("the program asked for input past its end"));
        }
        let bytes = field(&mut self.records)?;
        let to = answer.get_mut(..bytes.len()).ok_or_else(|| diverged("a smaller buffer"))?;
        to.copy_from_slice(bytes);
        let left = self.until.as_mut().map(|left| {
            *left -= 1;
            *left
        });
        Ok(if left == Some(0) { Reply::Stop(bytes.len()) } else { Reply::Bytes(bytes.len()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernook_abi::*;
    use kernook_vmm::{Exit, Ran};

    /// Stands in for a VM's host: what comes in from a list, output kept.
    #[derive(Default)]
    struct Fake {
        inputs: Vec<&'static [u8]>,
        output: Vec<u8>,
    }

    impl Host for Fake {
        fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
            if channel != LOG {
                self.output.extend(bytes);
            }
            Ok(())
        }
        fn call(&mut self, _: &mut Net, _: &[u8], answer: &mut [u8]) -> io::Result<Reply> {
            let input = self.inputs.remove(0);
            answer[..input.len()].copy_from_slice(input);
            Ok(Reply::Bytes(input.len()))
        }
    }

    /// A call's request: `op` on `channel`.
    fn request(op: u32, channel: u32) -> [u8; size_of::<Request>()] {
        let mut head = [0; size_of::<Request>()];
        write_head(&mut head, Request { op, channel, arg: 16, flags: 0 });
        head
    }

    /// A guest that echoes, prefixed, each answer it gets (a RECV of
    /// stdin's), until an empty one, or a pause.
    fn guest(host: &mut dyn Host) -> io::Result<Ran> {
        let mut buf = [0u8; 16];
        loop {
            let Reply::Bytes(n) =
                host.call(&mut Net::default(), &request(RECV, STDIN), &mut buf)?
            else {
                return Ok(Ran::Paused);
            };
            if n == 0 {
                return Ok(Ran::Exited(Exit::Code(3)));
            }
            host.out(STDOUT, b"> ")?;
            host.out(STDOUT, &buf[..n])?;
        }
    }

    fn header() -> Header {
        let run = Run {
            cmd: vec!["sh".into()],
            env: vec!["A=b".into()],
            cwd: "/".into(),
            time: 7,
            seed: 3,
            memory: 1 << 30,
        };
        Header { image: "ab".into(), run, log: Log::Trace }
    }

    /// A run of `guest`.
    fn record() -> Vec<u8> {
        let host = Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() };
        let mut journal = Vec::new();
        let mut rec = Record::new(host, &mut journal, &header()).unwrap();
        let Ran::Exited(_) = guest(&mut rec).unwrap() else { panic!("paused") };
        rec.finish().unwrap();
        journal
    }

    fn replay(journal: &[u8]) -> io::Result<Vec<u8>> {
        let (h, records) = parse(journal).unwrap();
        assert_eq!(h, header());
        let mut replay = Replay::new(Fake::default(), records);
        let Ran::Exited(_) = guest(&mut replay)? else { panic!("paused") };
        Ok(replay.finish()?.output)
    }

    /// One call of a replay of `records`, with a buffer of `size`.
    fn ask(replay: &mut Replay<Fake>, size: usize) -> io::Result<Reply> {
        replay.call(&mut Net::default(), &[], &mut vec![0; size])
    }

    /// No arguments, one empty one, and several read back as written.
    #[test]
    fn header_round_trips() {
        for cmd in [vec![], vec![String::new()], vec!["a b".into(), String::new()]] {
            let mut h = header();
            h.run.cmd = cmd;
            let mut journal = Vec::new();
            Record::new(Fake::default(), &mut journal, &h).unwrap();
            assert_eq!(parse(&journal).unwrap().0, h);
        }
    }

    #[test]
    fn replays_the_input() {
        assert_eq!(replay(&record()).unwrap(), b"> x\n> yz\n");
    }

    /// A replay that asks for more than was recorded fails at once.
    #[test]
    fn a_call_past_the_end_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        assert_eq!([0, 1, 2].map(|_| ask(&mut replay, 16).unwrap()), [2, 3, 0].map(Reply::Bytes));
        let err = ask(&mut replay, 16).unwrap_err();
        assert!(err.to_string().ends_with("the program asked for input past its end"), "{err}");
    }

    /// A replay that exits with answers left fails at its exit.
    #[test]
    fn an_early_exit_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        ask(&mut replay, 16).unwrap();
        let Err(err) = replay.finish() else { panic!("an early exit replayed") };
        assert!(err.to_string().ends_with("the program exited early"), "{err}");
    }

    /// A recorded answer that doesn't fit the call's buffer fails.
    #[test]
    fn a_smaller_buffer_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        let err = ask(&mut replay, 1).unwrap_err();
        assert!(err.to_string().ends_with("a smaller buffer"), "{err}");
    }

    /// A replay stops after its n-th answer when asked (a branch there),
    /// the rest of the journal after it; the journal's answers are
    /// positions, as many as are whole.
    #[test]
    fn a_replay_stops_at_a_position() {
        let journal = record();
        let records = parse(&journal).unwrap().1;
        let mut stopped = Replay::new(Fake::default(), records).until(2);
        assert_eq!(guest(&mut stopped).unwrap(), Ran::Paused);
        assert_eq!(stopped.host.output, b"> x\n");
        assert_eq!(stopped.rest(), [0, 0, 0, 0]);
        assert_eq!(answers(records), 3);
        // The last answer's length, cut short.
        assert_eq!(answers(&records[..records.len() - 1]), 2);
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record();
        let err = replay(&journal[..journal.len() - 6]).unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
