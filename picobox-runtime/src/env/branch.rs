//! Branches of an environment or a snapshot, each in a forked child of its
//! server, which serves a VM of its own (`branch`). A snapshot is a branch
//! kept paused rather than run, to branch and checkpoint (`serve_snapshot`).

use super::address::{free_address, hold};
use super::list::{Parent, listen_with_record};
use super::protocol::{Ask, message, reply};
use super::serve::{Outside, Server, epoll, exit, exit_before_teardown, next_ask, serve, waits};
use super::{is_readable, name_of, private_file, random_hex};
use crate::checkpoint;
use crate::journal::{Header, Prefix};
use crate::record::Recorder;
use picobox_vmm::live::{Live, Net};
use picobox_vmm::{Vm, VmState};
use std::error::Error;
use std::ffi::CString;
use std::fmt::Display;
use std::fs::File;
use std::io::{self, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// A paused VM as a snapshot keeps it, a checkpoint file's contents in
/// memory (`checkpoint.rs`), and what its branches listen at.
pub(super) struct Snapshot {
    pub(super) state: VmState,
    /// The run from boot, and its journal as far as the VM had gone (none
    /// for a run recorded to no file), each branch's journal a branch of it.
    pub(super) header: Header,
    pub(super) journal: Option<Prefix>,
    /// The responses the VM had been given: the index there.
    pub(super) index: u64,
    /// Its guest's listeners, each its channel and port, which a branch
    /// listens on again at an address of its own (`listen_again`); none
    /// for an environment at no address (`--no-publish`, or a copy that
    /// found none free), whose branches' servers are their own.
    pub(super) listeners: Option<Vec<(u32, u16)>>,
}

impl Snapshot {
    /// A live environment's, its VM paused in `state`, in a forked child,
    /// and the server it is a copy of. Its VM's sockets are closed here (a
    /// call on a channel dialed before is ECONNRESET in a copy), and its
    /// address let go.
    pub(super) fn of(state: VmState, outside: Outside) -> (Snapshot, Server) {
        let Recorder { host: live, header, journal, .. } = outside;
        let Live { source: mut server, net, .. } = live;
        let listeners = net.listen_at.is_some().then(|| net.listeners());
        server.held = None;
        let snapshot = Snapshot { state, header, journal, index: server.index, listeners };
        (snapshot, server)
    }
}

/// Fork `copies` children: true in each, to answer and exit, never into
/// our code with our socket to remove; false in the parent, once they are
/// or one fails (the client hears fewer names than it asked for).
pub(super) fn forked(copies: u32) -> bool {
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

/// A snapshot's forked child's answer to a checkpoint ask: `snapshot`,
/// pointing at its journal and its index there, written to a new file
/// beside it, `<journal>.<name>.checkpoint`, its owner's alone; its path
/// returned once it is there. Written with no name (O_TMPFILE) and named
/// once whole, never over a file there: whoever dies midway, no reader
/// (`pbox replay --at`, a restore mapping it) finds one cut short. Only a
/// recorded environment has one.
fn write_checkpoint(snapshot: &Snapshot, name: &[u8]) -> Result<String, Box<dyn Error>> {
    use std::os::unix::fs::OpenOptionsExt;
    let journal =
        snapshot.journal.as_ref().ok_or("only a recorded environment has a checkpoint")?;
    let name = std::str::from_utf8(name)?;
    if name.is_empty() || name.contains('/') {
        return Err(format!("{name:?}: a checkpoint's name is a file name").into());
    }
    let path = format!("{}.{name}.checkpoint", journal.name);
    let to = CString::new(path.as_str())?;
    let taken = |e: io::Error| format!("{path}: {e} (a checkpoint is written to a new name)");
    // A name taken is refused before the write, too, which may take long;
    // the link refuses one taken meanwhile.
    if Path::new(&path).symlink_metadata().is_ok() {
        return Err(taken(io::ErrorKind::AlreadyExists.into()).into());
    }
    let dir = Path::new(&path).parent().expect("a journal's full path");
    let nameless = File::options().write(true).custom_flags(libc::O_TMPFILE).mode(0o600).open(dir);
    let mut out = nameless.map_err(|e| format!("{}: {e}", dir.display()))?;
    checkpoint::write(&mut out, &snapshot.header, journal, snapshot.index, &snapshot.state)?;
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

/// In a forked child, first: the parent's socket is not ours to remove
/// (until `own` gives us one). Returns a new API socket's path beside the
/// parent's, `<name>.<kind>`, and the copy's source for its record
/// (`write_record`): the parent's name and the snapshot's `index`.
fn disown(server: &mut Server, index: u64, kind: &str) -> io::Result<(PathBuf, Parent)> {
    let theirs = server.path.take().expect("the parent's socket");
    let parent = Parent { name: name_of(&theirs).to_owned(), index };
    Ok((theirs.with_file_name(format!("{}.{kind}", random_hex(6)?)), parent))
}

/// A forked child's copy of `snapshot`, its VM again, serving a new
/// socket, `<name>.sock`, beside `server`'s, until it is stopped; its
/// listeners the host's again at an address of its own (`listen_again`),
/// and journaling (a copy of a recorded run) to `<journal>.<name>`, a
/// branch of the snapshot's journal. The journal is written once the
/// socket is ours, so a copy that fails before it serves leaves none.
pub(super) fn branch(
    snapshot: Snapshot,
    mut server: Server,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let named = server.named.take();
    let made = set_up(snapshot, server);
    tell(client, made.as_ref().map(|(name, ..)| name.as_str()));
    drop(named); // the original's VM runs on
    let (_, vm, outside) = made?;
    serve(vm, outside).map(exit_before_teardown)
}

/// `branch`'s copy, ready to serve: its name, its VM, and what that
/// answers to.
fn set_up(snapshot: Snapshot, mut server: Server) -> Result<(String, Vm, Outside), Box<dyn Error>> {
    let Snapshot { state, header, journal, index, listeners } = snapshot;
    let (path, parent) = disown(&mut server, index, "sock")?;
    let mut net = Net::default();
    let (held, unreachable) = listen_again(&mut net, listeners);
    server.held = held;
    let vm = state.resume()?;
    let console = path.with_extension("console");
    let name = own(&mut server, path, parent, net.listen_at, &unreachable)?;
    server.index = index;
    if server.console.is_some() {
        // Its own, not interleaved with the original's.
        server.console = Some(File::create(console)?);
    }
    let mut live = Live::new(server);
    live.net = net;
    let mut outside: Outside = Recorder { host: live, out: Box::new(io::sink()), header, journal };
    if let Some(original) = &outside.journal {
        let journal = format!("{}.{name}", original.name);
        outside.branch(Box::new(private_file(&journal)?), journal)?;
    }
    Ok((name, vm, outside))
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
    let (address, socket) = match free_address() {
        Ok((address, socket)) => (address, socket),
        Err(e) => {
            let why = listeners.iter().map(|&(_, port)| unreachable(port, e.to_string()));
            return (None, why.collect());
        }
    };
    let held = Some(hold(net, (address, socket)));
    let mut lost = Vec::new();
    for (channel, port) in listeners {
        if let Err(e) = net.listen(channel, port) {
            let why = io::Error::from_raw_os_error(-e as i32);
            lost.push(unreachable(port, format!("{address}: {why}")));
        }
    }
    (held, lost)
}

/// In a new copy or snapshot (after `disown`): `server` serves at `path`,
/// a new socket, its record (`write_record`) naming `parent`, its address
/// `addr`, and its listeners `unreachable` on the host. Returns its name,
/// `path`'s stem.
fn own(
    server: &mut Server,
    path: PathBuf,
    parent: Parent,
    addr: Option<Ipv4Addr>,
    unreachable: &[String],
) -> io::Result<String> {
    let name = path.file_stem().unwrap().to_string_lossy().into_owned();
    let source = Some(parent);
    server.listener = listen_with_record(&path, &server.image, source, addr, unreachable)?;
    server.path = Some(path); // its socket's, which it removes from here on
    server.wait = waits(&server.listener, server.owner.as_ref())?;
    server.command_wait = epoll(&[], 0)?;
    Ok(name)
}

/// A forked child's answer to `client`: what it `made`, by name, or why it
/// failed. In one write, as a batch's children answer on one connection,
/// which ends once each has let go of it.
fn tell(mut client: UnixStream, made: Result<&str, &impl Display>) {
    let answer = match made {
        Ok(name) => message(reply::MADE, name.as_bytes()),
        Err(e) => message(reply::STDERR, e.to_string().as_bytes()),
    };
    let _ = client.write_all(&answer);
}

/// A snapshot of an environment (`pbox snapshot`), in its forked child:
/// it serves `<name>.snap` beside the environment's API socket (`serve_snapshot`).
pub(super) fn snapshot_child(
    snapshot: Snapshot,
    mut server: Server,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let made = disown(&mut server, snapshot.index, "snap")
        .and_then(|(path, parent)| own(&mut server, path, parent, None, &[]));
    tell(client, made.as_deref());
    made?;
    drop(server.named.take());
    serve_snapshot(snapshot, server)
}

/// A snapshot's process: it holds `snapshot` (guest RAM and the disk,
/// shared copy-on-write with the environment, and no KVM VM) and serves
/// its API socket with `server`: `b` makes a new environment from it, `c`
/// writes its checkpoint, and `s` ends it, each but the last in a child,
/// so the snapshot stays for the next. It has no journal of its own: each
/// copy's is a branch of the snapshot's (`branch`), so a snapshot costs
/// the same whatever the journal's size.
pub(super) fn serve_snapshot(snapshot: Snapshot, server: Server) -> Result<(), Box<dyn Error>> {
    // As `serve`'s (a restore's or a replay's snapshot never ran it).
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    loop {
        if !is_readable(server.wait.as_raw_fd(), -1) {
            continue; // a signal cut the wait short
        }
        if server.is_orphaned() {
            return Ok(()); // its socket removed with `server`, as a stop's
        }
        let Ok(next) = next_ask(&server.listener) else {
            // Out of fds (EMFILE): the client waits, and the listener is
            // still readable, so a pause before the next try, not a spin.
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        };
        // A client gone: the snapshot stays for the next.
        let Some((mut client, ask)) = next else { continue };
        let copies = match ask {
            Ask::Branch(copies) => copies,
            Ask::Checkpoint(name) => {
                if forked(1) {
                    // `server` never dropped (`exit` runs no destructors):
                    // its socket is the snapshot's.
                    let written = write_checkpoint(&snapshot, &name);
                    tell(client, written.as_deref());
                    exit(written.map(drop))
                }
                continue;
            }
            Ask::Stop => {
                // Our memory freed and socket removed before `client` is
                // told.
                drop(snapshot);
                drop(server);
                let _ = client.write_all(&message(reply::STOPPED, &[]));
                return Ok(());
            }
            Ask::Exec(_) | Ask::Snapshot => continue,
        };
        if forked(copies) {
            exit(branch(snapshot, server, client))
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
