//! Live environments, as `docker run -d` / `docker exec` make them: our
//! init serves them (picobox-init, `Run::serve`), running the image's
//! command in the background, then each command
//! that comes on CONTROL, one at a time, its output and errors going out
//! on stdout and stderr and its exit code back on CONTROL, out of band.
//! So the commands and their output are the VM's stdin and output,
//! journaled like any.
//!
//! Clients (`Env`) reach the environment's `Server` over its API
//! socket, `run/<name>.sock`: a request is a message (an `Request`; for a
//! command, init's EXEC and STDIN messages), and the answer `Reply`
//! messages (a checkpoint's, `Written` once its file is whole), or a
//! copy's name: `docs/environments.md`, "The API socket", has the table. Beside the
//! socket is its server's record, `run/<name>.json` (`write_record`), which
//! `list` (`pbox ps`) reads.
//!
//! A branch stops the VM between commands (`Ran::Stopped`), reads its vCPU
//! (`Vm::save_cpu`), and forks the process; the child resumes the VM in a KVM
//! VM of its own (`Snapshot::resume`) and serves its own API socket from then
//! on (`serve`). A snapshot's child instead keeps it as a
//! `picobox_vmm::Snapshot`, answering with its name and serving `<name>.snap`
//! (`snapshot_child`, `serve_snapshot`): `b` branches a new environment from it, `c` has a
//! child write its checkpoint, pointing at the journal so far, into the
//! file the client made, and `s` ends it (any other ask is dropped: a
//! snapshot runs nothing). A restore's or a replay's snapshot is the same server,
//! started on its own (`start.rs`). A live environment's checkpoint is
//! its snapshot's.

mod client;
pub(crate) mod dump;
mod list;
mod protocol;
mod server;
mod start;

pub use client::{Env, Snapshot, api_socket, branches, stop};
pub use dump::{Entry, bytes, read_entry};
pub(crate) use list::gone;
pub use list::{Listing, list, read_doing};
pub use picobox_init::{DIR, END, ENTRY, FILE, Head, TERMINAL};
pub use protocol::{COUNTED, Exited};
pub use server::{Server, serve};
pub use start::{
    Addr, Options, Owner, absolute, journal, plan, random_hex, replay, restore, start,
};

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// The name of the environment or snapshot whose API socket is `socket`.
fn name_of(socket: &Path) -> &str {
    socket.file_stem().unwrap().to_str().unwrap()
}

/// Where what environment `name` runs is written, for people to see,
/// never its guest's (docs/environments.md, "What an environment has run"):
/// the data directory `data`'s `recordings/<name>.doing`, JSON lines:
/// its journal and a copy's parent first, then each command's start, `{"argv", "started",
/// "at"}`, and end, `{"code", "ended", "after"}` (seconds since 1970,
/// journal indexes, its exit code). Appended, so a reader sees whole
/// lines but perhaps the last. A file, not a request: a request would
/// wake the guest, into its journal. A recorded environment's stays once
/// it is gone (`remove_with_record`), its recording's.
pub fn doing_of(data: &Path, name: &str) -> PathBuf {
    data.join("recordings").join(format!("{name}.doing"))
}

/// Whether `fd` is readable within `ms` milliseconds (-1: waiting as long
/// as it takes; false if a signal cut the wait short).
pub fn readable(fd: i32, ms: i32) -> bool {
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
