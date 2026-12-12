//! Journals: what a run took in, to replay it. A journal is the abi's
//! messages to the guest in order, and nothing from it: first a header, a
//! length (u32) and the bytes: the image's name, NUL-ended, then the boot
//! block the guest is handed first (abi's bytes: what ran, when, with
//! which seed; `header_record`); then each answer from outside
//! (`Host::call`'s, all that comes in, stdin and the network, with the
//! host's time where something came, `time.md`), as written into the
//! hypercall buffer, a length (u32) and those bytes. The guest is
//! deterministic, so the same image, command, seed, and inputs give the
//! same output and calls: replay answers from the journal, and checks only that
//! the run asks for exactly the answers recorded, then exits by itself.
//! Neither output, requests, nor the exit are kept: a replay's exit is
//! its own result.

use crate::answer::Source;
use kernook_abi::*;
use kernook_vmm::{Call, Host, Reply, Run};
use std::error::Error;
use std::io::{self, Write};

/// What a journal ran: enough, with the image, to run it again.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// The image: its manifest digest (hex), as `nook run` records it, or a
    /// reference.
    pub image: String,
    pub run: Run,
}

/// `header` as a journal's first record, framed by its length (u32): the
/// image, NUL-ended, then the boot block the run hands its guest first
/// (abi's bytes, `Run::boot_block`), but for two fields that aren't the
/// run's: the metadata's place (the image names it) and the log level (a
/// replay logs as it asks), each 0.
pub fn header_record(header: &Header) -> Vec<u8> {
    framed(&[header.image.as_bytes(), &[0], &header.run.boot_block(0, false)].concat())
}

