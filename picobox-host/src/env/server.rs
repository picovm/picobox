//! The server of a live environment's API socket, and its forked
//! children's: a copy's, a snapshot's, and a checkpoint's.

use super::client::name_of;
use super::list::{listen_with_record, remove_with_record};
use super::protocol::{self, Ask, MOST_STDIN, Reply, message, read_message};
use super::start::{free_address, private_file, random_hex};
use crate::checkpoint;
use crate::profile;
use crate::record::Record;
use crate::stat::Count;
use picobox_abi::Channel;
use picobox_init::{HEAD, SIGNAL, STDIN};
use picobox_vmm::live::{Input, Live, Net, Source, epoll_of};
use picobox_vmm::{Ran, Vm};
use serde_json::{Value, json};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::mem;
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

/// A forked child's answer to a client's ask of a paused VM (`copy`,
/// `keep`) or of a snapshot (`copy`).
type Answer = fn(picobox_vmm::Frozen, Served, UnixStream) -> Result<(), Box<dyn Error>>;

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
    /// The client that asked to stop, told `Stopped` once the journal is
    /// whole.
    stopper: Option<UnixStream>,
    /// What paused the VM, a branch or a snapshot, as the copy's answer
    /// to the client that asked, and how many copies it asked for.
    paused_by: Option<(Answer, UnixStream, u32)>,
    /// The kernel's console, with `--console`: `<name>.console` beside the API socket.
    console: Option<File>,
    /// The responses the VM has been given, its journal's (`--at`'s)
    /// index: a copy's goes on from its original's, as its journal does.
    pub at: u64,
    /// With `--end-with`, a pidfd of its owner, the process that started
    /// it (a copy's: its original's, inherited): readable once the owner
    /// has ended, and then the server ends too (`stdin`, `keep`).
    owner: Option<OwnedFd>,
    /// What its idle wait polls (`stdin_fd`): an epoll of the listener and
    /// the owner's pidfd (`waits`).
    wait: OwnedFd,
    /// Its image, as its record names it (`write_record`), which its copies'
    /// name too.
    image: String,
    /// What it runs, written as it goes (`doing_of`), once it serves.
    doing: Option<File>,
    /// What keeps its listeners' place on the host, beside its VM's
    /// address (`Net::listen_at`).
    pub held: Held,
}

