//! Journals: what a run took in, to replay it. A journal is records, each
//! a tag, then its fields, each a length (u32) and the bytes: first `H`,
//! what ran and when, and from where (see `Header`), then a record per
//! answer from outside (`R`: `Host::call`'s, all that comes in, stdin and
//! the network, with the host's time where something came, `time.md`),
//! and in a live environment's a `C`, with no fields, where each wait for
//! a command begins (a step, `Host::waits`, where a replay can stop); at
//! the end `E`: the exit (u32: the code, or the abi's `EXIT_PANIC` for a
//! kernel panic). The guest is deterministic, so the same image, command,
//! and inputs give the same output and calls: replay answers from the
//! journal, and checks only that the run asks for as many answers as were
//! recorded and exits as it did. Neither output nor requests are kept.

use kernook_abi::{Answer, RECV, Request, STDIN, read_head};
use kernook_vmm::{Exit, Host, Log, Net, Reply, Run};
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

/// The exit as the guest gave it: its code, or `EXIT_PANIC`.
fn exit_code(exit: &Exit) -> u32 {
    match exit {
        Exit::Code(c) => *c as u32,
        Exit::KernelPanic => kernook_abi::EXIT_PANIC,
    }
}

/// Records a run to `out` while `host` serves it, a record per write, so
/// a journal is whole up to the last record even if the run dies.
pub struct Record<H, W: Write> {
    host: H,
    out: W,
    header: Header,
    /// This wait for a command is marked (its RECV comes again after a
    /// pause there, and after each that found none yet).
    marked: bool,
}

impl<H: Host, W: Write> Record<H, W> {
    pub fn new(host: H, mut out: W, header: &Header) -> io::Result<Self> {
        out.write_all(&header_record(header))?;
        Ok(Record { host, out, header: header.clone(), marked: false })
    }

    fn record(&mut self, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
        self.out.write_all(&record(tag, parts))
    }

    /// A journal's recording continued in `out`, after a replay of its
    /// first records (`Replay::until`), paused in the wait it marked: the
    /// header is already there (`header`).
    pub fn continued(host: H, out: W, header: &Header) -> Self {
        Record { host, out, header: header.clone(), marked: true }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// A step: an environment begins to wait for its next command (before
    /// the RECV is answered).
    pub fn mark(&mut self) -> io::Result<()> {
        self.record(b'C', &[])
    }

    /// Record to `out` from now on (a forked copy's own journal).
    pub fn set_out(&mut self, out: W) {
        self.out = out;
    }

    /// The run ended with `exit`; returns the host.
    pub fn finish(mut self, exit: &Exit) -> io::Result<H> {
        self.record(b'E', &[&exit_code(exit).to_le_bytes()])?;
        self.out.flush()?;
        Ok(self.host)
    }
}

impl<H: Host, W: Write> Host for Record<H, W> {
    fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.out(channel, bytes)
    }

    /// Once answered (a call that pauses the VM comes again on resuming),
    /// a step marked first where the host begins to wait for a command:
    /// once, though the wait goes on over RECVs that find none yet and
    /// the WAITs between them, until a RECV takes something.
    fn call(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<Reply> {
        let Request { op, channel, .. } = read_head(request);
        let stdin = (op, channel) == (RECV, STDIN);
        if stdin && self.host.waits() && !self.marked {
            self.mark()?;
            self.marked = true;
        }
        let Reply::Bytes(n) = self.host.call(net, request, answer)? else {
            return Ok(Reply::Pause);
        };
        if stdin && read_head::<Answer>(answer).result >= 0 {
            self.marked = false;
        }
        self.record(b'R', &[&answer[..n]])?;
        Ok(Reply::Bytes(n))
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
        memory: u64::from_le_bytes(field()?.try_into()?),
    };
    let log = [Log::Off, Log::On, Log::Trace][field()?[0] as usize];
    Ok((Header { image, run, log }, records))
}

/// Whether a journal's records (after its header) end with its end, `E`:
/// a run killed has none, and may have its last record cut short.
pub fn complete(mut records: &[u8]) -> bool {
    while let Ok(tag) = take(&mut records, 1) {
        match tag {
            b"E" => return true,
            b"R" if field(&mut records).is_err() => return false,
            _ => {} // a `C`, or an `R` read
        }
    }
    false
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
    /// The steps (`C` records) to pass before pausing (`until`).
    until: Option<usize>,
}

fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

impl<'a, H: Host> Replay<'a, H> {
    pub fn new(host: H, records: &'a [u8]) -> Self {
        Replay { host, records, until: None }
    }

