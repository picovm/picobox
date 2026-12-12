//! Live environments, as `docker run -d` / `docker exec` make them: the
//! kernel serves them (its serve.rs, `Run::serve`), running the image's
//! command in the background, then each command that comes on its stdin,
//! one at a time, its output and errors going out on stdout and stderr and
//! its exit code on STATUS (`Stream::Status`), out of band. So the
//! commands and their output are the VM's stdin and output, journaled
//! like any.
//!
//! A command goes to the guest as `request` makes it: a head (its stdin's
//! length, the argument count, the strings' length), the directory (empty
//! for the environment's) and the arguments, each NUL-ended, then its
//! stdin. Clients (`Env`) reach the environment's
//! `Server` over its control socket, `run/<id>.sock`: a request is an
//! `Ask`'s byte (and for a command, a length and the command; one cut
//! short is dropped), and the answer `ExecReply`'s chunks, or a copy's id, or
//! a checkpoint's stream (`checkpoint`): `docs/running.md`, "The control
//! socket", has the table. Beside the socket is its server's record,
//! `run/<id>.json` (`publish`), which `list` (`nook ps`) reads.
//!
//! A branch stops the VM between commands (`Ran::Stopped`), reads its vCPU
//! (`Vm::save`), and forks the process; the child resumes the VM in a KVM
//! VM of its own (`Frozen::resume`) and serves its own control socket from then
//! on (`serve`). A snapshot's child instead keeps it as a
//! `kernook_vmm::Frozen`, answering with its id and serving `<id>.snap`
//! (`keep`): `b` branches a new environment from it, and `s` ends it
//! (any other ask is dropped: a snapshot runs nothing). A checkpoint's
//! child writes the snapshot it holds, pointing at the journal so far, to
//! the client and exits.

mod client;
mod list;
mod protocol;
mod server;
mod start;

pub use client::{Env, Snapshot, stale};
pub(crate) use list::listed;
pub use list::{Status, list};
pub use server::{Server, serve};
pub use start::{Options, Planned, journal, plan, private_file, replay_at, restore, start};
