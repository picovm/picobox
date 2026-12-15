//! Live environments, as `docker run -d` / `docker exec` make them: our
//! init serves them (picobox-init, `Run::serve`), running the image's
//! command in the background, then each command that comes on CONTROL,
//! one at a time, its output on stdout and stderr and its exit code back
//! on CONTROL. So the commands and their output are the VM's stdin and
//! output, journaled like any.
//!
//! Clients (`Env`) reach the environment's `Server` over its API socket,
//! `run/<name>.sock`: a request is a message (its type a `request` byte;
//! for a command, init's EXEC and STDIN messages), and the answer `reply`
//! messages or a copy's name (`docs/environments.md`, "The API socket").
//! Beside the socket is the server's record, `run/<name>.json`
//! (`write_record`), which `list` (`pbox ps`) reads.
//!
//! A branch stops the VM between commands (`Ran::Stopped`), reads its vCPU
//! (`Vm::save_cpu`), and forks; the child resumes the VM in a KVM VM of its
//! own (`VmState::resume`) and serves its own API socket (`serve`). A
//! snapshot's child instead keeps it as a `VmState` and serves
//! `<name>.snap` (`snapshot_child`, `serve_snapshot`): `b` branches a new
//! environment from it, `c` writes its checkpoint into the file the client
//! made, and `s` ends it (any other ask is dropped). A restore's or a
//! replay's snapshot is the same server, started on its own (`start.rs`).
//! A live environment's checkpoint is its snapshot's.

mod client;
mod list;
mod protocol;
mod server;
mod start;
pub(crate) mod transfer;

pub use client::{Env, Snapshot, api_socket, branches, stop};
pub(crate) use list::gone;
pub use list::{Listing, list};
pub use picobox_abi::init::{DIR, END, ENTRY, FILE, Head, TERMINAL};
pub use protocol::{COUNTED, Exited};
pub use server::{Server, serve};
pub use start::{Addr, Options, journal, plan, replay, restore, start};
pub use transfer::{Entry, bytes, put, read_entry};

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;

/// The name of the environment or snapshot whose API socket is `socket`.
fn name_of(socket: &Path) -> &str {
    socket.file_stem().unwrap().to_str().unwrap()
}

/// Random hex, for ids.
fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// A pidfd of process `pid`: readable once it has ended.
pub fn pidfd(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: no memory involved.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// Whether `fd` is readable within `ms` milliseconds (-1: waiting as long
/// as it takes; false if a signal cut the wait short).
pub fn is_readable(fd: i32, ms: i32) -> bool {
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, `ready`.
    unsafe { libc::poll(&mut ready, 1, ms) > 0 }
}

/// A new file at `path` (emptied if there) that only its owner reads,
/// whatever the umask: a journal, which holds all that came
/// in (a password written through `pbox exec -i` too).
fn private_file(path: impl AsRef<Path>) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options().write(true).create(true).truncate(true).mode(0o600).open(path)
}
