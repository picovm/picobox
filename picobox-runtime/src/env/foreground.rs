//! Run to completion on the caller's terminal. A successful run exits
//! this process with the guest's status, before KVM tears down the VM.
use super::serve::exit_before_teardown;
use super::start;
use crate::counts::{self, Stat};
use crate::journal::{self, Header};
use crate::live::{HostIo, Input, Live};
use crate::record::Recorder;
use crate::replay::Replay;
use crate::{Image, boot, run_with, store};
use picobox_abi::Channel;
use picobox_client::protocol::{EnvConfig, is_readable};
use picobox_vmm::{Exit, Ran, Vm};
use std::error::Error;
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::path::Path;
use std::process;
use std::time::Instant;

#[derive(Default)]
pub struct Foreground {
    pub args: Vec<String>,
    pub entrypoint: Option<String>,
    pub stdin: bool,
    pub trace: bool,
    pub stat: Option<counts::Form>,
}

impl Foreground {
    pub fn run(
        self,
        data: &Path,
        image: &Image,
        header: Header,
        opts: EnvConfig,
        started: Instant,
    ) -> Result<(), Box<dyn Error>> {
        let vm = boot(data, image, &header.run, opts.console)?;
        let terminal = Terminal { console: opts.console, stdin: self.stdin };
        let out = start::journal(opts.journal.as_deref())?;
        let mut live = Live::new(terminal);
        if !opts.no_publish {
            live.net.listen_at = Some(std::net::Ipv4Addr::LOCALHOST);
        }
        let record = start::record(live, header, out)?;
        self.run_to_exit(vm, record, started, Recorder::finish)
    }

    pub fn replay(self, data: &Path, file: &str, console: bool) -> Result<(), Box<dyn Error>> {
        let started = Instant::now();
        let journal = journal::read(file.as_ref())?;
        let (header, events) = journal::parse(&journal)?;
        let image = store::local_image(data, &header.image)?;
        let vm = boot(data, &image, &header.run, console)?;
        let terminal = Terminal { console, stdin: false };
        let host = Replay::from_events(terminal, events, 0, journal.len() as u64);
        self.run_to_exit(vm, host, started, Replay::finish)
    }

    fn run_to_exit<H: picobox_vmm::Responder, T>(
        self,
        mut vm: Vm,
        mut host: H,
        started: Instant,
        finish: impl FnOnce(H) -> io::Result<T>,
    ) -> Result<(), Box<dyn Error>> {
        let stat = self.stat.map(|form| Stat::start(form, started));
        let mut stderr = io::stderr();
        let trace = self.trace.then_some(&mut stderr as &mut dyn Write);
        let (ran, calls) = if stat.is_some() || self.trace {
            run_with(&mut vm, &mut host, trace)?
        } else {
            (crate::run(&mut vm, &mut host)?, counts::Calls::default())
        };
        let Ran::Exited(exit) = ran else { unreachable!("only environments pause") };
        finish(host)?;
        if let Some(stat) = stat {
            stat.print(&calls)?;
        }
        exit_with(vm, exit)
    }
}
/// The terminal (output to stdout, kernel messages to stderr if `console`,
/// and stdin if `stdin`, else at its end at once).
struct Terminal {
    console: bool,
    stdin: bool,
}

impl HostIo for Terminal {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        match channel {
            Channel::STDOUT => {
                // Flushed, a prompt or part of a line too: the guest may
                // wait for stdin next, its other processes writing on.
                let mut stdout = io::stdout().lock();
                stdout.write_all(bytes)?;
                stdout.flush()
            }
            Channel::STDERR => io::stderr().write_all(bytes),
            Channel::CONSOLE if self.console => io::stderr().write_all(bytes),
            _ => Ok(()),
        }
    }

    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
        if !self.stdin {
            return Ok(Input::Read(0));
        }
        if !is_readable(libc::STDIN_FILENO, 0) {
            return Ok(Input::NoneYet);
        }
        // `buf` is the RECV's room (MAX_RECV), larger than stdin's buffer,
        // so this reads fd 0 itself and leaves nothing in the buffer that
        // a poll of fd 0 would not see.
        io::stdin().read(buf).map(Input::Read)
    }

    /// stdin's fd, so the guest waits for it in a POLL, its other
    /// processes running meanwhile, not in its read.
    fn stdin_fd(&self) -> Option<RawFd> {
        self.stdin.then_some(libc::STDIN_FILENO)
    }
}

fn exit_with(vm: Vm, exit: Exit) -> ! {
    let code = match exit {
        Exit::Code(code) => code.into(),
        Exit::KernelPanic => {
            eprintln!("pbox: guest kernel panicked (--console shows why)");
            255
        }
        Exit::Violation(why) => {
            eprintln!("pbox: the guest broke the VMM's contract: {why}");
            255
        }
    };
    let _ = io::stdout().flush();
    exit_before_teardown(vm); // our output is done
    process::exit(code)
}
