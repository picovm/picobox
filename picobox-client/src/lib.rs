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
pub use exec::{ExecOptions, Stdin};
pub use protocol::{Count, Counts, EnvConfig, Exec, Exited};
#[doc(hidden)]
pub use protocol::{LaunchRequest, Saved};
pub use registry::{Listing, data_dir, list};
pub use start::{branch, load, memory_size};
use std::io;
use std::time::{Duration, Instant};
pub use transfer::{TransferError, Upload, read_records};

/// A sparse file can report a huge size before sending any data.
#[doc(hidden)]
pub const MAX_PREALLOC: usize = 64 << 20;

/// How often a `check` runs while a command runs, or a start is waited for.
const CHECK_EVERY: Duration = Duration::from_millis(100);

/// A wait for a reply, up to a deadline and while a check passes, if any.
struct Waiting<'a> {
    deadline: Option<Instant>,
    check: Option<Check<'a>>,
    next_check: Instant,
}

/// Run while waiting (for a Python signal, say); its error ends the wait.
pub type Check<'a> = &'a mut (dyn FnMut() -> io::Result<()> + Send);

impl<'a> Waiting<'a> {
    fn new(deadline: Option<Instant>, check: Option<Check<'a>>) -> Waiting<'a> {
        Waiting { deadline, check, next_check: Instant::now() + CHECK_EVERY }
    }

    fn wait(&mut self, fd: i32, events: i16) -> io::Result<i16> {
        // An ordinary blocking read can do its own waiting.
        let unlimited = self.deadline.is_none() && self.check.is_none();
        if unlimited && events == libc::POLLIN {
            return Ok(libc::POLLIN);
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
            let ready = protocol::poll(fd, events, if unlimited { -1 } else { wait });
            if ready != 0 && self.deadline.is_none_or(|at| Instant::now() < at) {
                return Ok(ready);
            }
        }
    }
}
