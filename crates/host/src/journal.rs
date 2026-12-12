//! Journals: what a run took in, to replay it. A journal is records, each
//! a tag, then its fields, each a length (u32) and the bytes: first `H`,
//! what ran and when, and from where (see `Header`), then a record per
//! answer from outside (`R`: `Host::call`'s, all that comes in, stdin and
//! the network, with the host's time where something came, `time.md`),
//! and in a live environment's a `C` where each wait for a command begins
//! (a step: `Record::mark`, where a replay can stop), with the hash (u64,
//! below) of all sent out so far, which a replay checks there; at the end
//! `E`: the exit (u32: the code, or
//! the abi's `EXIT_PANIC` for a kernel panic) and a hash (u64) of all the
//! run sent out: its output, errors, and those calls' requests. The guest is
//! deterministic, so the same image, command, and inputs give the same
//! output and calls: replay answers from the journal and checks the hash.
//! Output isn't kept: the replay makes it again.

use kernook_vmm::{Exit, Host, Log, Net, Run};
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
    /// Where the run starts: empty, at boot; else the checkpoint (its
    /// file's path) of a restored environment, which the run goes on from.
    pub base: String,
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
            &[run.stdin as u8],
            &run.time.to_le_bytes(),
            &run.memory.to_le_bytes(),
            &[header.log as u8],
            header.base.as_bytes(),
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

/// FNV-1a over what a run sends out, each piece tagged and with its length.
struct Sent(u64);

impl Sent {
    fn new() -> Self {
        Sent(0xcbf2_9ce4_8422_2325)
    }

    fn add(&mut self, tag: u8, bytes: &[u8]) {
        let len = (bytes.len() as u32).to_le_bytes();
        for &b in [tag].iter().chain(&len).chain(bytes) {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
}

/// The exit as the guest gave it: its code, or `EXIT_PANIC`.
fn exit_code(exit: &Exit) -> u32 {
    match exit {
        Exit::Code(c) => *c as u32,
        Exit::KernelPanic => kernook_abi::EXIT_PANIC,
        Exit::Paused => unreachable!("a run ends at an exit, not a pause"),
    }
}

/// Records a run to `out` while `host` serves it, a record per write, so
/// a journal is whole up to the last record even if the run dies.
pub struct Record<H, W: Write> {
    host: H,
    out: W,
    sent: Sent,
    header: Header,
}

impl<H: Host, W: Write> Record<H, W> {
    pub fn new(host: H, mut out: W, header: &Header) -> io::Result<Self> {
        out.write_all(&header_record(header))?;
        Ok(Record { host, out, sent: Sent::new(), header: header.clone() })
    }

    fn record(&mut self, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
        self.out.write_all(&record(tag, parts))
    }

    /// A journal's recording continued in `out`, after a replay of its
    /// first records (`Replay::until`) that sent out `sent`: the header is
    /// already there (`header`), and the hash goes on from where it was.
    pub fn continued(host: H, out: W, header: &Header, sent: u64) -> Self {
        Record { host, out, sent: Sent(sent), header: header.clone() }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// A step: an environment begins to wait for its next command (before
    /// the RECV's request is hashed: the call comes again, `Server::read`).
    pub fn mark(&mut self) -> io::Result<()> {
        self.record(b'C', &[&self.sent.0.to_le_bytes()])
    }

    /// Record to `out` from now on (a forked copy's own journal).
    pub fn set_out(&mut self, out: W) {
        self.out = out;
    }

    /// The run ended with `exit`; returns the host.
    pub fn finish(mut self, exit: &Exit) -> io::Result<H> {
        self.record(b'E', &[&exit_code(exit).to_le_bytes(), &self.sent.0.to_le_bytes()])?;
        self.out.flush()?;
        Ok(self.host)
    }
}

impl<H: Host, W: Write> Host for Record<H, W> {
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.sent.add(b'O', bytes);
        self.host.stdout(bytes)
    }

    fn stderr(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.sent.add(b'R', bytes);
        self.host.stderr(bytes)
    }

    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.host.log(bytes)
    }

    /// Once answered (a call that pauses the VM comes again on resuming).
    fn call(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        let n = self.host.call(net, request, answer)?;
        self.sent.add(b'N', request);
        self.record(b'R', &[&answer[..n]])?;
        Ok(n)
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
        stdin: field()? == [1],
        time: u64::from_le_bytes(field()?.try_into()?),
        memory: u64::from_le_bytes(field()?.try_into()?),
    };
    let log = [Log::Off, Log::On, Log::Trace][field()?[0] as usize];
    let header = Header { image, run, log, base: string(field()?)? };
    Ok((header, records))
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
/// `host`, and all that is sent out must hash as recorded.
pub struct Replay<'a, H> {
    host: H,
    records: &'a [u8],
    sent: Sent,
    /// The steps (`C` records) passed.
    steps: usize,
    /// Pause at this step, instead of going past it (`until`).
    until: Option<usize>,
}

fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

impl<'a, H: Host> Replay<'a, H> {
    pub fn new(host: H, records: &'a [u8]) -> Self {
        Replay { host, records, sent: Sent::new(), steps: 0, until: None }
    }