/// `bytes` framed as a journal's records and a checkpoint's parts are:
/// their length (u32), then them (read back by `field`).
pub fn framed(bytes: &[u8]) -> Vec<u8> {
    [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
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
    fn call(&mut self, call: Call, answer: &mut [u8]) -> io::Result<Reply> {
        let reply = self.host.call(call, answer)?;
        let (Reply::Bytes(n) | Reply::Stop(n)) = reply;
        // One write: an answer is in the file whole or not at all.
        self.out.write_all(&framed(&answer[..n]))?;
        Ok(reply)
    }
}

/// Split a journal into its header and the answers after.
pub fn parse(journal: &[u8]) -> Result<(Header, &[u8]), Box<dyn Error>> {
    let mut answers = journal;
    Ok((header(field(&mut answers)?)?, answers))
}

/// A header record's bytes (past its length) back into its `Header`, its
/// boot block by abi's `read_boot`.
pub fn header(bytes: &[u8]) -> Result<Header, Box<dyn Error>> {
    let nul = bytes.iter().position(|&b| b == 0).ok_or("not a journal")?;
    let (boot, strings) = read_boot(&bytes[nul + 1..]);
    let mut strings = strings.map(|s| String::from_utf8(s.to_vec()));
    let mut take = |n| strings.by_ref().take(n as usize).collect::<Result<Vec<_>, _>>();
    let run = Run {
        cmd: take(boot.argc)?,
        env: take(boot.envc)?,
        cwd: take(1)?.concat(),
        time: boot.boot_time_ns,
        seed: boot.seed,
        memory: boot.ram,
    };
    Ok(Header { image: String::from_utf8(bytes[..nul].to_vec())?, run })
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

/// A journal as a person reads it (`nook journal`), with no VM: its
/// header, its totals, then a line per thing to recognize, each at its
/// position (the answers before it, as `--at` counts): stdin's inputs, a
/// stdin with none yet (where a stop or a wait was), stdin's end, a DIAL's
/// result, and each run of reads on one dialed channel as one line (its
/// bytes counting peeks and a datagram's sender too); WAITs and other
/// empty answers left out. `verbose`: every answer instead. Only positions in
/// `from..to`.
pub fn show(
    journal: &[u8],
    verbose: bool,
    from: usize,
    to: usize,
) -> Result<String, Box<dyn Error>> {
    let (header, mut records) = parse(journal)?;
    let mut answers = Vec::new();
    while let Ok(bytes) = field(&mut records) {
        answers.push((read_head::<Answer>(bytes), &bytes[ANSWER_HEAD..]));
    }
    let times: Vec<u64> = answers.iter().map(|(a, _)| a.time).filter(|&t| t > 0).collect();
    let first = times.first().copied().unwrap_or(0);
    let secs = |t: u64| (t.saturating_sub(first)) as f64 / 1e9;
    let run = &header.run;
    let mut out = format!(
        "image   {}\ncommand {:?}\ndir     {}\nmemory  {} MiB\nboot    {} s since 1970\nseed    {}\n",
        header.image,
        run.cmd,
        run.cwd,
        run.memory >> 20,
        run.time / 1_000_000_000,
        run.seed
    );
    let bytes: usize = answers.iter().map(|(_, data)| data.len()).sum();
    let span = secs(times.last().copied().unwrap_or(0));
    out += &format!("answers {}, {bytes} bytes in, over {span:.3} s\n", answers.len());
    // A run of reads: its position, channel, count, bytes, and first and last time.
    let mut reads: Option<(usize, u32, usize, usize, u64, u64)> = None;
    let flush = |reads: &mut Option<_>, out: &mut String| {
        if let Some((at, channel, n, bytes, t0, t1)) = reads.take() {
            let span = secs(t1) - secs(t0);
            *out += &format!("{at:>8}  RECV on {channel}: {n} reads, {bytes} bytes, {span:.3} s\n");
        }
    };
    for (at, (answer, data)) in answers.iter().enumerate().filter(|(at, _)| (from..to).contains(at))
    {
        let Answer { op, channel, result, time } = *answer;
        if verbose {
            let t = if time > 0 { format!("{:.3}", secs(time)) } else { "-".into() };
            let call = call(op, channel);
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
    records: &'a [u8],
    /// The answers given so far: the position.
    at: usize,
    /// The answers left to give before the VM stops (`until`).
    until: Option<usize>,
}

/// A call as a person reads it: its op's name, and its channel.
pub fn call(op: u32, channel: u32) -> String {
    format!("{} on {channel}", OP_NAMES.get(op as usize).unwrap_or(&"?"))
}

fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

impl<'a, H: Source> Replay<'a, H> {
    pub fn new(host: H, records: &'a [u8]) -> Self {
        Replay { host, records, at: 0, until: None }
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

impl<H: Source> Host for Replay<'_, H> {
    fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.host.out(channel, bytes)
    }

    /// From the journal, if it answers this call (its op and channel, in
    /// the answer's head as the request left them): the VM's sockets are
    /// never used (the outside world isn't there).
    fn call(&mut self, _: Call, answer: &mut [u8]) -> io::Result<Reply> {
        if self.records.is_empty() {
            return Err(diverged("the program asked for input past its end"));
        }
        let bytes = field(&mut self.records)?;
        let (asked, got): (Answer, Answer) = (read_head(answer), read_head(bytes));
        if (asked.op, asked.channel) != (got.op, got.channel) {
            let (at, asked, got) =
                (self.at, call(asked.op, asked.channel), call(got.op, got.channel));
            return Err(diverged(&format!(
                "position {at}: the run asked {asked}, the recording answered {got}"
            )));
        }
        self.at += 1;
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
    use crate::answer::Live;
    use kernook_vmm::{Exit, Ran};

    /// Stands in for a VM's host: stdin from a list, output kept.
    #[derive(Default)]
    struct Fake {
        inputs: Vec<&'static [u8]>,
        output: Vec<u8>,
    }

    impl Source for Fake {
        fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
            if channel != LOG {
                self.output.extend(bytes);
            }
            Ok(())
        }
        fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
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

    /// A guest that echoes, prefixed, each answer it gets (a RECV of
    /// stdin's), until an empty one, or a pause.
    fn guest(host: &mut dyn Host) -> io::Result<Ran> {
        let mut buf = [0u8; 64];
        loop {
            // The request in the buffer the answer goes to, as the VMM has it.
            buf[..REQUEST_HEAD].copy_from_slice(&request(RECV, STDIN));
            let Reply::Bytes(n) = host.call(Call::Stdin(16), &mut buf)? else {
                return Ok(Ran::Paused);
            };
            if n == ANSWER_HEAD {
                return Ok(Ran::Exited(Exit::Code(3)));
            }
            host.out(STDOUT, b"> ")?;
            host.out(STDOUT, &buf[ANSWER_HEAD..n])?;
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
        let (h, records) = parse(journal).unwrap();
        assert_eq!(h, header());
        let mut replay = Replay::new(Fake::default(), records);
        let Ran::Exited(_) = guest(&mut replay)? else { panic!("paused") };
        Ok(replay.finish()?.output)
    }

    /// One call of a replay of `records`, with a buffer of `size`.
    fn ask(replay: &mut Replay<Fake>, size: usize) -> io::Result<Reply> {
        let mut buf = vec![0; size];
        buf[..REQUEST_HEAD].copy_from_slice(&request(RECV, STDIN));
        replay.call(Call::Stdin(16), &mut buf)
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

    #[test]
    fn replays_the_input() {
        assert_eq!(replay(&record()).unwrap(), b"> x\n> yz\n");
    }

    /// A replay that asks for more than was recorded fails at once.
    #[test]
    fn a_call_past_the_end_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        let answered = [2, 3, 0].map(|n| Reply::Bytes(ANSWER_HEAD + n));
        assert_eq!([0, 1, 2].map(|_| ask(&mut replay, 64).unwrap()), answered);
        let err = ask(&mut replay, 64).unwrap_err();
        assert!(err.to_string().ends_with("the program asked for input past its end"), "{err}");
    }

    /// A replay that exits with answers left fails at its exit.
    #[test]
    fn an_early_exit_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        ask(&mut replay, 64).unwrap();
        let Err(err) = replay.finish() else { panic!("an early exit replayed") };
        assert!(err.to_string().ends_with("the program exited early"), "{err}");
    }

    /// A recorded answer that doesn't fit the call's buffer fails.
    #[test]
    fn a_smaller_buffer_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        let err = ask(&mut replay, ANSWER_HEAD).unwrap_err();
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
        assert_eq!(answers(stopped.rest()), 1);
        assert_eq!(answers(records), 3);
        // The last answer's length, cut short.
        assert_eq!(answers(&records[..records.len() - 1]), 2);
    }

    /// A replay whose run makes another call than the recording answered
    /// fails there, naming both.
    #[test]
    fn another_call_is_caught() {
        let journal = record();
        let mut replay = Replay::new(Fake::default(), parse(&journal).unwrap().1);
        ask(&mut replay, 64).unwrap();
        let mut buf = [0; 64];
        buf[..REQUEST_HEAD].copy_from_slice(&request(WAIT, 5));
        let err = replay.call(Call::Wait { timeout: 0, listed: &[] }, &mut buf).unwrap_err();
        let want = "position 1: the run asked WAIT on 5, the recording answered RECV on 0";
        assert!(err.to_string().ends_with(want), "{err}");
    }

    /// What `nook journal` shows of a journal: the header, the totals,
    /// and its lines (WAITs left out, two reads on one channel one line);
    /// with -v, each answer, here from position 2 to 4.
    #[test]
    fn a_journal_shows() {
        let answer = |op, channel, result: i64, time, data: &[u8]| {
            let mut answer = vec![0; ANSWER_HEAD];
            write_head(&mut answer, Answer { op, channel, result, time });
            answer.extend(data);
            framed(&answer)
        };
        let s = 1_000_000_000;
        let journal = [
            header_record(&header()),
            answer(RECV, STDIN, 3, s, b"ls\n"),
            answer(DIAL, 4, 0, 0, b""),
            answer(WAIT, 0, 0, 2 * s, &[1, 0, 0, 0]),
            answer(RECV, 4, 5, 2 * s, b"hello"),
            answer(RECV, 4, 2, 3 * s, b"!!"),
            answer(RECV, STDIN, -libc::EAGAIN as i64, 0, b""),
            answer(RECV, STDIN, 0, 0, b""),
        ]
        .concat();
        let shown = "image   ab
command [\"sh\"]
dir     /
memory  1024 MiB
boot    0 s since 1970
seed    3
answers 7, 14 bytes in, over 2.000 s
       0  stdin \"ls\\n\"
       1  DIAL on 4: 0
       3  RECV on 4: 2 reads, 7 bytes, 1.000 s
       5  stdin none yet (a stop, or a wait)
       6  stdin closed
";
        assert_eq!(show(&journal, false, 0, usize::MAX).unwrap(), shown);
        let head = shown.lines().take(7).map(|l| format!("{l}\n")).collect::<String>();
        let every = "       2      1.000 WAIT on 0             0      4 \\x01\\x00\\x00\\x00
       3      1.000 RECV on 4             5      5 hello
";
        assert_eq!(show(&journal, true, 2, 4).unwrap(), head + every);
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record();
        let err = replay(&journal[..journal.len() - 6]).unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
