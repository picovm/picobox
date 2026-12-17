//! The server of a live environment's API socket, and its forked
//! children's: a copy's, a snapshot's, and a checkpoint's.

use super::list::{Parent, listen_with_record, remove_with_record};
use super::protocol::{self, Ask, message, read_message, reply, request};
use super::{is_readable, name_of, private_file, random_hex};
use crate::checkpoint;
use crate::counts::{self, Counts, TimedCounter};
use crate::record::Recorder;
use picobox_abi::Channel;
use picobox_abi::control::{HEAD, MOST_STDIN, SIGNAL, STDIN, payload_len};
use picobox_vmm::live::{HostIo, Input, Live, Net, epoll_of};
use picobox_vmm::{Ran, Vm};
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process;
use std::time::Duration;

/// A forked child's answer to a client's ask of a paused VM: a copy's
/// (`branch_child`) or a snapshot's (`snapshot_child`).
type Answer = fn(picobox_vmm::VmState, Served, UnixStream) -> Result<(), Box<dyn Error>>;

/// The host side of a live environment: commands from clients become the
/// VM's stdin, and its output goes back to the client that asked.
pub struct Server {
    listener: UnixListener,
    /// The API socket's path, removed when the environment is gone;
    /// none in a forked child until it owns one (`disown`, `own`).
    path: Option<PathBuf>,
    /// The messages the guest is given, and how far it has read them: an
    /// offset, so a long message is copied out once, not moved up by each
    /// read.
    request: Vec<u8>,
    given: usize,
    /// What came from the command's client and is no whole message yet.
    from_client: Vec<u8>,
    /// What a read of the client takes, kept so that no call zeroes one.
    chunk: Vec<u8>,
    /// The command running, if one is, and its client.
    command: Command,
    asked: Option<Asked>,
    /// The kernel's console, with `--console`: `<name>.console` beside the API socket.
    console: Option<File>,
    /// The responses the VM has been given, its journal's (`--at`'s)
    /// index: a copy's goes on from its original's, as its journal does.
    pub(super) index: u64,
    /// With an owner (`Options::owner`), a pidfd of the process that
    /// started it (a copy inherits its original's): readable once the owner
    /// has ended, and then the server ends too.
    owner: Option<OwnedFd>,
    /// What its idle wait polls (`stdin_fd`): an epoll of the listener and
    /// the owner's pidfd (`waits`).
    wait: OwnedFd,
    /// What a command's wait polls: one epoll, kept across commands,
    /// holding the running command's client alone (`watch`), so an exec
    /// opens no fd. Empty once its client is let go.
    command_wait: OwnedFd,
    /// Its image, as its record names it (`write_record`), which its copies'
    /// name too.
    image: String,
    /// What keeps its listeners' place on the host, beside its VM's
    /// address (`Net::listen_at`).
    pub held: Held,
    /// In a forked child until its name is sent: closed then, which the
    /// parent waits for before its VM runs again (`serve`).
    named: Option<io::PipeWriter>,
}

/// Where the addresses environments are given start: past 127.0.0.0/24
/// and the tests' (127.0.9.9).
const FIRST_FREE: Ipv4Addr = Ipv4Addr::new(127, 0, 81, 1);

/// The port of an address's that holds it (a guest's listeners are TCP).
const HOLDING_PORT: u16 = 65535;

