//! A live environment's copies, each in a forked child of its server: a
//! branch, which serves a VM of its own (`branch_child`), and a snapshot,
//! which keeps a paused VM to branch and checkpoint (`serve_snapshot`).

use super::address::{Held, free_address};
use super::list::{Parent, listen_with_record};
use super::protocol::{Ask, message, reply};
use super::serve::{Served, epoll, exit, exit_before_teardown, next_ask, serve, waits};
use super::{is_readable, name_of, private_file, random_hex};
use crate::checkpoint;
use picobox_vmm::live::Net;
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::mem;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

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

/// A snapshot's forked child's answer to a checkpoint ask: the snapshot,
/// pointing at `host`'s journal and its index there, written to a new file
/// beside it, `<journal>.<name>.checkpoint`, its owner's alone; `TAKEN` and
/// its path to `client` once the file is made, `WRITTEN` once it is whole.
/// Only a recorded environment has one, and a name is written once;
/// refused or failed, `client` hears why (`STDERR`) and removes the file
/// `TAKEN` named, as it does whenever no `WRITTEN` comes.
fn write_checkpoint(
    snapshot: &picobox_vmm::VmState,
    host: &Served,
    client: &mut UnixStream,
    name: &[u8],
) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::OpenOptionsExt;
    let journal = host.journal.as_ref().ok_or("only a recorded environment has a checkpoint")?;
    let name = std::str::from_utf8(name)?;
    if name.is_empty() || name.contains('/') {
        return Err(format!("{name:?}: a checkpoint's name is a file name").into());
    }
    let path = format!("{}.{name}.checkpoint", journal.name);
    let new = File::options().write(true).create_new(true).mode(0o600).open(&path);
    let exists = |e: io::Error| format!("{path}: {e} (a checkpoint is written to a new name)");
    let mut out = new.map_err(exists)?;
    client.write_all(&message(reply::TAKEN, path.as_bytes()))?;
    checkpoint::write(&mut out, &host.header, journal, host.host.source.index, snapshot)?;
    Ok(client.write_all(&message(reply::WRITTEN, &[]))?)
}

/// In a forked child, first: the parent's socket is not ours to remove
/// (until `own` gives us one), nor its VM's sockets ours to use (closed: a
/// call on a channel dialed before is ECONNRESET in the copy; listeners are
/// kept to listen on again, `branch_child`). Returns a new API socket's
/// path beside the parent's, `<name>.<kind>`, and the copy's source for its
/// record (`write_record`): the parent's name and index.
fn disown(host: &mut Served, kind: &str) -> io::Result<(PathBuf, Parent)> {
    let live = &mut host.host;
    let theirs = live.source.path.take().expect("the parent's socket");
    let parent = Parent { name: name_of(&theirs).to_owned(), index: live.source.index };
    // Its listeners if at an address (a snapshot's, at none, kept as
    // they are), to listen on again at one of its own.
    if live.net.listen_at.is_some() {
        live.source.held = Held::Pending(live.net.listeners());
    }
    live.net = Net::default();
    Ok((theirs.with_file_name(format!("{}.{kind}", random_hex(6)?)), parent))
}

/// A forked child's copy: `snapshot` a VM again, serving a new socket,
/// `<name>.sock`, until it is stopped, its original's listeners the
/// host's again at an address of its own (`listen_again`).
pub(super) fn branch_child(
    snapshot: picobox_vmm::VmState,
    mut host: Served,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let (path, parent) = disown(&mut host, "sock")?;
    let live = &mut host.host;
    let unreachable = listen_again(&mut live.net, &mut live.source.held);
    let vm = snapshot.resume()?;
    // Its own, not interleaved with the original's.
    let console = path.with_extension("console");
    own(&mut host, path, client, parent, &unreachable)?;
    let server = &mut host.host.source;
    if server.console.is_some() {
        server.console = Some(File::create(console)?);
    }
    serve(vm, host).map(exit_before_teardown)
}

/// A copy's listeners (`Held::Pending`), if any, the host's again at an
/// address of its own, each on its channel at its port, so the guest sees
/// no change. One the host can't take there is the guest's alone
/// (`network.md`), so a branch never fails for a port; returned, why each
/// is (`Listing::unreachable`).
fn listen_again(net: &mut Net, held: &mut Held) -> Vec<String> {
    let Held::Pending(listeners) = mem::take(held) else { return Vec::new() };
    let unreachable =
        |port: u16, why: String| format!("port {port} isn't reachable in the copy: {why}");
    let (address, socket) = match free_address() {
        Ok((address, socket)) => (address, socket),
        Err(e) => {
            return listeners.iter().map(|&(_, port)| unreachable(port, e.to_string())).collect();
        }
    };
    *held = Held::at(net, (address, socket));
    let mut lost = Vec::new();
    for (channel, port) in listeners {
        if let Err(e) = net.listen(channel, port) {
            let why = io::Error::from_raw_os_error(-e as i32);
            lost.push(unreachable(port, format!("{address}: {why}")));
        }
    }
    lost
}

