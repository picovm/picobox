//! `pbox exec`: a command in a live environment, and the local terminal
//! `-it` makes raw.

use super::args::{usage, value};
use super::stat_form;
use picobox_abi::control::TERMINAL;
use picobox_runtime::counts;
use picobox_runtime::env::{COUNTED, Env};
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process;

/// As `docker exec`: the command's exit code is pbox's.
pub(super) fn exec_command(data: &Path, rest: &[&str]) -> Result<(), Box<dyn Error>> {
    // Each empty: the environment's.
    let (mut cwd, mut user) = ("", "");
    // Where the journal index after the command goes (`--at`'s index).
    let mut index = None;
    // The `-e`s' variables, added to the environment's.
    let mut vars: Vec<String> = Vec::new();
    let (mut interactive, mut tty) = (false, false);
    // `--stat`: its guest instructions and branches at the end, on stderr.
    let mut stat = None;
    let mut args = rest.iter().copied();
    let name = loop {
        match args.next() {
            Some("-i") => interactive = true,
            Some("-t") => tty = true,
            Some("-it") => (interactive, tty) = (true, true),
            Some("-w") => cwd = value(&mut args),
            Some("-u" | "--user") => user = value(&mut args),
            Some("--index") => index = Some(value(&mut args)),
            Some("-e") => vars.push(value(&mut args).into()),
            Some(flag) if let Some(form) = stat_form(flag) => stat = Some(form),
            Some(name) => break name,
            None => usage(),
        }
    };
    let argv: Vec<String> = args.map(String::from).collect();
    let env = Env::open(data, name)?;
    // SAFETY: isatty reads no memory.
    if tty && interactive && unsafe { libc::isatty(0) } == 0 {
        eprintln!("the input device is not a TTY"); // docker's words
        process::exit(1)
    }
    // Each key sent as it is typed, the guest's terminal echoing.
    let raw = (tty && interactive).then(Raw::new).transpose()?;
    let stdin: Option<Box<dyn Read + Send>> =
        if interactive { Some(Box::new(io::stdin())) } else { None };
    let (out, err) = (&mut io::stdout(), &mut io::stderr());
    let terminal = if tty { TERMINAL } else { 0 };
    let counted = if stat.is_some() { COUNTED } else { 0 };
    let ran = env.exec(cwd, user, &argv, &vars, terminal | counted, None, stdin, out, err);
    drop(raw);
    let (code, at, counts) = ran?;
    if let (Some(form), Some(counts)) = (stat, counts) {
        let fields = [("instructions", counts.instructions), ("branches", counts.branches)];
        counts::print(form, &fields)?;
    }
    if let Some(file) = index {
        fs::write(file, format!("{at}\n"))?;
    }
    process::exit(code)
}

/// The local tty's modes before `exec -it` made it raw, which `restore`
/// puts back.
static TTY_WAS: std::sync::OnceLock<libc::termios> = std::sync::OnceLock::new();

/// The local tty (stdin) in raw mode until dropped: `exec -it`'s, restored
/// on its way out, an error's, a panic's, and a SIGTERM's or SIGHUP's too
/// (not a SIGKILL's).
struct Raw;

impl Raw {
    fn new() -> io::Result<Raw> {
        // SAFETY: a termios is integers alone.
        let mut was: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr writes the termios `was` is.
        if unsafe { libc::tcgetattr(0, &mut was) } != 0 {
            return Err(io::Error::last_os_error());
        }
        TTY_WAS.set(was).unwrap(); // one exec a process
        // A panic aborts (Cargo.toml's profiles), so no drop runs: the hook
        // restores it first.
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            restore();
            report(panic);
        }));
        for signal in [libc::SIGTERM, libc::SIGHUP] {
            let handler = restore_and_die as extern "C" fn(libc::c_int);
            // SAFETY: the handler calls only async-signal-safe functions.
            unsafe { libc::signal(signal, handler as libc::sighandler_t) };
        }
        let mut raw = was;
        // SAFETY: cfmakeraw changes the termios `raw` is alone.
        unsafe { libc::cfmakeraw(&mut raw) };
        // SAFETY: tcsetattr reads the termios `raw` is.
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        restore();
    }
}

/// The local tty as it was before `Raw`, if `Raw` took it.
fn restore() {
    if let Some(was) = TTY_WAS.get() {
        // SAFETY: tcsetattr reads the termios `was` is.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, was) };
    }
}

/// A SIGTERM or SIGHUP under `Raw`, as ssh takes one: the tty restored,
/// then the signal again at its default, so `pbox` ends by it.
extern "C" fn restore_and_die(signal: libc::c_int) {
    restore();
    // SAFETY: signal and raise are async-signal-safe; nothing is shared.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}