/// `pbox run -d --publish`'s address held for one environment: in 127/8,
/// not in 127.0.0.0/24 (the host's services, a guest's gateway, and
/// systemd-resolved's 127.0.0.53), and no other live environment's. A UDP
/// socket bound at its `HOLDING_PORT` holds it until the environment's
/// process ends: the address and its socket.
pub(super) fn hold_address(address: Ipv4Addr) -> io::Result<(Ipv4Addr, UdpSocket)> {
    let [a, b, c, _] = address.octets();
    if a != 127 || (b, c) == (0, 0) {
        let why = format!("--publish {address}: not in 127/8 outside 127.0.0.0/24");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    let taken = |_| io::Error::other(format!("--publish {address}: another environment's"));
    Ok((address, UdpSocket::bind((address, HOLDING_PORT)).map_err(taken)?))
}

/// Past the addresses environments are given (beyond it, only
/// `--publish`'s), so a socket on the host holding port 65535 at every
/// address fails a start soon.
const PAST_FREE: Ipv4Addr = Ipv4Addr::new(127, 1, 0, 0);

/// A free address from `FIRST_FREE` to `PAST_FREE`, held as
/// `hold_address` holds one: the first that no live environment holds,
/// tried from one this process's pid picks and around. Pids grow, so that
/// one is after the last taken, and a start or a copy tries about one bind,
/// not one for each environment listening.
pub(super) fn free_address() -> io::Result<(Ipv4Addr, UdpSocket)> {
    let (first, past) = (u32::from(FIRST_FREE), u32::from(PAST_FREE));
    let start = process::id() % (past - first);
    for n in (start..past - first).chain(0..start) {
        let address = Ipv4Addr::from(first + n);
        match UdpSocket::bind((address, HOLDING_PORT)) {
            Ok(held) => return Ok((address, held)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {} // another's
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(format!("no free address from {FIRST_FREE} to {PAST_FREE}")))
}

/// What an environment keeps of its listeners' place on the host.
#[derive(Default)]
pub enum Held {
    /// No address (`--no-publish`, or a copy that found none free): its
    /// servers are its own.
    #[default]
    Nothing,
    /// The socket holding its address, `Net::listen_at`, for it alone
    /// (`hold_address`). Whether it has an address is `listen_at`'s to
    /// say: a test's VM has one with nothing holding it.
    Address(UdpSocket),
    /// No address yet: a snapshot's, or a copy's until it has one of its
    /// own, where it listens again on each of these channels at its port,
    /// as its original did (`listen_again`).
    Pending(Vec<(u32, u16)>),
}

impl Held {
    /// `address`, held by `socket`, where `net`'s listeners are: the one
    /// place an environment's address and what holds it are set.
    pub(super) fn at(net: &mut Net, (address, socket): (Ipv4Addr, UdpSocket)) -> Held {
        net.listen_at = Some(address);
        Held::Address(socket)
    }
}

impl Server {
    pub fn new(
        listener: UnixListener,
        path: PathBuf,
        console: Option<File>,
        owner: Option<OwnedFd>,
        image: String,
    ) -> io::Result<Self> {
        Ok(Server {
            image,
            wait: waits(&listener, owner.as_ref())?,
            command_wait: epoll(&[], 0)?,
            owner,
            listener,
            path: Some(path),
            request: Vec::new(),
            given: 0,
            from_client: Vec::new(),
            chunk: vec![0; 1 << 16],
            command: Command::Idle,
            asked: None,
            console,
            index: 0,
            held: Held::Nothing,
            named: None,
        })
    }

    /// Whether the owner (`Options::owner`) has ended.
    fn is_orphaned(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| is_readable(owner.as_raw_fd(), 0))
    }

    /// A chunk of the command's output to its client; a client gone (timed
    /// out) has it cancelled.
    fn send(&mut self, kind: u8, bytes: &[u8]) {
        let Command::For { client, .. } = &mut self.command else { return };
        if client.write_all(&message(kind, bytes)).is_err() {
            self.cancel(false);
        }
    }

    /// `message` for the guest to read, after what it has not read yet.
    fn give(&mut self, message: &[u8]) {
        if self.given == self.request.len() {
            self.request.clear();
            self.given = 0;
        }
        self.request.extend(message);
    }

    /// The command cancelled: a SIGKILL for the guest's next read (`now`),
    /// or once it reads (its client `Gone`), its client let go.
    fn cancel(&mut self, now: bool) {
        let command = std::mem::replace(&mut self.command, Command::Idle);
        let (Command::For { .. } | Command::Gone) = command else { return };
        self.from_client.clear();
        self.command = if now { Command::Cancelled } else { Command::Gone };
        if now {
            self.give(&message(SIGNAL, &(libc::SIGKILL as u32).to_le_bytes()));
        }
    }

    /// The command's end (init's EXITED message, its i32 code), after its
    /// output: its client's answer ends. What the guest hasn't read of
    /// CONTROL is dropped.
    fn exited(&mut self, exited: &[u8]) {
        // Buffers a large stdin or EXEC grew go back to the host, not only
        // to the heap; a small command's stay, as a trim each is costly.
        let grown = self.from_client.capacity().max(self.request.capacity()) > MOST_STDIN;
        if grown {
            self.request = Vec::new();
            self.from_client = Vec::new();
            // glibc keeps freed large blocks in its heap until trimmed;
            // musl's malloc (the release's) unmaps them as they are freed.
            #[cfg(target_env = "gnu")]
            {
                // SAFETY: glibc's trim of its own free memory; nothing of ours is freed.
                unsafe { libc::malloc_trim(0) };
            }
        } else {
            self.request.clear();
            self.from_client.clear();
        }
        self.given = 0;
        let command = std::mem::replace(&mut self.command, Command::Idle);
        let code = exited.get(HEAD..).unwrap_or_default(); // the guest's bytes
        if let Command::For { mut client, counter, .. } = command {
            let counts = counter.map(|counter| Counts::read(&counter));
            let reply = protocol::exited(code, self.index, counts);
            let _ = client.write_all(&message(reply::EXITED, &reply));
        }
    }

    /// The next ask, when no command runs: a client's EXEC, its message
    /// then the guest's to read (None); else what the guest's read finds.
    fn ask(&mut self) -> io::Result<Option<Input>> {
        loop {
            if !is_readable(self.wait.as_raw_fd(), 0) {
                return Ok(Some(Input::NoneYet));
            }
            if self.is_orphaned() {
                return Ok(Some(Input::Read(0))); // end of input, as a stop's
            }
            let Ok(next) = next_ask(&self.listener) else {
                // Out of fds (EMFILE, the guest's sockets at the hard
                // limit): the client waits, and the guest runs on.
                return Ok(Some(Input::NoneYet));
            };
            let Some((client, ask)) = next else { continue };
            let (answer, copies): (Answer, u32) = match ask {
                Ask::Exec(mut payload) => {
                    // Init ignores the flag; it goes so that a counted EXEC's
                    // journal is byte for byte an uncounted one's.
                    let counted = protocol::uncounted(&mut payload);
                    // This thread is the vCPU's: the guest's counts
                    // from here until its EXITED.
                    let open = || counts::timed_counter().ok();
                    let counter = counted.then(open);
                    self.command = Command::For { client, writing: true, feeding: false, counter };
                    // Its watch failed (no memory for it): the client let
                    // go, as one cut short, and the guest runs on.
                    if self.watch(libc::EPOLL_CTL_ADD).is_err() {
                        self.command = Command::Idle;
                        continue;
                    }
                    self.give(&message(request::EXEC, &payload));
                    return Ok(None);
                }
                Ask::Stop => {
                    self.asked = Some(Asked::Stop(client));
                    return Ok(Some(Input::Read(0))); // end of input: the server exits, and the VM
                }
                Ask::Branch(copies) => (branch_child, copies),
                Ask::Snapshot => (snapshot_child, 1),
                // A snapshot's alone (`Env::checkpoint` snapshots first).
                Ask::Checkpoint(_) => continue,
            };
            // The VM stops for `answer`; it goes on waiting after.
            self.asked = Some(Asked::Pause(answer, client, copies));
            return Ok(Some(Input::Pause));
        }
    }

    /// The command's client's next message (its stdin, or a signal), the
    /// guest's to read (None), once it has come whole, a STDIN once init
    /// has taken the one before (`feeding`); else none yet. Its client hung
    /// up, or sending a message past `MOST_STDIN`, the command is killed.
    fn take_from_client(&mut self) -> io::Result<Option<Input>> {
        loop {
            let Command::For { client, writing, feeding, .. } = &mut self.command else {
                unreachable!()
            };
            if let Some(head) = self.from_client.first_chunk::<HEAD>() {
                let whole = HEAD + payload_len(head);
                if whole > HEAD + MOST_STDIN {
                    self.cancel(true);
                    return Ok(None);
                }
                let stdin = head[0] == STDIN;
                if self.from_client.len() >= whole && !(stdin && *feeding) {
                    *feeding |= stdin;
                    self.watch(libc::EPOLL_CTL_MOD)?;
                    let message: Vec<u8> = self.from_client.drain(..whole).collect();
                    self.give(&message);
                    return Ok(None);
                }
            }
            if !is_readable(self.command_wait.as_raw_fd(), 0) {
                return Ok(Some(Input::NoneYet));
            }
            // Watched for its hangup alone (`watch`): it hung up.
            if !*writing || *feeding {
                self.cancel(true);
                return Ok(None);
            }
            match client.read(&mut self.chunk) {
                // Its writing ended, and its command's input with it, as an
                // empty STDIN would end it; mid-message, the command is
                // killed, as no more of that message can come.
                Ok(0) => {
                    *writing = false;
                    if !self.from_client.is_empty() {
                        self.cancel(true);
                        return Ok(None);
                    }
                    self.from_client.extend(message(STDIN, &[]));
                    self.watch(libc::EPOLL_CTL_MOD)?;
                }
                Ok(n) => self.from_client.extend(&self.chunk[..n]),
                Err(_) => {
                    self.cancel(true);
                    return Ok(None);
                }
            }
        }
    }

    /// Init has taken the STDIN it was given (its empty STDIN back): the
    /// client's next may go.
    fn taken(&mut self) -> io::Result<()> {
        if let Command::For { feeding, .. } = &mut self.command {
            *feeding = false;
        }
        self.watch(libc::EPOLL_CTL_MOD)
    }

    /// The command's client added to `command_wait`, or its entry changed
    /// (`op`): watched for more while it writes and init can take more
    /// (EPOLLIN), else for its hangup alone.
    fn watch(&self, op: i32) -> io::Result<()> {
        let Command::For { client, writing, feeding, .. } = &self.command else { return Ok(()) };
        let events = if *writing && !*feeding { libc::EPOLLIN as u32 } else { 0 };
        let mut event = libc::epoll_event { events, u64: 0 };
        let (epoll, fd) = (self.command_wait.as_raw_fd(), client.as_raw_fd());
        // SAFETY: the kernel reads `event`.
        if unsafe { libc::epoll_ctl(epoll, op, fd, &mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// What a client asked that its server answers once the VM has stopped.
enum Asked {
    /// A stop: the client told `STOPPED` once the journal is whole.
    Stop(UnixStream),
    /// A pause for a branch or a snapshot: the copy's answer to the
    /// client, and how many copies it asked for.
    Pause(Answer, UnixStream, u32),
}

/// How long a server waits on each read of a client's ask: the VM waits
/// with it, so a client stopped between its connect and its message (a
/// harness paused, a process killed by SIGSTOP) is let go after it.
const ASK_WITHIN: Duration = Duration::from_secs(10);

/// The next client on `listener`, and its ask, read whole: an error for
/// none taken (EMFILE), none for one gone, its ask cut short or late
/// (`ASK_WITHIN`), or an ask no server takes.
fn next_ask(listener: &UnixListener) -> io::Result<Option<(UnixStream, Ask)>> {
    let (mut client, _) = listener.accept()?;
    client.set_read_timeout(Some(ASK_WITHIN))?;
    let Ok((kind, payload)) = read_message(&mut client) else { return Ok(None) };
    let Some(ask) = Ask::read(kind, payload) else { return Ok(None) };
    if let Ask::Stop = ask {
        let _ = client.write_all(&message(reply::TAKEN, &[]));
    }
    Ok(Some((client, ask)))
}

/// The command a live environment runs, if any, as its server sees it.
/// Its client is watched (`command_wait`) for more while it is `writing`
/// and init isn't `feeding`, else for its hangup, which kills the command.
enum Command {
    Idle,
    /// Running, for `client`; `feeding`: init holds a STDIN of its client's
    /// not yet taken, and its next waits (init's flow control).
    /// `counter`: with `pbox exec --stat`, the guest's counters, if this
    /// host has them, read at its end.
    For {
        client: UnixStream,
        writing: bool,
        feeding: bool,
        counter: Option<Option<TimedCounter>>,
    },
    /// Its client gone: SIGKILL is the guest's next read.
    Gone,
    /// SIGKILL given, its end awaited (`command_wait` empty, never readable).
    Cancelled,
}

impl HostIo for Server {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        match (channel, &mut self.console) {
            (Channel::STDOUT, _) => self.send(reply::STDOUT, bytes),
            (Channel::STDERR, _) => self.send(reply::STDERR, bytes),
            // Init's: a STDIN taken, or a command's end.
            (Channel::CONTROL, _) if bytes.first() == Some(&STDIN) => self.taken()?,
            (Channel::CONTROL, _) => self.exited(bytes),
            (_, Some(console)) => console.write_all(bytes)?,
            (_, None) => {}
        }
        Ok(())
    }

    /// Init reads CONTROL: the messages it is given, or else the next ask, a
    /// client's, if one is there; while a command runs, its client's next
    /// message, or a SIGKILL once its client has gone. With none, the guest
    /// runs on and waits (`stdin_fd`).
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
        if self.given == self.request.len() {
            let next = match &self.command {
                Command::Idle => self.ask()?,
                Command::For { .. } => self.take_from_client()?,
                Command::Cancelled => Some(Input::NoneYet),
                Command::Gone => {
                    self.cancel(true);
                    None
                }
            };
            if let Some(input) = next {
                return Ok(input);
            }
        }
        let rest = &self.request[self.given..];
        let n = buf.len().min(rest.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.given += n;
        Ok(Input::Read(n))
    }

    /// What the idle wait polls: the listener's epoll (and the owner's),
    /// or while a command runs, its client's (`command_wait`); none (ready at once) for a
    /// SIGKILL to give.
    fn stdin_fd(&self) -> Option<RawFd> {
        match &self.command {
            Command::Idle => Some(self.wait.as_raw_fd()),
            Command::For { .. } | Command::Cancelled => Some(self.command_wait.as_raw_fd()),
            Command::Gone => None,
        }
    }

    fn responded(&mut self) {
        self.index += 1;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = remove_with_record(path);
        }
    }
}

pub(super) type Served = Recorder<Live<Server>, Box<dyn Write>>;

/// Serve an environment: run its VM until a client stops it, branching it
/// (`branch_child`) or keeping a snapshot of it (`snapshot_child`) when one
/// asks, each in a new process with a new name and socket beside ours. A
/// copy journals to a branch of `host`'s journal as far as it is. Returns
/// the VM after answering the stop, for the caller to tear down: a
/// server's process exits first (`exit_before_teardown`), so whoever
/// waits for it (`pbox build`'s steps) waits no longer than for the answer.
pub fn serve(mut vm: Vm, mut host: Served) -> Result<Vm, Box<dyn Error>> {
    // Copies and snapshots, our children, end with no one to wait for them.
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    loop {
        if let Ran::Exited(_) = crate::run(&mut vm, &mut host)? {
            break;
        }
        let asked = host.host.source.asked.take();
        let Some(Asked::Pause(answer, client, copies)) = asked else {
            unreachable!("a VM stops only for a pause")
        };
        // A request that fails fails alone: its client, dropped
        // unanswered, hears so, and the environment goes on.
        let Ok(state) = vm.save_cpu() else { continue };
        let Ok((sent, named)) = io::pipe() else { continue };
        // One pause for all the copies: each sets itself up in its own
        // process while the next is forked.
        if forked(copies) {
            host.host.source.named = Some(named);
            exit(answer(vm.into_state(state), host, client))
        }
        // The parent's client dropped: the children's respond, or none did.
        drop((client, named));
        // The VM runs again once every copy has sent its name (or ended),
        // its end of the pipe closed: on one core, the copies have it first.
        let _ = (&sent).read(&mut [0]);
    }
    let mut env = host.finish()?;
    let asked = env.source.asked.take();
    drop(env); // its socket removed: the name is free once the stop returns
    if let Some(Asked::Stop(mut stopper)) = asked {
        let _ = stopper.write_all(&message(reply::STOPPED, &[]));
    } // the stop's connection ended: it returns
    Ok(vm)
}

/// Fork `copies` children: true in each, to answer and exit, never into
/// our code with our socket to remove; false in the parent, once they are
/// or one fails (the client hears fewer names than it asked for).
fn forked(copies: u32) -> bool {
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

/// Exit once a server or a forked child is done: never returning into
/// the caller's code.
pub(super) fn exit(done: Result<(), Box<dyn Error>>) -> ! {
    process::exit(if done.is_err() { 1 } else { 0 })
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
fn branch_child(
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
fn snapshot_child(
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

/// An epoll of `listener` and, if any, the owner's pidfd: what a server's
/// idle wait polls, as the VMM's wait polls a single `stdin_fd`. Each copy
/// makes its own (a fork shares an epoll with its original).
fn waits(listener: &UnixListener, owner: Option<&OwnedFd>) -> io::Result<OwnedFd> {
    let owner = owner.map(|owner| owner.as_raw_fd());
    let fds: Vec<i32> = [Some(listener.as_raw_fd()), owner].into_iter().flatten().collect();
    epoll(&fds, libc::EPOLLIN as u32)
}

/// `epoll_of`, its -errno an `io::Error`.
fn epoll(fds: &[i32], events: u32) -> io::Result<OwnedFd> {
    epoll_of(fds, events).map_err(|e| io::Error::from_raw_os_error(-e as i32))
}

/// Destroying a VM takes ~10 ms (KVM waits for RCU grace periods), so a
/// child sharing our memory (CLONE_VM, cheaper than a fork's page-table
/// copy) holds the VM until every thread of ours, KVM's huge-page recovery
/// thread among them, has exited, then exits.
/// Our stdio is closed first: a harness reads output until it closes.
pub fn exit_before_teardown(vm: Vm) {
    // SAFETY: stdio, flushed, which nothing writes again: the process
    // exits next.
    (0..3).for_each(|fd| _ = unsafe { libc::close(fd) });
    // Its number alone, open until we exit.
    let Ok(pidfd) = super::pidfd(process::id()).map(IntoRawFd::into_raw_fd) else {
        return;
    };
    extern "C" fn teardown(pidfd: *mut libc::c_void) -> libc::c_int {
        let fd = pidfd as libc::c_int; // a number, not a pointer
        let mut ended = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let priority: libc::c_int = 0; // the kernel's sched_param, whole
        let every = [u64::MAX; 16]; // a cpu_set_t: 1024 cores
        // SAFETY: bare system calls on this child's locals and stack. CLONE_VM
        // shares the parent's thread pointer too, so a libc wrapper would
        // read and write errno and cancellation state in the parent's
        // thread while it exits.
        unsafe {
            // Idle, so it never runs before whoever waits for our exit.
            let policy = libc::SCHED_IDLE as usize;
            bare_syscall(libc::SYS_sched_setscheduler, 0, policy, &raw const priority as usize);
            // Any core may run it, not only our caller's.
            let cores = every.as_ptr() as usize;
            bare_syscall(libc::SYS_sched_setaffinity, 0, size_of_val(&every), cores);
            // poll never restarts after a signal; on any other error the
            // teardown just comes early.
            let forever = -1isize as usize;
            let interrupted = -libc::EINTR as isize;
            let fds = &raw mut ended as usize;
            while bare_syscall(libc::SYS_poll, fds, 1, forever) == interrupted {}
        }
        0 // clone's trampoline passes it to the exit system call
    }
    let stack = Box::leak(vec![0u128; 1024].into_boxed_slice()); // 16 KiB
    let top = stack.as_mut_ptr_range().end.cast();
    let flags = libc::CLONE_VM | libc::SIGCHLD;
    let arg = pidfd as *mut libc::c_void; // the pidfd's number
    // SAFETY: `stack` is leaked, so lives as long as the child; `teardown`
    // touches nothing else of the memory CLONE_VM shares.
    if unsafe { libc::clone(teardown, top, flags, arg) } < 0 {
        return;
    }
    std::mem::forget(vm); // the child's exit frees it
}

/// A system call's result, or its negated errno: no libc wrapper, so no
/// errno written.
unsafe fn bare_syscall(number: libc::c_long, a: usize, b: usize, c: usize) -> isize {
    let result;
    // SAFETY: the caller's, for the call; the instruction itself clobbers
    // rcx and r11 alone and touches no stack.
    unsafe {
        std::arch::asm!("syscall", inlateout("rax") number as isize => result,
            in("rdi") a, in("rsi") b, in("rdx") c,
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

    /// A free address is tried from the one the pid picks, not from
    /// `FIRST_FREE`: it is that one or soon after (others' taken).
    #[test]
    fn a_free_address_is_tried_from_the_pids() {
        let (first, past) = (u32::from(FIRST_FREE), u32::from(PAST_FREE));
        let picked = process::id() % (past - first);
        let (address, _held) = free_address().unwrap();
        let after = (u32::from(address) - first + (past - first) - picked) % (past - first);
        assert!(after < 64, "{address}: {after} past the pid's");
    }

    /// An exec asked with one fd left, the accept's, runs: its watch takes
    /// no fd (`command_wait`). In a process of its own, its fd limit 64.
    #[test]
    fn an_exec_with_one_fd_left_ends_no_environment() {
        let test = "env::server::tests::an_exec_with_one_fd_left_ends_no_environment";
        if !crate::tests::run_alone(test) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("pbox-one-fd-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("env.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut server = Server::new(listener, path.clone(), None, None, String::new()).unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        let exec = crate::Exec { argv: vec!["true".into()], ..Default::default() };
        client.write_all(&exec.message(0)).unwrap();
        let few = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
        // SAFETY: the kernel reads `few`.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &few) }, 0);
        let mut taken = Vec::new();
        while let Ok(fd) = File::open("/dev/null") {
            taken.push(fd);
        }
        taken.pop(); // one fd left
        assert!(matches!(server.ask(), Ok(None)), "the exec not given to the guest");
        drop(taken);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A client that connects and sends no ask (stopped between the two)
    /// holds the server, and the VM waiting on it, at most `ASK_WITHIN`:
    /// then it is let go, and the guest runs on.
    #[test]
    fn a_client_that_never_asks_is_let_go() {
        let dir = std::env::temp_dir().join(format!("pbox-never-asks-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("env.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut server = Server::new(listener, path.clone(), None, None, String::new()).unwrap();
        let stalled = UnixStream::connect(&path).unwrap();
        let (done, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let none_yet = matches!(server.ask(), Ok(Some(Input::NoneYet)));
            done.send(none_yet).unwrap();
        });
        let within = ASK_WITHIN + Duration::from_secs(5);
        assert_eq!(asked.recv_timeout(within), Ok(true), "the server held by a silent client");
        drop(stalled);
        fs::remove_dir_all(&dir).unwrap();
    }
}