/// In a new copy or snapshot (after `disown`): serve at `path`, a new
/// socket, journaling (a copy of a recorded run) to `<journal>.<name>`, a
/// branch of `host`'s journal as far as it is; then answer `client` with
/// the name, `path`'s stem. Its record (`write_record`) names `parent` and
/// its listeners `unreachable` on the host. The journal is written once
/// the socket is ours, so a copy that fails before it serves leaves none.
fn own(
    host: &mut Served,
    path: PathBuf,
    mut client: UnixStream,
    parent: Parent,
    unreachable: &[String],
) -> io::Result<()> {
    let name = path.file_stem().unwrap().to_string_lossy().into_owned();
    // A snapshot, `.snap`, runs nothing: its journal stays its original's.
    let copy = path.extension() == Some("sock".as_ref());
    let addr = host.host.net.listen_at;
    let server = &mut host.host.source;
    let source = Some(parent.clone());
    server.listener = listen_with_record(&path, &server.image, source, addr, unreachable)?;
    server.path = Some(path); // its socket's, which it removes from here on
    server.wait = waits(&server.listener, server.owner.as_ref())?;
    server.command_wait = epoll(&[], 0)?;
    if copy && let Some(original) = &host.journal {
        let journal = format!("{}.{name}", original.name);
        host.branch(Box::new(private_file(&journal)?), journal)?;
    }
    // A line each: a batch's copies answer on the one connection.
    let _ = client.write_all(format!("{name}\n").as_bytes());
    host.host.source.named = None; // the parent's VM runs again
    Ok(())
}

/// A snapshot of an environment (`pbox snapshot`), in its forked child:
/// it serves `<name>.snap` beside the environment's API socket (`serve_snapshot`).
pub(super) fn snapshot_child(
    snapshot: picobox_vmm::VmState,
    mut host: Served,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let (path, parent) = disown(&mut host, "snap")?;
    own(&mut host, path, client, parent, &[])?;
    serve_snapshot(snapshot, host)
}

/// A snapshot's process: it holds `snapshot` (guest RAM and the disk,
/// shared copy-on-write with the environment, and no KVM VM) and serves
/// its API socket: `b` makes a new environment from it, `c` writes its
/// checkpoint, and `s` ends it, each but the last in a child, so the
/// snapshot stays for the next. It has no journal of its own: each copy's
/// is a branch of `host`'s (`own`), so a snapshot costs the same whatever
/// the journal's size.
pub(super) fn serve_snapshot(
    snapshot: picobox_vmm::VmState,
    host: Served,
) -> Result<(), Box<dyn Error>> {
    // As `serve`'s (a restore's or a replay's snapshot never ran it).
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    loop {
        let server = &host.host.source;
        if !is_readable(server.wait.as_raw_fd(), -1) {
            continue; // a signal cut the wait short
        }
        if server.is_orphaned() {
            return Ok(()); // its socket removed with `host`, as a stop's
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
                    // `host` never dropped (`exit` runs no destructors):
                    // its socket and journal are the snapshot's.
                    let written = write_checkpoint(&snapshot, &host, &mut client, &name);
                    if let Err(e) = &written {
                        let why = e.to_string();
                        let _ = client.write_all(&message(reply::STDERR, why.as_bytes()));
                    }
                    exit(written)
                }
                continue;
            }
            Ask::Stop => {
                // Our memory freed and socket removed before `client` is
                // told.
                drop(snapshot);
                drop(host);
                let _ = client.write_all(&message(reply::STOPPED, &[]));
                return Ok(());
            }
            Ask::Exec(_) | Ask::Snapshot => continue,
        };
        if forked(copies) {
            exit(branch_child(snapshot, host, client))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    /// A copy listens again on its original's listeners' ports at a free
    /// address of its own; a port the host can't take there is the guest's
    /// alone, why returned.
    #[test]
    fn a_copy_listens_again_at_its_own_address() {
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut net = Net::default();
        let mut held = Held::Pending(vec![(5, port)]);
        assert!(listen_again(&mut net, &mut held).is_empty());
        assert_eq!(net.listeners(), [(5, port)]);
        let at = net.listen_at.expect("an address");
        TcpStream::connect((at, port)).expect("listening there");
        let taken = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let mut net = Net::default();
        let mut held = Held::Pending(vec![(5, port)]);
        let why = listen_again(&mut net, &mut held);
        let said = format!("port {port} isn't reachable in the copy: 127.");
        assert!(why.len() == 1 && why[0].starts_with(&said), "{why:?}");
        assert!(net.listeners().is_empty(), "the guest's alone");
        assert!(net.listen_at.is_some(), "its address kept");
    }
}
