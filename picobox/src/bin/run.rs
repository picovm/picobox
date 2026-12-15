//! `pbox run` and `replay`, which run a VM in the foreground, pbox's exit its
//! exit (`run -d` starts an environment instead), and `journal`, which
//! shows a journal.

use super::args::{memory, reference, usage, value};
use super::{pbox_oci, pid, print_name, stat_form};
use picobox_abi::*;
use picobox_runtime::counts::{self, Stat};
use picobox_runtime::env::{Addr, is_readable};
use picobox_runtime::journal;
use picobox_runtime::record::Recorder;
use picobox_runtime::replay::Replay;
use picobox_runtime::store;
use picobox_runtime::{Exit, HostIo, Input, Live, Ran, Vm};
use std::error::Error;
use std::io::{self, Read, Write};
use std::os::fd::{IntoRawFd, RawFd};
use std::path::Path;
use std::process;
use std::time::Instant;

/// `pbox run`: its flags up to the image, the rest the command's.
pub(super) fn run_command(data: &Path, rest: &[&str]) -> Result<(), Box<dyn Error>> {
    let mut opts = Options::default();
    let mut args = rest.iter().copied();
    let image = loop {
        match args.next() {
            Some("-i") => opts.stdin = true,
            Some("-d") => opts.detach = true,
            Some("--console") => opts.env.console = true,
            Some("--trace") => opts.observers.trace = true,
            Some(flag) if let Some(form) = stat_form(flag) => {
                opts.observers.stat = Some(form);
            }
            Some("--rm") => {} // an environment leaves nothing
            Some("--journal") => opts.env.journal = Some(value(&mut args)),
            Some("--entrypoint") => opts.env.entrypoint = Some(value(&mut args)),
            Some("--name") => opts.env.name = Some(value(&mut args)),
            Some(flag @ ("--publish" | "--no-publish")) => {
                if !matches!(opts.env.addr, Addr::Free) {
                    eprintln!("pbox: --publish and --no-publish: one, once");
                    process::exit(2);
                }
                opts.env.addr = if flag == "--no-publish" {
                    Addr::Nowhere
                } else {
                    let a = value(&mut args);
                    let at = a.parse().map_err(|_| format!("{a}: not an address"))?;
                    Addr::At(at)
                };
            }
            Some("-w") => opts.env.workdir = Some(value(&mut args)),
            Some("-e") => opts.vars.push(value(&mut args)),
            Some("-m") => opts.env.memory = Some(memory(value(&mut args))?),
            Some("--end-with") => opts.env.owner = Some(pid(value(&mut args))?),
            Some(image) => break reference(image),
            None => usage(),
        }
    };
    run(data, image, &args.collect::<Vec<_>>(), opts)
}

#[derive(Default)]
struct Options<'a> {
    stdin: bool,
    detach: bool,
    /// `-e K=V`s, over the image's environment.
    vars: Vec<&'a str>,
    /// The run's and the environment's (`--publish`, `--no-publish` with `-d` alone).
    env: picobox_runtime::env::Options<'a>,
    /// Not with `-d`.
    observers: Observers,
}

/// What looks at a run or a replay from outside, none of it changing it.
#[derive(Clone, Copy, Default)]
struct Observers {
    /// `--trace`: a line per syscall, on stderr, from outside the guest
    /// (trace.rs's `Trace`).
    trace: bool,
    /// `--stat`: its counts at the end, on stderr (counts.rs's `Stat`).
    stat: Option<counts::Form>,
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

/// As `docker run` (`picobox_runtime::env::plan`), or `docker run -d`
/// (`picobox_runtime::env::start`, printing its name).
fn run(data: &Path, reference: &str, args: &[&str], opts: Options) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let image = match store::local(data, reference)? {
        Some(image) => image,
        None => made_local(data, reference)?,
    };
    let (image, mut header) = picobox_runtime::env::plan(data, image, args, &opts.env)?;
    // An environment (-d) with none runs none; a run needs one.
    if header.run.exec.argv.is_empty() && !opts.detach {
        eprintln!("pbox: the image has no command; give one");
        process::exit(2);
    }
    for var in opts.vars {
        let pair = var.split_once('=').filter(|(name, _)| !name.is_empty());
        let (name, value) = pair.ok_or(format!("-e {var}: not K=V"))?;
        picobox_runtime::set_var(&mut header.run.exec.env, name, value);
    }
    if !matches!(opts.env.addr, Addr::Free) && !opts.detach {
        return Err("--publish and --no-publish are for an environment (-d)".into());
    }
    if opts.env.owner.is_some() && !opts.detach {
        return Err("--end-with is for an environment (-d)".into());
    }
    if opts.detach {
        let observers = &opts.observers;
        if observers.trace {
            return Err("--trace traces a run, not an environment (-d)".into());
        }
        if observers.stat.is_some() {
            return Err("--stat counts a run, not an environment (-d)".into());
        }
        return print_name(
            picobox_runtime::env::start(data, reference, &image, header, &opts.env)?.name(),
        );
    }
    let vm = picobox_runtime::boot(data, &image, &header.run, opts.env.console)?;
    let terminal = Terminal { console: opts.env.console, stdin: opts.stdin };
    let out = picobox_runtime::env::journal(opts.env.journal)?;
    let record =
        Recorder::new(Live::new(terminal), out, &header, opts.env.journal.map(Into::into))?;
    looked(vm, record, opts.observers, started, |record| record.finish().map(drop))
}

