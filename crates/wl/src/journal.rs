//! Journals: a run's transcript, to replay it. A journal is a JSON header
//! line (what ran: see `Header`), then a record per read of stdin (`I`) and
//! per write of output (`O`), each the tag, a length (u32), and the bytes,
//! and at the end `E` and the exit (u16: the code, or 256 for a kernel
//! panic). The guest is deterministic, so the same image, command, and input
//! give the same output; replay feeds it the input and checks that it did.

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
}

impl Header {
    fn to_json(&self) -> Value {
        json!({
            "image": self.image, "cmd": self.cmd, "env": self.env,
            "cwd": self.cwd, "stdin": self.stdin,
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
        self.out.write_all(&(bytes.len() as u32).to_le_bytes())?;
        self.out.write_all(bytes)
    }

    pub fn finish(mut self, exit: &Exit) -> io::Result<()> {
        self.out.write_all(b"E")?;
        self.out.write_all(&exit_code(exit).to_le_bytes())?;
        self.out.flush()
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
        let n = u32::from_le_bytes(self.take(4)?.try_into().unwrap());
        self.take(n as usize)
    }

    /// The run ended with `exit`: it must be the recorded end.
    pub fn finish(mut self, exit: &Exit) -> io::Result<()> {
        if self.take(1)? != b"E" {
            return Err(diverged("the program exited early"));
        }
        let code = u16::from_le_bytes(self.take(2)?.try_into().unwrap());
        if code != exit_code(exit) {
            return Err(diverged("another exit code"));
        }
        Ok(())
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
        if bytes.len() > buf.len() {
            return Err(diverged("the program asked for less input"));
        }
        buf[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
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
    }

    /// A guest that echoes each line it reads, prefixed, until EOF; `say`
    /// changes what it prints, as a guest that diverged would.
    fn guest(host: &mut dyn Host, say: &[u8]) -> io::Result<Exit> {
        let mut buf = [0u8; 16];
        loop {
            let n = host.read(&mut buf)?;
            if n == 0 {
                return Ok(Exit::Code(3));
            }
            host.console(say)?;
            host.console(&buf[..n])?;
        }
    }

    fn header() -> Header {
        Header {
            image: "ab".into(),
            cmd: vec!["sh".into()],
            env: vec!["A=b".into()],
            cwd: "/".into(),
            stdin: true,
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
        let output = replay.host.output.clone();
        replay.finish(&exit)?;
        Ok(output)
    }

    #[test]
    fn replays_the_input() {
        assert_eq!(replay(&record(), b"> ").unwrap(), b"> x\n> yz\n");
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