    /// Pause the run at its `step`-th step (`Ran::Paused`), the journal
    /// read up to and including it: then `rest` is what is left of it.
    pub fn until(self, step: usize) -> Self {
        Replay { until: Some(step), ..self }
    }

    pub fn rest(&self) -> &'a [u8] {
        self.records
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
        Ok(self.host)
    }
}

impl<H: Host> Host for Replay<'_, H> {
    fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.out(channel, bytes)
    }

    /// From the journal, whatever the request: the VM's sockets are never
    /// used (the outside world isn't there). A step's mark comes before
    /// the RECV of its command, the one call a run pauses at.
    fn call(&mut self, _: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<Reply> {
        while self.records.first() == Some(&b'C') {
            self.records = &self.records[1..];
            if let Some(left) = &mut self.until {
                *left -= 1;
                if *left == 0 {
                    let Request { op, channel, .. } = read_head(request);
                    if (op, channel) != (RECV, STDIN) {
                        return Err(diverged("another call at a step"));
                    }
                    return Ok(Reply::Pause);
                }
            }
        }
        let bytes = self.next(b'R', "the program asked for input past its end")?;
        let to = answer.get_mut(..bytes.len()).ok_or_else(|| diverged("a smaller buffer"))?;
        to.copy_from_slice(bytes);
        Ok(Reply::Bytes(bytes.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernook_abi::{LOG, STDOUT, WAIT, write_head};
    use kernook_vmm::Ran;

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

    /// Marks a step before each call, as `Record::call` does where a live
    /// environment's server waits for a command.
    struct Stepped<'a, W: Write>(&'a mut Record<Fake, W>);

    impl<W: Write> Host for Stepped<'_, W> {
        fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
            self.0.out(channel, bytes)
        }
        fn call(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<Reply> {
            self.0.mark()?;
            self.0.call(net, request, answer)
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
            memory: 1 << 30,
        };
        Header { image: "ab".into(), run, log: Log::Trace }
    }

    /// A run of `guest`, a step marked before each call if `stepped`.
    fn record(stepped: bool) -> Vec<u8> {
        let host = Fake { inputs: vec![b"x\n", b"yz\n", b""], ..Fake::default() };
        let mut journal = Vec::new();
        let mut rec = Record::new(host, &mut journal, &header()).unwrap();
        let exit = if stepped { guest(&mut Stepped(&mut rec)) } else { guest(&mut rec) };
        let Ran::Exited(exit) = exit.unwrap() else { panic!("paused") };
        rec.finish(&exit).unwrap();
        journal
    }

    fn replay(journal: &[u8]) -> io::Result<Vec<u8>> {
        let (h, records) = parse(journal).unwrap();
        assert_eq!(h, header());
        let mut replay = Replay::new(Fake::default(), records);
        let Ran::Exited(exit) = guest(&mut replay)? else { panic!("paused") };
        Ok(replay.finish(&exit)?.output)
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
        assert_eq!(replay(&record(false)).unwrap(), b"> x\n> yz\n");
    }

    /// A replay that asks for more than was recorded fails at once.
    #[test]
    fn a_call_past_the_end_is_caught() {
        let journal = record(false);
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        assert_eq!([0, 1, 2].map(|_| ask(&mut replay, 16).unwrap()), [2, 3, 0].map(Reply::Bytes));
        let err = ask(&mut replay, 16).unwrap_err();
        assert!(err.to_string().ends_with("the program asked for input past its end"), "{err}");
    }

    /// A replay that exits with answers left fails at its exit.
    #[test]
    fn an_early_exit_is_caught() {
        let journal = record(false);
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        ask(&mut replay, 16).unwrap();
        let Err(err) = replay.finish(&Exit::Code(3)) else { panic!("an early exit replayed") };
        assert!(err.to_string().ends_with("the program exited early"), "{err}");
    }

    /// A recorded answer that doesn't fit the call's buffer fails.
    #[test]
    fn a_smaller_buffer_is_caught() {
        let journal = record(false);
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        let err = ask(&mut replay, 1).unwrap_err();
        assert!(err.to_string().ends_with("a smaller buffer"), "{err}");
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

    /// A journal with steps replays through them, and pauses at one when
    /// asked (a branch there): its second mark read, the second command's
    /// answer next.
    #[test]
    fn a_replay_pauses_at_a_step() {
        let journal = record(true);
        assert_eq!(replay(&journal).unwrap(), b"> x\n> yz\n");
        let records = parse(&journal).unwrap().1;
        let mut paused = Replay::new(Fake::default(), records).until(2);
        assert_eq!(guest(&mut paused).unwrap(), Ran::Paused);
        assert_eq!(paused.host.output, b"> x\n");
        assert_eq!(paused.rest()[..5], [b'R', 3, 0, 0, 0]);
    }

    /// A live environment's host between commands: each call answered
    /// with its result alone, a RECV of stdin's from `results`.
    struct Waiting(Vec<i64>);

    impl Host for Waiting {
        fn out(&mut self, _: u32, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn call(&mut self, _: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<Reply> {
            let Request { op, channel, .. } = read_head(request);
            let result = if (op, channel) == (RECV, STDIN) { self.0.remove(0) } else { 0 };
            write_head(answer, Answer { result, time: 0 });
            Ok(Reply::Bytes(size_of::<Answer>()))
        }
        fn waits(&self) -> bool {
            true
        }
    }

    /// A wait for a command is one step, marked before its first RECV,
    /// though RECVs find none yet (-EAGAIN) and WAITs come between: the
    /// next is marked once a RECV took something.
    #[test]
    fn a_wait_for_a_command_is_one_step() {
        let mut journal = Vec::new();
        let host = Waiting(vec![-11, -11, 2, -11, 0]);
        let mut rec = Record::new(host, &mut journal, &header()).unwrap();
        for op in [RECV, WAIT, RECV, WAIT, RECV, RECV, RECV] {
            let channel = if op == RECV { STDIN } else { 0 };
            rec.call(&mut Net::default(), &request(op, channel), &mut [0; 64]).unwrap();
        }
        rec.finish(&Exit::Code(0)).unwrap();
        let mut records = parse(&journal).unwrap().1;
        let mut tags = Vec::new();
        while let Ok(&[tag]) = take(&mut records, 1) {
            if tag != b'C' {
                field(&mut records).unwrap();
            }
            tags.push(tag);
        }
        assert_eq!(tags, b"CRRRRRCRRE");
    }

    /// A replay that diverged into another call at the step it pauses at
    /// fails there, not pauses at that call.
    #[test]
    fn a_pause_at_another_call_is_caught() {
        let journal = record(true);
        let records = parse(&journal).unwrap().1;
        let mut paused = Replay::new(Fake::default(), records).until(1);
        let err = paused.call(&mut Net::default(), &request(WAIT, 0), &mut [0; 16]).unwrap_err();
        assert!(err.to_string().ends_with("another call at a step"), "{err}");
    }

    /// A journal killed before its end, or while it wrote its last
    /// record, is not complete.
    #[test]
    fn a_journal_is_complete_at_its_end() {
        let journal = record(true);
        assert!(complete(parse(&journal).unwrap().1));
        // The end's 9 bytes, then 3 of the last record's 5.
        for cut in [9, 12] {
            assert!(!complete(parse(&journal[..journal.len() - cut]).unwrap().1));
        }
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record(false);
        let err = replay(&journal[..journal.len() - 6]).unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
