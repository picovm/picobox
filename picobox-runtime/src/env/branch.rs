//! A forked child uses a frozen VM to run a branch, serve a snapshot
//! or write a checkpoint (`StateOp::run`).

use super::address::reserve_address;
use super::registry::{Parent, listen_with_record};
use super::serve::{
    ClientRequest, Endpoint, Outside, StateOp, accept_request, exit, exit_before_teardown, serve,
};
use super::{name_of, private_file, random_name};
use crate::checkpoint;
use crate::journal::{self, Header, Prefix};
use crate::live::{Live, Net};
use crate::record::{Recorder, Recording};
use picobox_client::protocol::{message, reply};
use picobox_vmm::{Vm, VmState};
use std::error::Error;
use std::ffi::CString;
use std::fmt::Display;
use std::fs::File;
use std::io::{self, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// A paused VM as a snapshot keeps it, a checkpoint file's contents in
/// memory (`checkpoint.rs`), and what its branches listen at.
pub(super) struct Snapshot {
    pub(super) state: VmState,
    pub(super) source: BranchState,
}

/// The recording and listeners a new environment inherits.
pub(super) struct BranchState {
    /// The run from boot, and its journal as far as the VM had gone (none
    /// for a run recorded to no file), each branch's journal a branch of it.
    pub(super) header: Header,
    pub(super) journal: Option<Prefix>,
    /// The responses the VM had been given: the index there.
    pub(super) index: u64,
    pub(super) console: bool,
    /// Host listeners to rebind on the same channels and ports.
    pub(super) listeners: Vec<(u32, u16)>,
}

impl Outside {
    /// Only the API endpoint survives to hand off the parent identity.
    /// Drop all live I/O, including the address reservation and open connections.
    pub(super) fn freeze(self, state: VmState) -> (Snapshot, Endpoint) {
        let Recorder { host: live, header, recording } = self;
        let journal = recording.and_then(|r| r.prefix);
        let Live { source: server, net } = live;
        let listeners = net.listeners();
        let console = server.console.is_some();
        let source = BranchState { header, journal, index: server.index, console, listeners };
        let snapshot = Snapshot { state, source };
        (snapshot, server.endpoint)
    }
}

impl StateOp {
    /// True in each child, false in the parent even on failure (the client
    /// hears fewer names than it asked for).
    pub(super) fn fork_copies(&self) -> bool {
        let copies = match self {
            Self::Branch(n) => *n,
            _ => 1,
        };
        for _ in 0..copies {
            // SAFETY: the server is one thread, so the child has every lock
            // and allocator state as it was.
            match unsafe { libc::fork() } {
                0 => return true,
                -1 => break,
                _ => {}
            }
        }
        false
    }

    /// Answer the client in the child. A live parent waits for `named`
    /// to close before resuming its VM.
    pub(super) fn run(
        self,
        snapshot: Snapshot,
        mut server: Endpoint,
        client: UnixStream,
        named: Option<io::PipeWriter>,
    ) -> Result<(), Box<dyn Error>> {
        // No child may remove the parent's socket, even on a failed start.
        let mut path = server.path.take().unwrap();
        let owner = server.owner.take();
        let image = std::mem::take(&mut server.image);
        drop(server);
        let launch = || -> io::Result<Launch> {
            let parent = Parent { name: name_of(&path).to_owned(), index: snapshot.source.index };
            path.set_file_name(random_name()?);
            path.set_extension("sock");
            Ok(Launch { path, parent: Some(parent), image, owner })
        };
        match self {
            Self::Branch(_) => {
                let made = launch()
                    .map_err(Into::into)
                    .and_then(|dest| dest.branch(snapshot.state.resume()?, snapshot.source));
                let name = made.as_ref().map(|(_, outside)| outside.host.source.endpoint.name());
                tell(client, name).inspect_err(|_| {
                    if let Ok((_, outside)) = &made
                        && let Some(Recording { prefix: Some(prefix), .. }) = &outside.recording
                    {
                        let _ = std::fs::remove_file(&prefix.name);
                    }
                })?;
                drop(named);
                let (vm, outside) = made?;
                serve(vm, outside).map(exit_before_teardown)
            }
            Self::Snapshot => {
                let made =
                    launch().and_then(|dest| dest.bind(&snapshot.source.header.image, None, &[]));
                tell(client, made.as_ref().map(Endpoint::name))?;
                drop(named);
                serve_snapshot(snapshot, made?)
            }
            Self::Checkpoint(name) => {
                drop(named);
                let written = write_checkpoint(&snapshot, &name);
                tell(client, written.as_deref())?;
                written.map(drop)
            }
        }
    }
}

/// A forked child's answer to a checkpoint request: `snapshot`,
/// pointing at its journal and its index there, written to a new file
/// beside it, `<journal>.checkpoints/<name>`, its owner's alone; its path
/// returned once it is there. Written with no name (O_TMPFILE) and named
/// once whole, never over a file there: whoever dies midway, no reader
/// (`pbox load <journal> --at <index>`, a restore mapping it) finds one cut short. Only a
/// recorded environment has one.
fn write_checkpoint(snapshot: &Snapshot, name: &[u8]) -> Result<String, Box<dyn Error>> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let Snapshot { state, source } = snapshot;
    let journal = source.journal.as_ref().ok_or("only a recorded environment has a checkpoint")?;
    let name = std::str::from_utf8(name)?;
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(format!("{name:?}: a checkpoint's name is a file name").into());
    }
    let directory = Path::new(&journal.name).with_added_extension("checkpoints");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&directory)?;
    let path = directory.join(name).into_os_string().into_string().unwrap();
    let to = CString::new(path.as_str())?;
    let taken = |e: io::Error| format!("{path}: {e} (a checkpoint is written to a new name)");
    // A name taken is refused before the write, too, which may take long;
    // the link refuses one taken meanwhile.
    if Path::new(&path).symlink_metadata().is_ok() {
        return Err(taken(io::ErrorKind::AlreadyExists.into()).into());
    }
    let nameless =
        File::options().write(true).custom_flags(libc::O_TMPFILE).mode(0o600).open(&directory);
    let mut out = nameless.map_err(|e| format!("{}: {e}", directory.display()))?;
    checkpoint::write(&mut out, &source.header, journal, source.index, state)?;
    // Its fd's link in /proc, followed, names the file itself.
    let from = CString::new(format!("/proc/self/fd/{}", out.as_raw_fd()))?;
    let here = libc::AT_FDCWD;
    // SAFETY: both are NUL-terminated paths that outlive the call.
    let linked =
        unsafe { libc::linkat(here, from.as_ptr(), here, to.as_ptr(), libc::AT_SYMLINK_FOLLOW) };
    if linked != 0 {
        return Err(taken(io::Error::last_os_error()).into());
    }
    Ok(path)
}

