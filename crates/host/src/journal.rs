//! Journals: what a run took in, to replay it. A journal is records, each
//! a tag, then its fields, each a length (u32) and the bytes: first `H`,
//! what ran and when (see `Header`), then a record per read of
//! stdin (`I`, then `T`: when it came) and per network answer (`N`), and
//! in a live environment's a `C`, with no fields, where each wait for a
//! command begins (a step: `Record::mark`, where a replay can stop); at
//! the end come `E`, the exit (u16: the code, or `PANICKED` for a
//! kernel panic), and a hash (u64) of all the run sent out: its output,
//! errors, and network requests. The guest is deterministic, so the same image,
//! command, and inputs give the same output and requests: replay answers
//! from the journal and checks the hash. Output isn't kept: the replay
//! makes it again.

use kernook_vmm::{Exit, Host, Net, Run};
use std::error::Error;
use std::io::{self, Write};

/// What a journal ran: enough, with the image, to run it again.
#[derive(Debug, PartialEq)]
pub struct Header {
    /// The image: its manifest digest (hex), as `nook run` records it, or a
    /// reference.
    pub image: String,
    pub run: Run,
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

/// A kernel panic's exit, past any program's code: the journal's own,
/// which the abi's (`EXIT_PANIC`) may change without changing it.
const PANICKED: u16 = 256;

pub fn exit_code(exit: &Exit) -> u16 {
    match exit {
        Exit::Code(c) => *c as u16,
        Exit::KernelPanic => PANICKED,
        Exit::Paused => unreachable!("a run ends at an exit, not a pause"),
    }
}

/// Records a run to `out` while `host` serves it, a record per write, so
/// a journal is whole up to the last record even if the run dies.
pub struct Record<H, W: Write> {
    host: H,
    out: W,
    sent: Sent,
}

impl<H: Host, W: Write> Record<H, W> {
    pub fn new(host: H, out: W, header: &Header) -> io::Result<Self> {
        let mut record = Record { host, out, sent: Sent::new() };
        // Each string ends in a NUL, which no argument or variable can hold.
        let strings =
            |v: &[String]| v.iter().flat_map(|s| s.bytes().chain([0])).collect::<Vec<_>>();
        let run = &header.run;
        record.record(
            b'H',
            &[
                header.image.as_bytes(),
                &strings(&run.cmd),
                &strings(&run.env),
                run.cwd.as_bytes(),
                &[run.stdin as u8],
                &run.time.to_le_bytes(),
                &run.memory.to_le_bytes(),
            ],
        )?;
        Ok(record)
    }

    /// A record: its tag, then each of `parts` with its length.
    fn record(&mut self, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
        let mut record = vec![tag];
        for part in parts {
            record.extend((part.len() as u32).to_le_bytes());
            record.extend(*part);
        }
        self.out.write_all(&record)
    }

    /// A journal's recording continued in `out`, after a replay of its
    /// first records (`Replay::until`) that sent out `sent`: the header is
    /// already there, and the hash goes on from where it was.
    pub fn continued(host: H, out: W, sent: u64) -> Self {
        Record { host, out, sent: Sent(sent) }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// A step: an environment begins to wait for its next command.
    pub fn mark(&mut self) -> io::Result<()> {
        self.out.write_all(b"C")
    }

    /// Record to `out` from now on (a forked copy's own journal).
    pub fn set_out(&mut self, out: W) {
        self.out = out;
    }

    /// The run ended with `exit`; returns the host.
    pub fn finish(mut self, exit: &Exit) -> io::Result<H> {
        self.out.write_all(b"E")?;
        self.out.write_all(&exit_code(exit).to_le_bytes())?;
        self.out.write_all(&self.sent.0.to_le_bytes())?;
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

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.host.read(buf)?;
        self.record(b'I', &[&buf[..n]])?;
        Ok(n)
    }

    fn now(&mut self) -> io::Result<u64> {
        let t = self.host.now()?;
        self.record(b'T', &[&t.to_le_bytes()])?;
        Ok(t)
    }

    fn net(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        self.sent.add(b'N', request);
        let n = self.host.net(net, request, answer)?;
        self.record(b'N', &[&answer[..n]])?;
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
    let header = Header { image, run };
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
    /// read up to and including it: then `rest` is what is left of it, and
    /// `sent` the hash so far.
    pub fn until(self, step: usize) -> Self {
        Replay { until: Some(step), ..self }
    }

    pub fn rest(&self) -> &'a [u8] {
        self.records
    }

    pub fn sent(&self) -> u64 {
        self.sent.0
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        take(&mut self.records, n)
    }

    /// The next record, which must be a `tag` record (`what` the run did
    /// instead).
    fn next(&mut self, tag: u8, what: &str) -> io::Result<&'a [u8]> {
        if self.take(1)? != [tag] {
            return Err(diverged(what));
        }
        field(&mut self.records)
    }

