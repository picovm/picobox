//! Live environments, as `docker run -d` / `docker exec` make them: our
//! init serves them (picobox-init, `Run::serve`), running the image's
//! command in the background, then each command
//! that comes on CONTROL, one at a time, its output and errors going out
//! on stdout and stderr and its exit code back on CONTROL, out of band.
//! So the commands and their output are the VM's stdin and output,
//! journaled like any.
//!
//! Clients (`Env`) reach the environment's `Server` over its API
//! socket, `run/<name>.sock`: a request is a message (an `Ask`; for a
//! command, init's EXEC and STDIN messages), and the answer `Reply`
//! messages, or a copy's name, or a checkpoint's stream (`checkpoint`):
//! `docs/running.md`, "The API socket", has the table. Beside the
//! socket is its server's record, `run/<name>.json` (`publish`), which
//! `list` (`pbox ps`) reads.
//!
//! A branch stops the VM between commands (`Ran::Stopped`), reads its vCPU
//! (`Vm::save`), and forks the process; the child resumes the VM in a KVM
//! VM of its own (`Frozen::resume`) and serves its own API socket from then
//! on (`serve`). A snapshot's child instead keeps it as a
//! `picobox_vmm::Frozen`, answering with its name and serving `<name>.snap`
//! (`keep`, `hold`): `b` branches a new environment from it, `c` has a
//! child write its checkpoint, pointing at the journal so far, to the
//! client, and `s` ends it (any other ask is dropped: a snapshot runs
//! nothing). A restore's or a replay's snapshot is the same server,
//! started on its own (`start.rs`). A live environment's checkpoint is
//! its snapshot's.

mod client;
mod dump;
mod list;
mod protocol;
mod server;
mod start;

pub(crate) use client::stale;
pub use client::{Env, Snapshot, api_socket, branches, stop};
pub(crate) use list::listed;
pub use list::{Status, list, read_doing};
pub use picobox_init::TERMINAL;
pub use protocol::{COUNTED, Exited, argv};
pub use server::{Server, doing_of, readable, serve};
pub use start::{Addr, Options, full, journal, plan, random_hex, replay, restore, start};
