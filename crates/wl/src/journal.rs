//! Journals: a run's transcript, to replay it. A journal is a JSON header
//! line (what ran: see `Header`), then a record per read of stdin (`I`),
//! per write of output (`O`), and per network request (`N`), each the tag
//! and then a length (u32) and bytes: the input, the output, or the request
//! and then (another length and bytes) its answer; at the end come `E` and
//! the exit (u16: the code, or 256 for a kernel panic). The guest is
//! deterministic, so the same image, command, and inputs give the same
//! output and requests; replay answers from the journal and checks that.

use serde_json::{Value, json};
use std::error::Error;
use std::io::{self, Write};
use worldline_vmm::{Exit, Host};

/// What a journal ran: enough, with the image, to run it again.
#[derive(Debug, PartialEq)]
pub struct Header {
    /// The image's manifest digest (hex).
    pub image: String,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    pub stdin: bool,
    pub net: bool,
    /// /etc/resolv.conf, if the program has the network (else empty).
    pub resolv_conf: String,
}

impl Header {
    fn to_json(&self) -> Value {
        json!({
            "image": self.image, "cmd": self.cmd, "env": self.env,
            "cwd": self.cwd, "stdin": self.stdin, "net": self.net,
            "resolv_conf": self.resolv_conf,
        })
    }

    fn from_json(v: &Value) -> Option<Header> {
        let strings = |v: &Value| -> Option<Vec<String>> {
            v.as_array()?
                .iter()
                .map(|s| Some(s.as_str()?.to_owned()))
                .collect()
        };
        Some(Header {
            image: v["image"].as_str()?.into(),
            cmd: strings(&v["cmd"])?,
            env: strings(&v["env"])?,
            cwd: v["cwd"].as_str()?.into(),
            stdin: v["stdin"].as_bool()?,
            net: v["net"].as_bool()?,
            resolv_conf: v["resolv_conf"].as_str()?.into(),
        })
    }
}

fn exit_code(exit: &Exit) -> u16 {
    match exit {
        Exit::Code(c) => *c as u16,
        Exit::KernelPanic => 256,
    }
}

/// Records a run to `out` while `host` serves it.
pub struct Record<H, W: Write> {
    host: H,
    out: W,
}

impl<H: Host, W: Write> Record<H, W> {
    pub fn new(host: H, mut out: W, header: &Header) -> io::Result<Self> {
        writeln!(out, "{}", header.to_json())?;
        Ok(Record { host, out })
    }

    fn record(&mut self, tag: u8, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(&[tag])?;
        self.bytes(bytes)
    }

    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(&(bytes.len() as u32).to_le_bytes())?;
        self.out.write_all(bytes)
    }

    /// The run ended with `exit`; returns the host.
    pub fn finish(mut self, exit: &Exit) -> io::Result<H> {
        self.out.write_all(b"E")?;
        self.out.write_all(&exit_code(exit).to_le_bytes())?;
        self.out.flush()?;
        Ok(self.host)
    }
}

impl<H: Host, W: Write> Host for Record<H, W> {
    fn console(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.record(b'O', bytes)?;
        self.host.console(bytes)
    }

    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.host.log(bytes)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.host.read(buf)?;
        self.record(b'I', &buf[..n])?;
        Ok(n)
    }

    fn net(&mut self, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        let n = self.host.net(request, answer)?;
        self.record(b'N', request)?;
        self.bytes(&answer[..n])?;
        Ok(n)
    }
}

/// Split a journal into its header and records.
pub fn parse(journal: &[u8]) -> Result<(Header, &[u8]), Box<dyn Error>> {
    let end = journal
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("no header")?;
    let header = serde_json::from_slice(&journal[..end])?;
    let header = Header::from_json(&header).ok_or("bad header")?;
    Ok((header, &journal[end + 1..]))
}

/// Replays a journal's records: input comes from them; output goes to
/// `host` and must be what was recorded.
pub struct Replay<'a, H> {
    host: H,
    records: &'a [u8],
}

fn diverged(what: &str) -> io::Error {
    io::Error::other(format!("the replay diverged: {what}"))
}

impl<'a, H: Host> Replay<'a, H> {
    pub fn new(host: H, records: &'a [u8]) -> Self {
        Replay { host, records }
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.records.len() < n {
            return Err(diverged("the journal is cut short"));
        }
        let (taken, rest) = self.records.split_at(n);
        self.records = rest;
        Ok(taken)
    }

    /// The next record, which must be a `tag` record (`what` the run did
    /// instead).
    fn next(&mut self, tag: u8, what: &str) -> io::Result<&'a [u8]> {
        if self.take(1)? != [tag] {
            return Err(diverged(what));
        }
        self.bytes()
    }

    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = u32::from_le_bytes(self.take(4)?.try_into().unwrap());
        self.take(n as usize)
    }

    /// Recorded bytes for a guest's buffer.
    fn answer(bytes: &[u8], buf: &mut [u8]) -> io::Result<usize> {
        let to = buf
            .get_mut(..bytes.len())
            .ok_or_else(|| diverged("a smaller buffer"))?;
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
        Ok(self.host)
    }
}

impl<H: Host> Host for Replay<'_, H> {
    fn console(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.next(b'O', "the program wrote output")? != bytes {
            return Err(diverged("other output"));
        }
        self.host.console(bytes)
    }

    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.host.log(bytes)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.next(b'I', "the program read input")?;
        Self::answer(bytes, buf)
    }

    fn net(&mut self, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        if self.next(b'N', "the program used the network")? != request {
            return Err(diverged("another network request"));
        }
        let bytes = self.bytes()?;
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
        fn console(&mut self, bytes: &[u8]) -> io::Result<()> {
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
        fn net(&mut self, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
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
            host.console(say)?;
            host.console(&buf[..n])?;
            let m = host.net(&buf[..n], &mut answer)?;
            host.console(&answer[..m])?;
        }
    }

    fn header() -> Header {
        Header {
            image: "ab".into(),
            cmd: vec!["sh".into()],
            env: vec!["A=b".into()],
            cwd: "/".into(),
            stdin: true,
            net: true,
            resolv_conf: "nameserver 1.1.1.1\n".into(),
        }
    }

    fn record() -> Vec<u8> {
        let host = Fake {
            inputs: vec![b"x\n", b"yz\n", b""],
            ..Fake::default()
        };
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

    #[test]
    fn replays_the_input() {
        assert_eq!(replay(&record(), b"> ").unwrap(), b"> x\n\nx> yz\n\nzy");
    }

    #[test]
    fn other_output_is_caught() {
        let err = replay(&record(), b"< ").unwrap_err();
        assert!(err.to_string().ends_with("other output"), "{err}");
    }

    #[test]
    fn a_cut_journal_is_caught() {
        let journal = record();
        let err = replay(&journal[..journal.len() - 6], b"> ").unwrap_err();
        assert!(err.to_string().ends_with("cut short"), "{err}");
    }
}