    /// Pause the run at its `step`-th step (`Exit::Paused`), the journal
    /// read up to and including it, its hash checked: then `rest` is what
    /// is left of it, and `sent` the hash so far.
    pub fn until(self, step: usize) -> Self {
        Replay { until: Some(step), ..self }
    }

    pub fn rest(&self) -> &'a [u8] {
        self.records
    }

    pub fn sent(&self) -> u64 {
        self.sent.0
    }

    /// The next record, which must be a `tag` record (`what` the run did
    /// instead).
    fn next(&mut self, tag: u8, what: &str) -> io::Result<&'a [u8]> {
        if take(&mut self.records, 1)? != [tag] {
            return Err(diverged(what));
        }
        field(&mut self.records)
    }

    /// The run ended with `exit`, which must be the recorded end; returns
    /// the host.
    pub fn finish(mut self, exit: &Exit) -> io::Result<H> {
        let code = self.next(b'E', "the program exited early")?;
        if code != exit_code(exit).to_le_bytes() {
            return Err(diverged("another exit code"));
        }
        if field(&mut self.records)? != self.sent.0.to_le_bytes() {
            return Err(diverged("other output or network requests"));
        }
        Ok(self.host)
    }
}

impl<H: Host> Host for Replay<'_, H> {
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.sent.add(b'O', bytes);
        self.host.stdout(bytes)
    }

    fn stderr(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.sent.add(b'R', bytes);
        self.host.stderr(bytes)
    }

    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.host.log(bytes)
    }

    /// From the journal: the VM's sockets are never used (the outside
    /// world isn't there). A step's mark comes before the RECV of its
    /// command, and so does its check, before the request is hashed, as
    /// `Record::mark` hashed it.
    fn call(&mut self, _: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        while self.records.first() == Some(&b'C') {
            take(&mut self.records, 1)?;
            if field(&mut self.records)? != self.sent.0.to_le_bytes() {
                return Err(diverged(&format!("step {}'s output differs", self.steps)));
            }
            self.steps += 1;
            if self.until == Some(self.steps) {
                return Err(io::ErrorKind::Interrupted.into()); // pause here
            }
        }
        let bytes = self.next(b'R', "the program asked for input past its end")?;
        self.sent.add(b'N', request);
        let to = answer.get_mut(..bytes.len()).ok_or_else(|| diverged("a smaller buffer"))?;
        to.copy_from_slice(bytes);
        Ok(bytes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for a VM's host: what comes in from a list, output kept.
    #[derive(Default)]
    struct Fake {
        inputs: Vec<&'static [u8]>,
        output: Vec<u8>,
    }

    impl Host for Fake {
        fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.output.extend(bytes);
            Ok(())
        }
        fn log(&mut self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn call(&mut self, _: &mut Net, _: &[u8], answer: &mut [u8]) -> io::Result<usize> {
            let input = self.inputs.remove(0);
            answer[..input.len()].copy_from_slice(input);
            Ok(input.len())
        }
    }

    /// Marks a step before each call, as a live environment's server does
    /// before each wait for a command.
    struct Stepped<'a, W: Write>(&'a mut Record<Fake, W>);

    impl<W: Write> Host for Stepped<'_, W> {
        fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.0.stdout(bytes)
        }
        fn log(&mut self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn call(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
            self.0.mark()?;
            self.0.call(net, request, answer)
        }
    }

    /// A guest that echoes, prefixed, each answer it gets, and asks with
    /// it, reversed, until an empty one; `say` changes what it prints, as
    /// a guest that diverged would.
    fn guest(host: &mut dyn Host, say: &[u8]) -> io::Result<Exit> {
        let mut buf = [0u8; 16];
        let mut request = Vec::new();
        loop {
            let n = host.call(&mut Net::default(), &request, &mut buf)?;
            if n == 0 {
                return Ok(Exit::Code(3));
            }
            host.stdout(say)?;
            host.stdout(&buf[..n])?;
            request = buf[..n].iter().rev().copied().collect();
        }
    }

    fn header() -> Header {
        let run = Run {
            cmd: vec!["sh".into()],
            env: vec!["A=b".into()],
            cwd: "/".into(),
            stdin: true,
            time: 7,
            memory: 1 << 30,
        };
        Header { image: "ab".into(), run, log: Log::Trace, base: String::new() }
    }

    fn record() -> Vec<u8> {
        let host = Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() };
        let mut journal = Vec::new();
        let mut rec = Record::new(host, &mut journal, &header()).unwrap();
        let exit = guest(&mut rec, b"> ").unwrap();
        rec.finish(&exit).unwrap();
        journal
    }

    fn replay(journal: &[u8], say: &[u8]) -> io::Result<Vec<u8>> {
        let (h, records) = parse(journal).unwrap();
        assert_eq!(h, header());
        let mut replay = Replay::new(Fake::default(), records);
        let exit = guest(&mut replay, say)?;
        Ok(replay.finish(&exit)?.output)
    }

    /// No arguments, one empty one, and several read back as written, as
    /// does a base.
    #[test]
    fn header_round_trips() {
        for cmd in [vec![], vec![String::new()], vec!["a b".into(), String::new()]] {
            let mut h = header();
            h.base = format!("/c/{}", cmd.len());
            h.run.cmd = cmd;
            let mut journal = Vec::new();
            Record::new(Fake::default(), &mut journal, &h).unwrap();
            assert_eq!(parse(&journal).unwrap().0, h);
        }
    }

    #[test]
    fn replays_the_input() {
        assert_eq!(replay(&record(), b"> ").unwrap(), b"> x\n> yz\n");
    }

    #[test]
    fn other_output_is_caught() {
        let err = replay(&record(), b"< ").unwrap_err();
        assert!(err.to_string().ends_with("other output or network requests"), "{err}");
    }

    /// A kernel panic replays as one, not as an exit code.
    #[test]
    fn a_panic_replays_as_one() {
        let mut journal = Vec::new();
        let record = Record::new(Fake::default(), &mut journal, &header()).unwrap();
        record.finish(&Exit::KernelPanic).unwrap();
        let records = parse(&journal).unwrap().1;
        assert!(Replay::new(Fake::default(), records).finish(&Exit::KernelPanic).is_ok());
        let Err(err) = Replay::new(Fake::default(), records).finish(&Exit::Code(0)) else {
            panic!("a panic replayed as an exit code");
        };
        assert!(err.to_string().ends_with("another exit code"), "{err}");
    }

    /// Each step's mark holds the hash so far, which a replay checks as it
    /// passes it: an answer changed in the journal before step 2 fails the
    /// replay there, and a pause at it too (a branch at 2), where the
    /// journal as recorded replays through every step.
    #[test]
    fn a_step_that_differs_is_caught_there() {
        let host = Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() };
        let mut journal = Vec::new();
        let mut rec = Record::new(host, &mut journal, &header()).unwrap();
        let exit = guest(&mut Stepped(&mut rec), b"> ").unwrap();
        rec.finish(&exit).unwrap();
        assert_eq!(replay(&journal, b"> ").unwrap(), b"> x\n> yz\n");
        let at = journal.windows(3).position(|w| w == b"yz\n").unwrap();
        journal[at + 1] = b'y';
        let err = replay(&journal, b"> ").unwrap_err();
        assert!(err.to_string().ends_with("step 2's output differs"), "{err}");
        let records = parse(&journal).unwrap().1;
        let mut paused = Replay::new(Fake::default(), records).until(3);
        let err = guest(&mut paused, b"> ").unwrap_err();
        assert!(err.to_string().ends_with("step 2's output differs"), "{err}");
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record();
        let err = replay(&journal[..journal.len() - 6], b"> ").unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