/// What an environment keeps of its listeners' place on the host.
#[derive(Default)]
pub enum Held {
    /// No address (`--no-publish`, or a copy that found none free): its
    /// servers are its own.
    #[default]
    Nothing,
    /// The socket holding its address, `Net::listen_at`, for it alone
    /// (`start.rs`'s `hold_address`). Whether it has one is the address's
    /// to say (`disown` asks it): a test's VM is given one with nothing
    /// holding it.
    Address(UdpSocket),
    /// No address yet: a snapshot's, or a copy's until it has one of its
    /// own, where it listens again on each of these channels at its port,
    /// as its original did (`listen_again`).
    Copied(Vec<(u32, u16)>),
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
            owner,
            listener,
            path: Some(path),
            request: Vec::new(),
            given: 0,
            from_client: Vec::new(),
            chunk: vec![0; 1 << 16],
            command: Command::Idle,
            stopper: None,
            paused_by: None,
            console,
            at: 0,
            doing: None,
            held: Held::Nothing,
        })
    }

    /// Whether the owner (`--end-with`'s) has ended.
    fn orphaned(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| readable(owner.as_raw_fd(), 0))
    }

    /// A chunk of the command's output to its client; a client gone (timed
    /// out) has it cancelled.
    fn send(&mut self, reply: Reply, bytes: &[u8]) {
        let Command::For { client, .. } = &mut self.command else { return };
        if client.write_all(&message(reply as u8, bytes)).is_err() {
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
        let (Command::For { wait, .. } | Command::Gone(wait)) = command else { return };
        self.from_client.clear();
        self.command = if now { Command::Cancelled(wait) } else { Command::Gone(wait) };
        if now {
            self.give(&message(SIGNAL, &(libc::SIGKILL as u32).to_le_bytes()));
        }
    }

    /// The command's end (init's EXITED message, written on CONTROL; its
    /// i32 code), after its output: its client's answer ends. What the
    /// guest hasn't read of CONTROL (messages its command outran) is
    /// dropped.
    fn exited(&mut self, exited: &[u8]) {
        self.request.clear();
        self.given = 0;
        self.from_client.clear();
        let command = std::mem::replace(&mut self.command, Command::Idle);
        let code = exited.get(HEAD..).unwrap_or_default(); // the guest's bytes
        // Noted before its client hears, so its end is there once it has.
        if !matches!(command, Command::Idle) {
            let exit = <[u8; 4]>::try_from(code).ok().map(i32::from_le_bytes);
            self.note(json!({"code": exit, "ended": now(), "after": self.at}));
        }
        if let Command::For { mut client, counter, .. } = command {
            let count = counter.map(|counter| Count::read(&counter));
            let reply = protocol::exited(code, self.at, count);
            let _ = client.write_all(&message(Reply::Exited as u8, &reply));
        }
    }

    /// A line of what it runs (`doing_of`), in one write; one that fails
    /// to be written is lost: what it says is for people (`pbox ps
    /// --json`).
    fn note(&mut self, line: Value) {
        if let Some(doing) = &mut self.doing {
            let _ = doing.write_all(format!("{line}\n").as_bytes());
        }
    }

    /// What it runs, begun (`doing_of`), the owner's alone (arguments may
    /// hold what a journal does), its first line its journal, if recorded
    /// (`journal`, in full), and a copy's `parent`, its source and index,
    /// as its record's (so a recording, once gone, still says where it
    /// branched).
    fn begin_doing(&mut self, journal: Option<&str>, parent: Option<(String, u64)>) {
        let Some(path) = &self.path else { return };
        let data = path.parent().and_then(Path::parent).unwrap();
        let file = doing_of(data, name_of(path));
        let dir = file.parent().unwrap();
        self.doing = fs::create_dir_all(dir).and_then(|_| private_file(&file)).ok();
        let parent = parent.map(|(name, index)| json!({"name": name, "index": index}));
        self.note(json!({"journal": journal, "parent": parent}));
    }

    /// The next ask, when no command runs: a client's EXEC, its message
    /// then the guest's to read (None); else what the guest's read finds.
    fn ask(&mut self) -> io::Result<Option<Input>> {
        loop {
            if !readable(self.wait.as_raw_fd(), 0) {
                return Ok(Some(Input::NoneYet));
            }
            if self.orphaned() {
                return Ok(Some(Input::Read(0))); // end of input, as a stop's
            }
            let Ok((mut client, _)) = self.listener.accept() else {
                // Out of fds (EMFILE, the guest's sockets at the hard
                // limit): the client waits, and the guest runs on.
                return Ok(Some(Input::NoneYet));
            };
            let Ok((kind, mut payload)) = read_message(&mut client) else {
                continue; // a client gone, or its ask cut short: the next one's
            };
            let (answer, copies): (Answer, u32) = match Ask::from(kind) {
                Some(Ask::Exec) => {
                    let wait = epoll(&[client.as_raw_fd()], libc::EPOLLIN as u32)?;
                    // Init ignores the flag; it goes so that a counted EXEC's
                    // journal is byte for byte an uncounted one's.
                    let counted = protocol::uncounted(&mut payload);
                    // This thread is the vCPU's: the guest's instructions
                    // from here until its EXITED.
                    let open = || profile::timed_counter(profile::INSTRUCTIONS).ok();
                    let counter = counted.then(open);
                    self.give(&message(kind, &payload));
                    let argv = protocol::argv(&payload);
                    self.note(json!({"argv": argv, "started": now(), "at": self.at}));
                    self.command =
                        Command::For { client, wait, writing: true, feeding: false, counter };
                    return Ok(None);
                }
                Some(Ask::Stop) => {
                    let _ = client.write_all(&message(Reply::Taken as u8, &[]));
                    self.stopper = Some(client);
                    return Ok(Some(Input::Read(0))); // end of input: the server exits, and the VM
                }
                Some(Ask::Branch) => {
                    let Some(copies) = protocol::copies(&payload) else { continue };
                    (copy, copies)
                }
                Some(Ask::Snapshot) => (keep, 1),
                // A snapshot's alone (`Env::checkpoint` snapshots first).
                Some(Ask::Checkpoint) | None => continue,
            };
            // The VM stops for `answer`; it goes on waiting after.
            self.paused_by = Some((answer, client, copies));
            return Ok(Some(Input::Pause));
        }
    }

    /// The command's client's next message (its stdin, or a signal), the
    /// guest's to read (None), once it has come whole, a STDIN once init
    /// has taken the one before (`feeding`); else none yet. Its client hung
    /// up, or sending a message past `MOST_STDIN`, the command is killed.
    fn take_from_client(&mut self) -> io::Result<Option<Input>> {
        loop {
            let Command::For { client, wait, writing, feeding, .. } = &mut self.command else {
                unreachable!()
            };
            if let Some(head) = self.from_client.first_chunk::<HEAD>() {
                let whole = HEAD + u32::from_le_bytes(head[1..].try_into().unwrap()) as usize;
                if whole > HEAD + MOST_STDIN {
                    self.cancel(true);
                    return Ok(None);
                }
                let stdin = head[0] == STDIN;
                if self.from_client.len() >= whole && !(stdin && *feeding) {
                    *feeding |= stdin;
                    self.command.watch()?;
                    let message: Vec<u8> = self.from_client.drain(..whole).collect();
                    self.give(&message);
                    return Ok(None);
                }
            }
            if !readable(wait.as_raw_fd(), 0) {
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
                    self.command.watch()?;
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
        self.command.watch()
    }
}

/// Where what environment `name` runs is written, for people to see,
/// never its guest's (docs/running.md, "What an environment has run"):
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

/// Seconds since 1970, to the millisecond.
fn now() -> f64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    (since.as_millis() as f64) / 1000.0
}

/// The command a live environment runs, if any, as its server sees it.
/// `wait`: an epoll of its client alone, readable once that client sent
/// more (while it is `writing` and init isn't `feeding`), or else once it
/// has hung up (a harness's timeout): the command is then killed.
enum Command {
    Idle,
    /// Running, for `client`; `feeding`: init holds a STDIN of its client's
    /// not yet taken, and its next waits (init's flow control).
    /// `counter`: with `pbox exec --stat`, the guest instructions' counter
    /// (none inside: this host has none), read at its end.
    For {
        client: UnixStream,
        wait: OwnedFd,
        writing: bool,
        feeding: bool,
        counter: Option<Option<File>>,
    },
    /// Its client gone: SIGKILL is the guest's next read.
    Gone(OwnedFd),
    /// SIGKILL given, its end awaited (`wait` empty, never readable).
    Cancelled(OwnedFd),
}

impl Command {
    /// Its client watched for more while it writes and init can take more
    /// (EPOLLIN), else for its hangup alone: its epoll's one entry changed.
    fn watch(&mut self) -> io::Result<()> {
        if let Command::For { client, wait, writing, feeding, .. } = self {
            let events = if *writing && !*feeding { libc::EPOLLIN as u32 } else { 0 };
            let mut event = libc::epoll_event { events, u64: 0 };
            let (epoll, fd) = (wait.as_raw_fd(), client.as_raw_fd());
            // SAFETY: the kernel reads `event`.
            if unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_MOD, fd, &mut event) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

impl Source for Server {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        match (channel, &mut self.console) {
            (Channel::STDOUT, _) => self.send(Reply::Stdout, bytes),
            (Channel::STDERR, _) => self.send(Reply::Stderr, bytes),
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
                Command::Cancelled(_) => Some(Input::NoneYet),
                Command::Gone(_) => {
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
    /// or while a command runs, its client's; none (ready at once) for a
    /// SIGKILL to give.
    fn stdin_fd(&self) -> Option<RawFd> {
        match &self.command {
            Command::Idle => Some(self.wait.as_raw_fd()),
            Command::For { wait, .. } | Command::Cancelled(wait) => Some(wait.as_raw_fd()),
            Command::Gone(_) => None,
        }
    }

    fn responded(&mut self) {
        self.at += 1;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = remove_with_record(path);
        }
    }
}

pub(super) type Served = Record<Live<Server>, Box<dyn Write>>;

/// Serve an environment: run its VM until a client stops it, branching it
/// or keeping a snapshot of it when one asks. The copy (a branch, `copy`)
/// or the snapshot (`keep`), in a new process, gets a new name and socket
/// beside ours. A copy journals to a file of its own, a branch of
/// `host`'s journal (if any, a full path) as far as it is; a snapshot
/// keeps that point for its copies, its process the VM's state then.
/// Returns once the VM is gone, after answering the stop.
pub fn serve(mut vm: Vm, mut host: Served) -> Result<(), Box<dyn Error>> {
    // Copies and snapshots, our children, end with no one to wait for them.
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    // A copy's is begun before its name is answered (`own`).
    if host.host.source.doing.is_none() {
        let journal = host.journal.as_ref().map(|journal| journal.name.as_str());
        host.host.source.begin_doing(journal, None);
    }
    loop {
        if let Ran::Exited(_) = crate::run(&mut vm, &mut host)? {
            break;
        }
        let paused_by = host.host().source.paused_by.take();
        let (answer, client, copies) = paused_by.expect("paused by a client");
        // A request that fails fails alone: its client, dropped
        // unanswered, hears so, and the environment goes on.
        let Ok(state) = vm.save() else { continue };
        // One pause for all the copies: each sets itself up in its own
        // process while the next is forked.
        if forked(copies) {
            exit(answer(vm.freeze(state), host, client))
        } // the parent's client dropped: the children's respond, or none did
    }
    let mut env = host.finish()?;
    let stopper = env.source.stopper.take();
    drop(env); // its socket removed: the name is free once the stop returns
    if let Some(mut stopper) = stopper {
        let _ = stopper.write_all(&message(Reply::Stopped as u8, &[]));
    } // the stop's connection ended: it returns
    // KVM's teardown (closing the VM's fd waits for RCU, 15-20 ms) after
    // the answer, as `pbox run` exits before it.
    drop(vm);
    Ok(())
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
/// pointing at the journal `host` recorded up to it, and its index
/// there, written to a new file beside that journal,
/// `<journal>.<name>.checkpoint`, its owner's alone (as a journal is);
/// `Taken` and its path to `client` once the file is made, `Written`
/// once it is whole. Only a recorded environment's has one, and a name
/// (a file name) is written once; refused or failed, `client` hears why
/// (`Stderr`), and removes the file `Taken` named, as it does whenever
/// no `Written` comes.
fn write_checkpoint(
    snapshot: picobox_vmm::Frozen,
    host: Served,
    mut client: UnixStream,
    name: &[u8],
) -> Result<(), Box<dyn Error>> {
    // Never dropped: its socket and journal are the snapshot's.
    let host = mem::ManuallyDrop::new(host);
    let written = checkpoint_beside(&snapshot, &host, &mut client, name);
    if let Err(e) = &written {
        let _ = client.write_all(&message(Reply::Stderr as u8, e.to_string().as_bytes()));
    }
    written
}

/// `write_checkpoint`'s writing.
fn checkpoint_beside(
    snapshot: &picobox_vmm::Frozen,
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
    client.write_all(&message(Reply::Taken as u8, path.as_bytes()))?;
    checkpoint::write(&mut out, &host.header, journal, host.host.source.at, snapshot)?;
    Ok(client.write_all(&message(Reply::Written as u8, &[]))?)
}

/// In a forked child, first: the parent's socket is not ours to remove
/// when we end (until `own` gives us one of our own), nor its VM's
/// sockets ours to use (our copies of them closed: in the copy, a call on
/// a channel dialed before is ECONNRESET; its listeners, if the
/// host's, are kept to listen on again in a copy, `copy`). Returns a new API socket's
/// path beside the parent's, `<name>.<kind>` for a new name, and what the
/// copy's record names as its source (`write_record`): the parent's name and
/// index.
fn disown(host: &mut Served, kind: &str) -> io::Result<(PathBuf, (String, u64))> {
    let live = host.host();
    let theirs = live.source.path.take().expect("the parent's socket");
    live.source.doing = None; // the parent's
    let parent = (name_of(&theirs).to_owned(), live.source.at);
    // Its listeners if at an address (a snapshot's, at none, kept as
    // they are), to listen on again at one of its own.
    if live.net.listen_at.is_some() {
        live.source.held = Held::Copied(live.net.listeners());
    }
    live.net = Net::default();
    Ok((theirs.with_file_name(format!("{}.{kind}", random_hex(6)?)), parent))
}

/// A forked child's copy: `snapshot` a VM again, serving a new socket,
/// `<name>.sock`, until it is stopped. Its original's listeners, if the
/// host's, are the host's again before it resumes, at an address of its
/// own (`listen_again`).
fn copy(
    snapshot: picobox_vmm::Frozen,
    mut host: Served,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let (path, parent) = disown(&mut host, "sock")?;
    let live = host.host();
    let unreachable = listen_again(&mut live.net, &mut live.source.held);
    let vm = snapshot.resume()?;
    // Its own, not interleaved with the original's.
    let console = path.with_extension("console");
    own(&mut host, path, client, parent, &unreachable)?;
    let server = &mut host.host().source;
    if server.console.is_some() {
        server.console = Some(File::create(console)?);
    }
    serve(vm, host)
}

/// A copy's listeners (`Held::Copied`), if any, the host's again at
/// an address of its own: each of its original's, on its channel at its
/// port, so the guest sees no change. One the host can't take there (or
/// each, with no address free) is the guest's alone, as a lost listener
/// is (`network.md`), so a branch never fails for a port: returned, why
/// each is (`Status::unreachable`).
fn listen_again(net: &mut Net, held: &mut Held) -> Vec<String> {
    let Held::Copied(listeners) = mem::take(held) else { return Vec::new() };
    let unreachable =
        |port: u16, why: String| format!("port {port} isn't reachable in the copy: {why}");
    let (address, socket) = match free_address() {
        Ok((address, socket)) => (address, socket),
        Err(e) => {
            return listeners.iter().map(|&(_, port)| unreachable(port, e.to_string())).collect();
        }
    };
    *held = Held::Address(socket);
    net.listen_at = Some(address);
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
/// socket, from now on, journaling (a copy of a recorded run) to
/// `<journal>.<name>`, a branch of `host`'s journal as far as it had
/// recorded it, nothing of it copied; then answer `client`
/// with the name, `path`'s stem. Its record (`write_record`) names `parent`,
/// the source and its index, and its listeners `unreachable` on the host.
/// The journal is written once the socket is ours, so a copy that fails
/// before it serves leaves none.
fn own(
    host: &mut Served,
    path: PathBuf,
    mut client: UnixStream,
    parent: (String, u64),
    unreachable: &[String],
) -> io::Result<()> {
    let name = path.file_stem().unwrap().to_string_lossy().into_owned();
    // A snapshot, `.snap`, runs nothing: its journal stays its original's.
    let copy = path.extension() == Some("sock".as_ref());
    let addr = host.host().net.listen_at;
    let server = &mut host.host().source;
    let source = Some(parent.clone());
    server.listener = listen_with_record(&path, &server.image, source, addr, unreachable)?;
    server.path = Some(path); // its socket's, which it removes from here on
    server.wait = waits(&server.listener, server.owner.as_ref())?;
    if copy {
        if let Some(original) = &host.journal {
            let journal = format!("{}.{name}", original.name);
            host.branch(Box::new(private_file(&journal)?), journal)?;
        }
        // Its record of what it runs, there once its name is.
        let journal = host.journal.as_ref().map(|journal| journal.name.as_str());
        host.host.source.begin_doing(journal, Some(parent));
    }
    // A line each: a batch's copies answer on the one connection.
    let _ = client.write_all(format!("{name}\n").as_bytes());
    Ok(())
}

/// A snapshot of an environment (`pbox snapshot`), in its forked child:
/// it serves `<name>.snap` beside the environment's API socket (`hold`).
fn keep(
    snapshot: picobox_vmm::Frozen,
    mut host: Served,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let (path, parent) = disown(&mut host, "snap")?;
    own(&mut host, path, client, parent, &[])?;
    hold(snapshot, host)
}

/// A snapshot's process: it holds `snapshot` (guest RAM and the disk,
/// shared copy-on-write with the environment if it is one's, and no KVM
/// VM) and serves its API socket, `host`'s: `b` makes a new environment
/// from it, `c` writes its checkpoint into the file the client made, and
/// `s` ends it, each but the last in a child, so the snapshot stays for
/// the next. It has no journal:
/// `host` is the environment's recording as far as the snapshot, and
/// each copy's is a branch of it there (`own`), so a snapshot costs the
/// same whatever the journal's size.
pub(super) fn hold(snapshot: picobox_vmm::Frozen, mut host: Served) -> Result<(), Box<dyn Error>> {
    // As `serve`'s (a restore's or a replay's snapshot never ran it).
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    loop {
        let server = &host.host().source;
        if !readable(server.wait.as_raw_fd(), -1) {
            continue; // a signal cut the wait short
        }
        if server.orphaned() {
            return Ok(()); // its socket removed with `host`, as a stop's
        }
        let Ok((mut client, _)) = server.listener.accept() else {
            // Out of fds (EMFILE): the client waits, and the listener is
            // still readable, so a pause before the next try, not a spin.
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        };
        let Ok((kind, payload)) = read_message(&mut client) else {
            continue; // a client gone: the snapshot stays for the next
        };
        let (answer, copies): (Answer, u32) = match Ask::from(kind) {
            Some(Ask::Branch) => {
                let Some(copies) = protocol::copies(&payload) else { continue };
                (copy, copies)
            }
            Some(Ask::Checkpoint) => {
                if forked(1) {
                    exit(write_checkpoint(snapshot, host, client, &payload))
                }
                continue;
            }
            Some(Ask::Stop) => {
                let _ = client.write_all(&message(Reply::Taken as u8, &[]));
                // Our memory freed and socket removed before `client` is
                // told.
                drop(snapshot);
                drop(host);
                let _ = client.write_all(&message(Reply::Stopped as u8, &[]));
                return Ok(());
            }
            _ => continue,
        };
        if forked(copies) {
            exit(answer(snapshot, host, client))
        }
    }
}

/// An epoll of `listener` and, if any, the owner's pidfd: what a server's
/// idle wait polls, readable once a client or the owner's end is there.
/// One pollable fd for the two, so the VMM's wait, which polls a single
/// `stdin_fd`, takes it as it is. Each copy makes its own (a fork shares
/// the epoll with its original).
fn waits(listener: &UnixListener, owner: Option<&OwnedFd>) -> io::Result<OwnedFd> {
    let owner = owner.map(|owner| owner.as_raw_fd());
    let fds: Vec<i32> = [Some(listener.as_raw_fd()), owner].into_iter().flatten().collect();
    epoll(&fds, libc::EPOLLIN as u32)
}

/// Whether `fd` is readable within `ms` milliseconds (-1: waiting as long
/// as it takes; false if a signal cut the wait short).
pub fn readable(fd: i32, ms: i32) -> bool {
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, `ready`.
    unsafe { libc::poll(&mut ready, 1, ms) > 0 }
}

/// `epoll_of`, its -errno an `io::Error`.
fn epoll(fds: &[i32], events: u32) -> io::Result<OwnedFd> {
    epoll_of(fds, events).map_err(|e| io::Error::from_raw_os_error(-e as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    /// A copy listens again on its original's listeners' channels, at their
    /// ports, at a free address of its own; a port the host can't take
    /// there (one listened on at every address) is the guest's alone, why
    /// returned.
    #[test]
    fn a_copy_listens_again_at_its_own_address() {
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut net = Net::default();
        let mut held = Held::Copied(vec![(5, port)]);
        assert!(listen_again(&mut net, &mut held).is_empty());
        assert_eq!(net.listeners(), [(5, port)]);
        let at = net.listen_at.expect("an address");
        TcpStream::connect((at, port)).expect("listening there");
        let taken = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let mut net = Net::default();
        let mut held = Held::Copied(vec![(5, port)]);
        let why = listen_again(&mut net, &mut held);
        let said = format!("port {port} isn't reachable in the copy: 127.");
        assert!(why.len() == 1 && why[0].starts_with(&said), "{why:?}");
        assert!(net.listeners().is_empty(), "the guest's alone");
        assert!(net.listen_at.is_some(), "its address kept");
    }
}
