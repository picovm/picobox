//! The local Picobox client. Use the socket handles for live operations.
//! A start asks a separate pbox process to boot or load the VM, so it
//! also works from a multithreaded application.
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod client;
mod exec;
#[doc(hidden)]
pub mod protocol;
#[doc(hidden)]
pub mod registry;
mod start;
mod transfer;

pub use client::{Check, Env, ExecOptions, Snapshot, Source, Stdin, open};
pub use exec::Exec;
pub use protocol::{Count, Counts, Exited};
pub use registry::{Listing, list};
#[doc(hidden)]
pub use start::{Request, start};
pub use start::{Run, branch, snapshot};
use std::path::PathBuf;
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
