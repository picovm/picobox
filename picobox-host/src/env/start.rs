//! Starting an environment, booted, in a process of its own; and a
//! snapshot of one, replayed to a point of its journal or restored from
//! a checkpoint.

use super::client::{Env, Snapshot};
use super::list::{listed, published, unpublish};
use super::server::{Served, Server, exit, hold, serve};
use crate::checkpoint;
use crate::journal::{self, Header, Record, Replay};
use crate::oci;
use crate::store;
use crate::{Frozen, Layer};
use picobox_abi::{Channel, HUGE_PAGE_SIZE};
use picobox_vmm::respond::{ListenAt, Live, Source};
use picobox_vmm::{Ran, Vm};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process;

/// A new file at `path` (emptied if there) that only its owner reads,
/// whatever the umask: a journal or checkpoint, which holds all that came
/// in (a password written through `pbox exec -i` too).
pub(super) fn private_file(path: impl AsRef<Path>) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options().write(true).create(true).truncate(true).mode(0o600).open(path)
}

/// Where an environment's servers are on the host (`Options::addr`).
#[derive(Default, Clone, Copy)]
pub enum Addr {
    /// The first address from `FIRST_FREE` up that is free
    /// (`free_address`), as a branch's is.
    #[default]
    Free,
    /// `--publish`'s (`hold_address`).
    At(Ipv4Addr),
    /// `--no-publish`: nowhere, its servers its own.
    Nowhere,
}

/// Where the addresses environments are given start: past 127.0.0.0/24
/// and the tests' (127.0.9.9).
const FIRST_FREE: Ipv4Addr = Ipv4Addr::new(127, 0, 81, 1);

/// The port of an address's that holds it (a guest's listeners are TCP).
const HOLDING_PORT: u16 = 65535;

/// Where `addr` says the environment's listeners are, the address held.
fn listen_at(addr: Addr) -> io::Result<ListenAt> {
    let (address, held) = match addr {
        Addr::Free => free_address()?,
        Addr::At(address) => hold_address(address)?,
        Addr::Nowhere => return Ok(ListenAt::Nowhere),
    };
    Ok(ListenAt::At(address, held))
}

/// `listen_at`'s address, if it has one (in the environment's record).
pub(super) fn address(listen_at: &ListenAt) -> Option<Ipv4Addr> {
    match listen_at {
        ListenAt::At(address, _) => Some(*address),
        _ => None,
    }
}