    /// Recorded bytes for a guest's buffer.
    fn answer(bytes: &[u8], buf: &mut [u8]) -> io::Result<usize> {
        let to = buf.get_mut(..bytes.len()).ok_or_else(|| diverged("a smaller buffer"))?;
        to.copy_from_slice(bytes);
        Ok(bytes.len())
    }

    /// The run ended with `exit`, which must be the recorded end; returns
    /// the host.
    pub fn finish(mut self, exit: &Exit) -> io::Result<H> {
        if self.take(1)? != b"E" {
            return Err(diverged("the program exited early"));
        }
        let code = u16::from_le_bytes(self.take(2)?.try_into().unwrap());
        if code != exit_code(exit) {
            return Err(diverged("another exit code"));
        }
        if u64::from_le_bytes(self.take(8)?.try_into().unwrap()) != self.sent.0 {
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

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.records.first() == Some(&b'C') {
            self.take(1)?;
            self.steps += 1;
            if self.until == Some(self.steps) {
                return Err(io::ErrorKind::Interrupted.into()); // pause here
            }
        }
        let bytes = self.next(b'I', "the program read input")?;
        Self::answer(bytes, buf)
    }

    fn now(&mut self) -> io::Result<u64> {
        let t = self.next(b'T', "the program read input")?;
        Ok(u64::from_le_bytes(t.try_into().unwrap()))
    }

    /// From the journal: the VM's sockets are never used.
    fn net(&mut self, _: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        self.sent.add(b'N', request);
        let bytes = self.next(b'N', "the program used the network")?;
        Self::answer(bytes, answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for a VM's host: input from a list, output kept.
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
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let input = self.inputs.remove(0);
            buf[..input.len()].copy_from_slice(input);
            Ok(input.len())
        }
        /// Answers with the request reversed.
        fn net(&mut self, _: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
            for (a, r) in answer.iter_mut().zip(request.iter().rev()) {
                *a = *r;
            }
            Ok(request.len())
        }
    }

    /// A guest that echoes each line it reads, prefixed, and what the
    /// network answers to it, until EOF; `say` changes what it prints, as a
    /// guest that diverged would.
    fn guest(host: &mut dyn Host, say: &[u8]) -> io::Result<Exit> {
        let mut buf = [0u8; 16];
        let mut answer = [0u8; 16];
        loop {
            let n = host.read(&mut buf)?;
            if n == 0 {
                return Ok(Exit::Code(3));
            }
            host.stdout(say)?;
            host.stdout(&buf[..n])?;
            let m = host.net(&mut Net::default(), &buf[..n], &mut answer)?;
            host.stdout(&answer[..m])?;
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
        Header { image: "ab".into(), run }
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
        assert_eq!(replay(&record(), b"> ").unwrap(), b"> x\n\nx> yz\n\nzy");
    }

    #[test]
    fn other_output_is_caught() {
        let err = replay(&record(), b"< ").unwrap_err();
        assert!(err.to_string().ends_with("other output or network requests"), "{err}");
    }

    /// A panic's exit is 256 in every journal, those written before too.
    #[test]
    fn a_panic_is_256() {
        let mut journal = Vec::new();
        Record::new(Fake::default(), &mut journal, &header())
            .unwrap()
            .finish(&Exit::KernelPanic)
            .unwrap();
        assert_eq!(journal[journal.len() - 10..][..2], 256u16.to_le_bytes());
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record();
        let err = replay(&journal[..journal.len() - 6], b"> ").unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
