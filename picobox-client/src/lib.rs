//! The local Picobox client. Use the socket handles for live operations.
//! A start asks a separate pbox process to boot or load the VM, so it
//! also works from a multithreaded application.
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod env;
mod exec;
#[doc(hidden)]
pub mod protocol;
#[doc(hidden)]
pub mod registry;
mod start;
mod transfer;

pub use env::{Env, Snapshot, Source};
pub use exec::{Exec, ExecOptions, Stdin};
pub use protocol::{Count, Counts, Exited};
pub use registry::{Listing, list};
#[doc(hidden)]
pub use start::Request;
pub use start::{EnvConfig, InitialCommand, branch, memory_size, snapshot};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};
pub use transfer::{Failed, Packed};

/// Where images live: one place whatever directory `pbox` runs in, as docker's;
/// `$XDG_DATA_HOME/picobox`, else `~/.local/share/picobox`.
pub fn data_dir() -> PathBuf {
    let share = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/share"),
    };
    share.join("picobox")
}

#[doc(hidden)]
/// Whether `fd` is readable within `ms` milliseconds (-1: waiting as long
/// as it takes; false if a signal cut the wait short).
pub fn is_readable(fd: i32, ms: i32) -> bool {
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, `ready`.
    unsafe { libc::poll(&mut ready, 1, ms) > 0 }
}

/// How often a `check` runs while a command runs, or a start is waited for.
const CHECK_EVERY: Duration = Duration::from_millis(100);

/// A wait for a reply, up to a deadline and while a check passes, if any.
struct Waiting<'a> {
    deadline: Option<Instant>,
    check: Option<Check<'a>>,
    next_check: Instant,
}

/// Run while waiting (for a Python signal, say); its error ends the wait.
pub type Check<'a> = &'a mut dyn FnMut() -> io::Result<()>;

impl<'a> Waiting<'a> {
    fn new(deadline: Option<Instant>, check: Option<Check<'a>>) -> Waiting<'a> {
        Waiting { deadline, check, next_check: Instant::now() + CHECK_EVERY }
    }

    /// Wait for `fd` to be readable. With no deadline or check, the read
    /// itself waits.
    fn readable(&mut self, fd: i32) -> io::Result<()> {
        if self.deadline.is_none() && self.check.is_none() {
            return Ok(());
        }
        loop {
            // Check even when stdout never runs dry. Do not round a short
            // deadline up to the signal polling interval.
            let now = Instant::now();
            if self.deadline.is_some_and(|at| at <= now) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if now >= self.next_check {
                if let Some(check) = self.check.as_deref_mut() {
                    check()?;
                }
                self.next_check = now + CHECK_EVERY;
            }
            let until = self.deadline.map_or(self.next_check, |at| at.min(self.next_check));
            let wait = (until - now).as_micros().div_ceil(1000) as i32;
            if is_readable(fd, wait) && self.deadline.is_none_or(|at| Instant::now() < at) {
                return Ok(());
            }
        }
    }
}