/// `pbox run -d --publish`'s address held for one environment: in 127/8,
/// not in 127.0.0.0/24 (127.0.0.1, where the host's services are, a
/// guest's gateway, and systemd-resolved's 127.0.0.53), and no other live
/// environment's. A UDP socket bound at
/// its `HOLDING_PORT` holds it, freed when the
/// environment's process ends: the address and its socket.
fn hold_address(address: Ipv4Addr) -> io::Result<(Ipv4Addr, UdpSocket)> {
    let [a, b, c, _] = address.octets();
    if a != 127 || (b, c) == (0, 0) {
        let why = format!("--publish {address}: not in 127/8 outside 127.0.0.0/24");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    let taken = |_| io::Error::other(format!("--publish {address}: another environment's"));
    Ok((address, UdpSocket::bind((address, HOLDING_PORT)).map_err(taken)?))
}

/// Past the addresses environments are given (beyond it, only `--publish`'s):
/// a socket on the host holding port 65535 at every address fails a
/// start after 44,800 tries, not 16 million.
const PAST_FREE: Ipv4Addr = Ipv4Addr::new(127, 1, 0, 0);

/// The first address from `FIRST_FREE` up that no live environment
/// holds, held as `hold_address` holds one.
pub(super) fn free_address() -> io::Result<(Ipv4Addr, UdpSocket)> {
    for n in u32::from(FIRST_FREE)..u32::from(PAST_FREE) {
        let address = Ipv4Addr::from(n);
        match UdpSocket::bind((address, HOLDING_PORT)) {
            Ok(held) => return Ok((address, held)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {} // another's
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(format!("no free address from {FIRST_FREE} to {PAST_FREE}")))
}

/// Random hex, for ids.
pub fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// How an environment is started (`pbox run -d`'s flags but `-d`): its
/// run's (`header`) and its server's (`start`).
#[derive(Default)]
pub struct Options<'a> {
    /// `--journal`: its journal.
    pub journal: Option<&'a str>,
    pub entrypoint: Option<&'a str>,
    /// `--publish`, `--no-publish`: where the guest's servers are on the host.
    pub addr: Addr,
    /// `--name`: its name (none: a random one).
    pub name: Option<&'a str>,
    pub workdir: Option<&'a str>,
    /// `-m`: RAM's size, in bytes.
    pub memory: Option<u64>,
    /// `--seed`: the random stream's seed (`time.md`), 0 by default.
    pub seed: u32,
    /// `--console`: the kernel's console, in `run/<name>.console` (a run's: on stderr).
    pub console: bool,
    /// `--preempt`: a thread that runs on without a syscall is preempted
    /// (`preempt.rs`), its branches counted (`Header::counter`).
    pub preempt: bool,
    /// `--end-with`: the starter's pid, this process's parent. This process
    /// serves the environment itself (no fork), printing its name on stdout
    /// once it is up and never returning, and it, its branches, and its
    /// snapshots end when the starter, their owner, does (`end_with`, and
    /// `Server::owner` for the copies, which outlive what they were copied
    /// from): a Python program's environments end with it.
    pub end_with: Option<u32>,
}

/// A run planned: its image's layers, and its header.
pub(super) type Planned = (Vec<Layer>, Header);

/// As `docker run`: the image's layers and a run of it, whose config
/// decides the command (with `args` and `--entrypoint` overriding it), the
/// environment, and the directory; of the image `store::local` found (its
/// manifest's digest and its layers). None if there is no command.
pub fn plan(
    data: &Path,
    (hex, image): store::Stored,
    args: &[&str],
    opts: &Options,
) -> Result<Option<Planned>, Box<dyn Error>> {
    let config = oci::config(data, &hex)?;
    let cmd = config.argv(args, opts.entrypoint);
    if cmd.is_empty() {
        return Ok(None);
    }
    let mut run = config.run(cmd);
    if let Some(dir) = opts.workdir {
        run.cwd = dir.into();
    }
    if let Some(memory) = opts.memory {
        // Whole 2 MiB pages, so the image's files after it start on 2 MiB
        // boundaries of guest memory (`Memory::new`).
        run.ram = memory.next_multiple_of(HUGE_PAGE_SIZE);
    }
    run.seed = opts.seed;
    // A journal is never written over, so what points at one (a branch,
    // a checkpoint anywhere) finds its prefix as it was. A FIFO holds
    // nothing to point at.
    if let Some(file) = opts.journal
        && Path::new(file).is_file()
    {
        return Err(format!("{file} exists: a journal is recorded to a new name").into());
    }
    let counter = opts.preempt.then(crate::preempt::event).transpose()?;
    Ok(Some((image, Header { image: hex, run, counter })))
}

/// `pbox run -d`: a new environment of the run `header` (`plan`'s of
/// `reference`), its command run in the background and the commands
/// asked of it served by its kernel (`Run::serve`), its VM served by a
/// process of its own until it is stopped. As `replay` and
/// `restore`, it forks: the caller must have one thread.
pub fn start(
    data: &Path,
    reference: &str,
    image: &[Layer],
    mut header: Header,
    opts: &Options,
) -> Result<Env, Box<dyn Error>> {
    header.run.serve = true;
    let name = opts.name.map_or_else(|| random_hex(6), |n| Ok(n.into()))?;
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.sock"));
    let json = path.with_extension("json");
    if json.exists() && listed(&json).is_none() {
        let _ = unpublish(&path); // a gone server's, as `list` removes it
    }
    if path.exists() || json.exists() {
        return Err(format!("{name} exists (pbox rm -f {name})").into());
    }
    let journal = opts.journal.map(full).transpose()?;
    // Held here, so a taken address fails before the fork; the child keeps it.
    let listen_at = listen_at(opts.addr)?;
    let addr = address(&listen_at);
    // The environment ready to serve: its VM booted, its socket bound (so
    // the socket names this process as its peer: `pbox stop` kills it by
    // that pid if it is too busy to answer), and its recording begun.
    let booted = || -> Result<(Vm, Served), Box<dyn Error>> {
        close_inherited()?;
        let out = self::journal(journal.as_deref())?;
        let owner = opts.end_with.map(pidfd).transpose()?;
        // From its record on, what is made here is removed by this process
        // if the start fails (by `Server`'s drop once there is one), never
        // by the starter, which may find a name another start took.
        let listener = published(&path, reference, None, addr, &[])?;
        let console =
            opts.console.then(|| File::create(path.with_extension("console"))).transpose()?;
        let server = Server::new(listener, path.clone(), console, owner, reference.to_owned())?;
        let mut env = Live::new(server);
        env.net.listen_at = listen_at;
        let vm = crate::boot_counted(image, &header, opts.console)?;
        Ok((vm, Record::new(env, out, &header)?))
    };
    // A journal begun for a start that failed goes with it.
    let ready = || booted().inspect_err(|_| _ = journal.as_deref().map(fs::remove_file));
    let served = |(vm, host)| -> ! { exit(serve(vm, host, journal.clone())) };
    if let Some(starter) = opts.end_with {
        end_with(starter)?;
        let ready = ready().map_err(|e| format!("the environment didn't start: {e}"))?;
        println!("{name}");
        io::stdout().flush()?;
        if let_go().is_err() {
            process::exit(1);
        }
        served(ready)
    }
    forked(ready, served)?;
    Ok(Env { socket: path })
}

/// `pbox replay <journal> --at <index>`: a snapshot of the recorded
/// environment as it was after its first n events (an index:
/// `journal::events`), whatever the guest was doing (`snapshot_at`): from the
/// nearest checkpoint of the journal at or before there (a file beside it
/// named `<journal>.<anything>.checkpoint` pointing at this journal),
/// or a boot, the journal replayed on to there. With `end_with`
/// (`--end-with`), it and its branches end when that process does.
pub fn replay(
    data: &Path,
    file: &str,
    n: usize,
    end_with: Option<u32>,
) -> Result<Snapshot, Box<dyn Error>> {
    let journal = journal::read(file.as_ref())?;
    let (header, _) = journal::parse(&journal)?;
    let image = store::local_layers(data, &header.image)?;
    let mut nearest = None;
    let dir = Path::new(file).parent().unwrap();
    let name = format!("{}.", Path::new(file).file_name().unwrap().to_string_lossy());
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let found = path.file_name().unwrap().to_string_lossy();
        if !(found.starts_with(&name) && found.ends_with(".checkpoint")) {
            continue;
        }
        let mut input = BufReader::new(File::open(&path)?);
        // One of another journal (a branch's, named so) is passed over.
        let Ok((_, parent)) = checkpoint::header(&mut input) else { continue };
        if parent.name != full(file)? {
            continue;
        }
        let Some(prefix) = journal.get(..parent.end as usize) else { continue };
        let Ok((_, responses)) = journal::parse(prefix) else { continue };
        let at = journal::events(responses).count();
        if at <= n && nearest.as_ref().is_none_or(|(_, near)| at > *near) {
            nearest = Some((input, at));
        }
    }
    let state = match nearest {
        Some((mut input, at)) => Some((checkpoint::read(&mut input, &header, &image)?, at)),
        None => None,
    };
    let file = full(file)?;
    snapshot_at(data, &image, &header, &file, &journal, n, state, end_with)
}

/// `path` in full: an environment's journal is named so, as a checkpoint
/// of it, written anywhere, points at it by that name.
pub fn full(path: &str) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// `pbox restore <file>`: a snapshot of the checkpoint `file`'s state
/// (`snapshot_at`), in the image it names (which must be in the store: it names
/// only the digest), at the end of the journal the checkpoint points at.
/// With `end_with`, as `replay`'s.
pub fn restore(data: &Path, file: &str, end_with: Option<u32>) -> Result<Snapshot, Box<dyn Error>> {
    let mut input = BufReader::new(File::open(file).map_err(|e| format!("{file}: {e}"))?);
    let (header, parent) = checkpoint::header(&mut input)?;
    let image = store::local_layers(data, &header.image)?;
    let state = checkpoint::read(&mut input, &header, &image)?;
    let journal = parent.journal(Path::new("/"), &mut Vec::new())?; // named in full
    let n = journal::events(journal::parse(&journal)?.1).count();
    snapshot_at(data, &image, &header, &parent.name, &journal, n, Some((state, n)), end_with)
}

/// A snapshot of the recorded environment whose journal is `journal` (its
/// bytes, as `journal::read` gives them; `file`, its full path) after its
/// first `n` events: `state` at its index (or a boot), the journal
/// replayed on to `n`. A forked process keeps it (`hold`), as `pbox
/// snapshot`'s does, and each branch of it journals to `<file>.<name>`, a
/// branch of the journal there; it opens none itself. Its owner, if any,
/// is `end_with` (a pidfd of it, as `Server::owner`).
#[allow(clippy::too_many_arguments)] // the state, where it is, and its owner
fn snapshot_at(
    data: &Path,
    image: &[Layer],
    header: &Header,
    file: &str,
    journal: &[u8],
    n: usize,
    state: Option<(Frozen, usize)>,
    end_with: Option<u32>,
) -> Result<Snapshot, Box<dyn Error>> {
    if !header.run.serve {
        return Err("not a live environment's journal".into());
    }
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.snap", random_hex(6)?));
    let ready = || -> Result<(Frozen, Served), Box<dyn Error>> {
        close_inherited()?;
        // Its image by its digest, all a journal or checkpoint names, and
        // no parent: neither names an environment.
        let image_named = format!("sha256:{}", header.image);
        let owner = end_with.map(pidfd).transpose()?;
        let listener = published(&path, &image_named, None, None, &[])?;
        let mut kept = Live::new(Server::new(listener, path.clone(), None, owner, image_named)?);
        kept.source.at = n as u64; // its responses so far, replayed
        // Its branches listen at addresses of their own; the guest's
        // listeners so far, never the host's here, are lost.
        kept.net.listen_at = ListenAt::Copied(Vec::new());
        let (mut vm, at) = match state {
            Some((state, at)) => (state.resume()?, at),
            None => (crate::boot(image, &header.run, false)?, 0),
        };
        crate::preempt::count(&mut vm, header.counter)?;
        let mut replay = Replay::new(Quiet, journal)?.from(at)?.until(n);
        if n > at {
            match crate::run(&mut vm, &mut replay) {
                Ok(Ran::Stopped) => {}
                Ok(_) => return Err(format!("the journal has no event {n}").into()),
                Err(e) => return Err(format!("replaying to event {n}: {e}").into()),
            }
        }
        crate::preempt::saving(&mut vm)?;
        let cpu = vm.save()?;
        let frozen = vm.freeze(cpu);
        // Its branches' recordings go on from what its VM was given.
        Ok((frozen, replay.record(kept, self::journal(None)?, file)?))
    };
    forked(ready, |(frozen, host)| -> ! { exit(hold(frozen, host, Some(file.into()))) })?;
    Ok(Snapshot { socket: path })
}

/// In a child process, `ready`, then once it is, `serve` what it made,
/// never returning, after letting go of our stdout and stderr (a harness
/// reads them until they close); Ok once it is up, else why not. The
/// caller must have one thread.
fn forked<T>(
    ready: impl FnOnce() -> Result<T, Box<dyn Error>>,
    serve: impl FnOnce(T) -> !,
) -> Result<(), Box<dyn Error>> {
    let (mut from_child, mut to_parent) = UnixStream::pair()?;
    // SAFETY: one thread runs here (any scoped ones joined), so the child
    // has every lock and allocator state as it was.
    match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error().into()),
        0 => {
            drop(from_child);
            // Its terminal let go before the starter returns.
            let ready = ready().and_then(|ready| {
                let_go()?;
                Ok(ready)
            });
            let ready = match ready {
                Ok(ready) => ready,
                Err(e) => {
                    let _ = write!(to_parent, "{e}");
                    process::exit(1);
                }
            };
            let _ = to_parent.write_all(b"up");
            drop(to_parent);
            serve(ready)
        }
        _ => {}
    }
    drop(to_parent);
    let mut status = String::new();
    from_child.read_to_string(&mut status)?;
    match status.as_str() {
        "up" => Ok(()),
        why => Err(format!("the environment didn't start: {why}").into()),
    }
}