/// A new server's identity and the resources it inherits from its source.
pub(super) struct Launch {
    pub path: PathBuf,
    pub parent: Option<Parent>,
    pub owner: Option<OwnedFd>,
    pub image: String,
}

impl Launch {
    pub fn bind(
        self,
        hex: &str,
        addr: Option<Ipv4Addr>,
        unreachable: &[String],
    ) -> io::Result<Endpoint> {
        let listener =
            listen_with_record(&self.path, &self.image, hex, self.parent, addr, unreachable)?;
        Ok(Endpoint::new(listener, self.path, self.owner, self.image))
    }

    /// Bind the branch's listeners and continue its recording.
    pub fn branch(self, vm: Vm, source: BranchState) -> Result<(Vm, Outside), Box<dyn Error>> {
        let BranchState { header, journal, index, console, listeners } = source;
        let mut net = Net::default();
        let (held, unreachable) = listen_again(&mut net, header.publish.then_some(listeners));
        let mut server = self.bind(&header.image, net.listen_at, &unreachable)?.live(console)?;
        server.held = held;
        server.index = index;
        let live = Live { source: server, net };
        let recording = if let Some(parent) = journal {
            let name = live.source.endpoint.name();
            let path = journal::branch_path(parent.name.as_ref(), name);
            let name = path.into_os_string().into_string().unwrap();
            Some(Recording::branch(private_file(&name)?, name, parent, index)?)
        } else {
            None
        };
        let outside = Recorder { host: live, header, recording };
        Ok((vm, outside))
    }
}