/// The image `reference` (`store::local`'s), made local first by
/// `pbox-oci local`, a process of its own: pulled if not named here,
/// else our files of it written again (a format's bump, a new init).
fn made_local(data: &Path, reference: &str) -> Result<store::Stored, Box<dyn Error>> {
    let status = pbox_oci()?.args(["local", reference]).status()?;
    if !status.success() {
        process::exit(status.code().unwrap_or(1)); // it said why
    }
    Ok(store::local(data, reference)?.ok_or("the image made local is gone")?)
}

/// Run `vm`, served by `host`, looked at as `observers` say, then exit as
/// it did: `finish` ends the responder (the stat's wall time is from
/// `started`).
fn looked<H: picobox_runtime::Responder>(
    mut vm: Vm,
    mut host: H,
    observers: Observers,
    started: Instant,
    finish: impl FnOnce(H) -> io::Result<()>,
) -> Result<(), Box<dyn Error>> {
    let stat = observers.stat.map(|form| Stat::start(form, started));
    let mut stderr = io::stderr();
    let trace = observers.trace.then_some(&mut stderr as &mut dyn Write);
    let (ran, calls) = picobox_runtime::run_with(&mut vm, &mut host, trace)?;
    let Ran::Exited(exit) = ran else { unreachable!("only environments pause") };
    finish(host)?;
    if let Some(stat) = stat {
        stat.print(&calls)?;
    }
    exit_with(vm, exit)
}

/// `pbox replay [flags] <journal>`: run a journal's run again, offline,
/// checking it asks for as many responses as were recorded and exits as
/// it did, looked at as the flags say.
pub(super) fn replay(data: &Path, flags: &[&str], file: &str) -> Result<(), Box<dyn Error>> {
    let (mut console, mut observers) = (false, Observers::default());
    for &flag in flags {
        match flag {
            "--console" => console = true,
            "--trace" => observers.trace = true,
            _ if let Some(form) = stat_form(flag) => observers.stat = Some(form),
            _ => usage(),
        }
    }
    let started = Instant::now();
    let journal = journal::read(file.as_ref())?;
    let (header, _) = journal::parse(&journal)?;
    let image = store::local_layers(data, &header.image)?;
    let vm = picobox_runtime::boot(data, &image, &header.run, console)?;
    let host = Replay::new(Terminal { console, stdin: false }, &journal)?;
    looked(vm, host, observers, started, |host| host.finish().map(drop))
}

/// `pbox journal <file>`: the journal's events, a line each.
pub(super) fn journal(file: &str) -> Result<(), Box<dyn Error>> {
    print!("{}", journal::show(&journal::read(file.as_ref())?)?);
    Ok(())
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

/// Destroying a VM takes ~10 ms (KVM waits for RCU grace periods), so a
/// child sharing our memory (CLONE_VM, cheaper than a fork's page-table
/// copy) holds the VM until every thread of ours, KVM's huge-page recovery
/// thread among them, has exited, then exits.
/// Our stdio is closed first: a harness reads output until it closes.
fn exit_before_teardown(vm: Vm) {
    // SAFETY: stdio, flushed, which nothing writes again: the process
    // exits next.
    (0..3).for_each(|fd| _ = unsafe { libc::close(fd) });
    // Its number alone, open until we exit.
    let Ok(pidfd) = picobox_runtime::env::pidfd(process::id()).map(IntoRawFd::into_raw_fd) else {
        return;
    };
    extern "C" fn teardown(pidfd: *mut libc::c_void) -> libc::c_int {
        let fd = pidfd as libc::c_int; // a number, not a pointer
        let mut ended = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let priority: libc::c_int = 0; // the kernel's sched_param, whole
        let every = [u64::MAX; 16]; // a cpu_set_t: 1024 cores
        // SAFETY: bare system calls on this child's locals and stack. CLONE_VM
        // shares the parent's thread pointer too, so a libc wrapper would
        // read and write errno and cancellation state in the parent's
        // thread while it exits.
        unsafe {
            // Idle, so it never runs before whoever waits for our exit.
            let policy = libc::SCHED_IDLE as usize;
            bare_syscall(libc::SYS_sched_setscheduler, 0, policy, &raw const priority as usize);
            // Any core may run it, not only our caller's.
            let cores = every.as_ptr() as usize;
            bare_syscall(libc::SYS_sched_setaffinity, 0, size_of_val(&every), cores);
            // poll never restarts after a signal; on any other error the
            // teardown just comes early.
            let forever = -1isize as usize;
            let interrupted = -libc::EINTR as isize;
            let fds = &raw mut ended as usize;
            while bare_syscall(libc::SYS_poll, fds, 1, forever) == interrupted {}
        }
        0 // clone's trampoline passes it to the exit system call
    }
    let stack = Box::leak(vec![0u128; 1024].into_boxed_slice()); // 16 KiB
    let top = stack.as_mut_ptr_range().end.cast();
    let flags = libc::CLONE_VM | libc::SIGCHLD;
    let arg = pidfd as *mut libc::c_void; // the pidfd's number
    // SAFETY: `stack` is leaked, so lives as long as the child; `teardown`
    // touches nothing else of the memory CLONE_VM shares.
    if unsafe { libc::clone(teardown, top, flags, arg) } < 0 {
        return;
    }
    std::mem::forget(vm); // the child's exit frees it
}

/// A system call's result, or its negated errno: no libc wrapper, so no
/// errno written.
unsafe fn bare_syscall(number: libc::c_long, a: usize, b: usize, c: usize) -> isize {
    let result;
    // SAFETY: the caller's, for the call; the instruction itself clobbers
    // rcx and r11 alone and touches no stack.
    unsafe {
        std::arch::asm!("syscall", inlateout("rax") number as isize => result,
            in("rdi") a, in("rsi") b, in("rdx") c,
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result
}