/// A server lets go of its starter's terminal: a session of its own, so
/// nothing sent to the starter's process group reaches it, and stdio
/// /dev/null (a harness reads its starter's output until it closes).
fn let_go() -> io::Result<()> {
    // SAFETY: no memory involved; this process's own session.
    unsafe { libc::setsid() };
    let null = File::options().read(true).write(true).open("/dev/null")?;
    for fd in 0..3 {
        // SAFETY: stdio's fds, which std's handles go on using: now
        // /dev/null, a file as good as the terminal they replace.
        unsafe { libc::dup2(null.as_raw_fd(), fd) };
    }
    Ok(())
}

/// End this process when `starter`, its parent, ends (`Options::end_with`):
/// the kernel kills it then (PR_SET_PDEATHSIG), mid-command too. Set before
/// the check, so a starter that ended in between is seen. Its copies, which
/// a fork clears it in, watch the starter instead (`Server::owner`).
fn end_with(starter: u32) -> io::Result<()> {
    // SAFETY: no memory involved.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    if std::os::unix::process::parent_id() != starter {
        return Err(io::Error::other("its starter has ended"));
    }
    Ok(())
}

/// A pidfd of process `pid`: readable once it has ended.
fn pidfd(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: no memory involved.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// The fds our caller left open (a launcher's flock'd build lock was one),
/// which an environment would otherwise hold for as long as it lives, as
/// Firecracker's jailer closes them. Inherited fds are the ones without
/// close-on-exec: every fd we open has it (std's, and KVM's own).
fn close_inherited() -> io::Result<()> {
    let fds: Vec<i32> = fs::read_dir("/proc/self/fd")?
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    for fd in fds.into_iter().filter(|&fd| fd > 2) {
        // SAFETY: a query on an fd number, open or not.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == 0 {
            // SAFETY: inherited (no close-on-exec, which all of ours have),
            // so nothing of ours owns it.
            unsafe { libc::close(fd) };
        }
    }
    Ok(())
}

/// A replay's host to its point (`replay`): output dropped, no stdin.
struct Quiet;

impl Source for Quiet {
    fn output(&mut self, _: Channel, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

/// Where an environment's journal goes: `--journal`'s file, or nowhere
/// (one is recorded either way, so both run the same code).
pub fn journal(file: Option<&str>) -> io::Result<Box<dyn Write>> {
    match file {
        Some(file) => Ok(Box::new(private_file(file)?)),
        None => Ok(Box::new(io::sink())),
    }
}