/// A copy's `listeners`, if any, the host's again at an address of its
/// own, each on its channel at its port, so the guest sees no change; the
/// socket that holds the address returned (`Server::held`). One the host
/// can't take there is the guest's alone (`network.md`), so a branch never
/// fails for a port; returned, why each is (`Listing::unreachable`).
fn listen_again(
    net: &mut Net,
    listeners: Option<Vec<(u32, u16)>>,
) -> (Option<UdpSocket>, Vec<String>) {
    let Some(listeners) = listeners else { return (None, Vec::new()) };
    let unreachable =
        |port: u16, why: String| format!("port {port} isn't reachable in the copy: {why}");
    let (address, socket) = match reserve_address() {
        Ok((address, socket)) => (address, socket),
        Err(e) => {
            let why = listeners.iter().map(|&(_, port)| unreachable(port, e.to_string()));
            return (None, why.collect());
        }
    };
    net.listen_at = Some(address);
    let mut lost = Vec::new();
    for (channel, port) in listeners {
        if let Err(e) = net.listen(channel, port) {
            let why = io::Error::from_raw_os_error(-e as i32);
            lost.push(unreachable(port, format!("{address}: {why}")));
        }
    }
    (Some(socket), lost)
}

/// A forked child's answer to `client`: what it `made`, by name, or why it
/// failed. In one write, as a batch's children answer on one connection,
/// which ends once each has let go of it.
fn tell(mut client: UnixStream, made: Result<&str, &impl Display>) -> io::Result<()> {
    let answer = match made {
        Ok(name) => message(reply::MADE, name.as_bytes()),
        Err(e) => message(reply::STDERR, e.to_string().as_bytes()),
    };
    client.write_all(&answer)
}

/// A snapshot's process: it holds `snapshot` (guest RAM and the disk,
/// shared copy-on-write with the environment, and no KVM VM) and serves
/// its API socket with `server`: `b` makes a new environment from it, `c`
/// writes its checkpoint, and `s` ends it, each but the last in a child,
/// so the snapshot stays for the next. It has no journal of its own: each
/// copy's is a branch of the snapshot's (`Launch::branch`), so a snapshot costs
/// the same whatever the journal's size.
pub(super) fn serve_snapshot(snapshot: Snapshot, server: Endpoint) -> Result<(), Box<dyn Error>> {
    // As `serve`'s (a restore's or a replay's snapshot never ran it).
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    let poll = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let owner = server.owner.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let mut fds = [poll(server.listener.as_raw_fd()), poll(owner)];
    loop {
        // SAFETY: both entries are writable. poll ignores a negative fd.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            continue; // a signal cut the wait short
        }
        if fds[1].revents != 0 {
            return Ok(()); // its socket removed with `server`, as a stop's
        }
        let Ok(next) = accept_request(&server.listener, Vec::new()) else {
            // Out of fds (EMFILE): the client waits, and the listener is
            // still readable, so a pause before the next try, not a spin.
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        };
        // A client gone: the snapshot stays for the next.
        let Some((mut client, request)) = next else { continue };
        let op = match request {
            ClientRequest::Exec(_) | ClientRequest::State(StateOp::Snapshot) => {
                let _ = client.write_all(&message(reply::FROZEN, b"the source is a snapshot"));
                continue;
            }
            ClientRequest::State(op) => op,
            ClientRequest::Stop => {
                // Our memory freed and socket removed before `client` is
                // told.
                drop(snapshot);
                drop(server);
                let _ = client.write_all(&message(reply::STOPPED, &[]));
                return Ok(());
            }
        };
        if op.fork_copies() {
            exit(op.run(snapshot, server, client, None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// A copy listens again on its original's listeners' ports at a free
    /// address of its own; a port the host can't take there is the guest's
    /// alone, why returned.
    #[test]
    fn a_copy_listens_again_at_its_own_address() {
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut net = Net::default();
        let (_held, why) = listen_again(&mut net, Some(vec![(5, port)]));
        assert!(why.is_empty());
        assert_eq!(net.listeners(), [(5, port)]);
        let at = net.listen_at.expect("an address");
        TcpStream::connect((at, port)).expect("listening there");
        let taken = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let mut net = Net::default();
        let (_held, why) = listen_again(&mut net, Some(vec![(5, port)]));
        let said = format!("port {port} isn't reachable in the copy: 127.");
        assert!(why.len() == 1 && why[0].starts_with(&said), "{why:?}");
        assert!(net.listeners().is_empty(), "the guest's alone");
        assert!(net.listen_at.is_some(), "its address kept");
    }
}
