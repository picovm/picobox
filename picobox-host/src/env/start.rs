//! Starting an environment, booted, in a process of its own; and a
//! snapshot of one, replayed to a point of its journal or restored from
//! a checkpoint.

use super::client::{Env, Snapshot};
use super::list::{listed, listen_with_record, remove_with_record};
use super::private_file;
use super::server::{Held, Served, Server, exit, serve, serve_snapshot};
use crate::ImageFile;
use crate::checkpoint;
use crate::journal::{self, Header, Prefix};
use crate::oci;
use crate::record::Recorder;
use crate::replay::Replay;
use crate::store;
use picobox_abi::{Channel, HUGE_PAGE_SIZE};
use picobox_vmm::live::{HostIo, Live};
use picobox_vmm::{Ran, Vm};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process;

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

/// Where `addr` says the environment's listeners are, if anywhere, and
/// the socket holding that address (`Held::at`).
fn listen_at(addr: Addr) -> io::Result<Option<(Ipv4Addr, UdpSocket)>> {
    match addr {
        Addr::Free => free_address().map(Some),
        Addr::At(address) => hold_address(address).map(Some),
        Addr::Nowhere => Ok(None),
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
pub(super) fn random_hex(bytes: usize) -> io::Result<String> {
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
    /// `--console`: the kernel's console, in `run/<name>.console` (a run's: on stderr).
    pub console: bool,
    /// The process it ends with, if any (`Server::owner` holds a pidfd of
    /// it, as its copies' do, which outlive what they were copied from).
    pub owner: Option<Owner>,
}

/// The process an environment, its branches, and its snapshots end with.
#[derive(Clone, Copy)]
pub enum Owner {
    /// `--end-with`: the starter's pid, this process's parent. This process
    /// serves the environment itself (no fork), printing its name on stdout
    /// once it is up and never returning, killed when the starter ends
    /// (`end_with`): a Python program's environments end with it.
    Pid(u32),
    /// This process, which forks the server: a build's RUN, since a
    /// SIGKILL or ^C to the build doesn't reach the server, a process group
    /// of its own.
    Us,
}

impl Owner {
    /// A pidfd of it: readable once it has ended. Opened by the starting
    /// process, so an owner gone before a fork's child looks is seen (its
    /// pid then perhaps another's); the child inherits it.
    fn pidfd(self) -> io::Result<OwnedFd> {
        pidfd(match self {
            Owner::Pid(pid) => pid,
            Owner::Us => process::id(),
        })
    }
}

/// A run planned: its image's layers, and its header.
pub(super) type Planned = (Vec<ImageFile>, Header);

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
        // Whole 2 MiB pages, the host's unit of RAM
        // (`Memory::new`).
        run.ram = memory.next_multiple_of(HUGE_PAGE_SIZE);
    }
    // A journal is never written over, so what points at one (a branch,
    // a checkpoint beside it) finds its prefix as it was. A FIFO holds
    // nothing to point at.
    if let Some(file) = opts.journal
        && Path::new(file).is_file()
    {
        return Err(format!("{file} exists: a journal is recorded to a new name").into());
    }
    Ok(Some((image, Header { image: hex, run })))
}

/// `pbox run -d`: a new environment of the run `header` (`plan`'s of
/// `reference`), its command run in the background and the commands
/// asked of it served by its kernel (`Run::serve`), its VM served by a
/// process of its own until it is stopped. As `replay` and
/// `restore`, it forks: the caller must have one thread.
pub fn start(
    data: &Path,
    reference: &str,
    image: &[ImageFile],
    mut header: Header,
    opts: &Options,
) -> Result<Env, Box<dyn Error>> {
    header.run.serve = true;
    let name = opts.name.map_or_else(|| random_hex(6), |n| Ok(n.into()))?;
    if name.contains('/') {
        return Err(format!("{name}: a name holds no '/'").into());
    }
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.sock"));
    let json = path.with_extension("json");
    if json.exists() && listed(&json).is_none() {
        let _ = remove_with_record(&path); // a gone server's, as `list` removes it
    }
    if path.exists() || json.exists() {
        return Err(format!("{name} exists (pbox rm -f {name})").into());
    }
    let journal = opts.journal.map(absolute).transpose()?;
    // Held here, so a taken address fails before the fork; the child keeps it.
    let place = listen_at(opts.addr)?;
    let addr = place.as_ref().map(|&(address, _)| address);
    let owner = opts.owner.map(Owner::pidfd).transpose()?;
    // The environment ready to serve: its VM booted, its socket bound (so
    // the socket names this process as its peer: `pbox stop` kills it by
    // that pid if it is too busy to answer), and its recording begun.
    let booted = || -> Result<(Vm, Served), Box<dyn Error>> {
        close_inherited()?;
        let out = self::journal(journal.as_deref())?;
        // From its record on, what is made here is removed by this process
        // if the start fails (by `Server`'s drop once there is one), never
        // by the starter, which may find a name another start took.
        let listener = listen_with_record(&path, reference, None, addr, &[])?;
        let console =
            opts.console.then(|| File::create(path.with_extension("console"))).transpose()?;
        let server = Server::new(listener, path.clone(), console, owner, reference.to_owned())?;
        let mut env = Live::new(server);
        if let Some(place) = place {
            env.source.held = Held::at(&mut env.net, place);
        }
        let vm = crate::boot(image, &header.run, opts.console)?;
        Ok((vm, Recorder::new(env, out, &header, journal.clone())?))
    };
    // A journal begun for a start that failed goes with it.
    let ready = || booted().inspect_err(|_| _ = journal.as_deref().map(fs::remove_file));
    let served = |(vm, host)| -> ! { exit(serve(vm, host)) };
    if let Some(Owner::Pid(starter)) = opts.owner {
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
/// `journal::events`), whatever the guest was doing (`resume`): from the
/// nearest checkpoint of the journal at or before there (a file beside it
/// named `<journal>.<anything>.checkpoint` pointing at this journal),
/// or a boot, the journal replayed on to there. With an `owner`
/// (`--end-with`), it and its branches end when that process does;
/// `kept`, as `resume`'s.
pub fn replay(
    data: &Path,
    file: &str,
    n: usize,
    owner: Option<Owner>,
    kept: bool,
) -> Result<Snapshot, Box<dyn Error>> {
    let n = n as u64; // an index, as a checkpoint's
    let file = absolute(file)?;
    let path = Path::new(&file);
    let journal = path.file_name().unwrap().to_string_lossy();
    let name = format!("{journal}.");
    let mut nearest: Option<Opened> = None;
    for entry in fs::read_dir(path.parent().unwrap())? {
        let path = entry?.path();
        let found = path.file_name().unwrap().to_string_lossy();
        if !(found.starts_with(&name) && found.ends_with(".checkpoint")) {
            continue;
        }
        let mut input = BufReader::new(File::open(&path)?);
        // One of another journal (a branch's, named so) is passed over.
        let Ok((header, parent, at)) = checkpoint::header(&mut input) else { continue };
        if parent.name != journal {
            continue;
        }
        if at <= n && nearest.as_ref().is_none_or(|(.., near)| at > *near) {
            nearest = Some((input, header, parent, at));
        }
    }
    resume(data, &file, nearest, n, owner, kept)
}

/// `path` in full: an environment's journal is named so, as its
/// branches' and checkpoints' files are named after it.
fn absolute(path: &str) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// `pbox restore <file>`: a snapshot of the checkpoint `file`'s state
/// (`resume`), in the image it names (which must be in the store: it names
/// only the digest), at the end of the journal the checkpoint points at
/// beside it, which must be there (its branches' journals point at it) but
/// isn't read: the checkpoint holds its index. With `owner` and `kept`,
/// as `replay`'s.
pub fn restore(
    data: &Path,
    file: &str,
    owner: Option<Owner>,
    kept: bool,
) -> Result<Snapshot, Box<dyn Error>> {
    let mut input = BufReader::new(File::open(file).map_err(|e| format!("{file}: {e}"))?);
    let (header, parent, at) = checkpoint::header(&mut input)?;
    let journal = absolute(&Path::new(file).with_file_name(&parent.name).to_string_lossy())?;
    resume(data, &journal, Some((input, header, parent, at)), at, owner, kept)
}

/// A checkpoint read as far as its header (`checkpoint::header`): its
/// file, then its run, its journal so far and its index there.
type Opened = (BufReader<File>, Header, Prefix, u64);

/// A snapshot of the recorded environment whose journal is `file` (its
/// full path) as it was after its first `n` events, in a forked process
/// that keeps it (`serve_snapshot`), as `pbox snapshot`'s does: from `checkpoint`'s
/// state, at or before `n`, or a boot, the journal replayed on to `n`.
/// The journal is read only to replay it or for a boot's run: at a
/// checkpoint's own index, the checkpoint holds all. Each branch of it
/// journals to `<file>.<name>`, a branch of the journal there; it opens
/// none itself. Its owner, if any, is `owner` (a pidfd of it, as
/// `Server::owner`). `kept`: the snapshot outlives its caller, held for
/// branching, so a checkpoint's pages are mapped, not read
/// (`checkpoint::read`).
fn resume(
    data: &Path,
    file: &str,
    checkpoint: Option<Opened>,
    n: u64,
    owner: Option<Owner>,
    kept: bool,
) -> Result<Snapshot, Box<dyn Error>> {
    // There, read or not: its branches' journals point at it.
    fs::metadata(file).map_err(|e| format!("{file}: {e}"))?;
    let at = checkpoint.as_ref().map_or(0, |(.., at)| *at);
    let replayed = checkpoint.is_none() || n > at;
    let recorded = replayed.then(|| journal::read(file.as_ref())).transpose()?;
    let header = match &checkpoint {
        Some((_, header, ..)) => header.clone(),
        None => journal::parse(recorded.as_deref().expect("read for a boot"))?.0,
    };
    if !header.run.serve {
        return Err("not a live environment's journal".into());
    }
    let image = store::local_layers(data, &header.image)?;
    let state = match checkpoint {
        Some((mut input, _, parent, _)) => {
            Some((checkpoint::read(&mut input, &header, &image, kept)?, parent.end))
        }
        None => None,
    };
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.snap", random_hex(6)?));
    let ready = || -> Result<(picobox_vmm::VmState, Served), Box<dyn Error>> {
        close_inherited()?;
        // Its image by its digest, all a journal or checkpoint names, and
        // no parent: neither names an environment.
        let image_named = format!("sha256:{}", header.image);
        let owner = owner.map(Owner::pidfd).transpose()?;
        let listener = listen_with_record(&path, &image_named, None, None, &[])?;
        let mut kept = Live::new(Server::new(listener, path.clone(), None, owner, image_named)?);
        // Its branches listen at addresses of their own; the guest's
        // listeners so far, never the host's here, are lost.
        kept.source.held = Held::Pending(Vec::new());
        kept.source.index = n; // its responses so far
        let (snapshot, end) = match &recorded {
            None => state.expect("a checkpoint at `n`"),
            Some(recorded) => {
                let mut vm = match state {
                    Some((state, _)) => state.resume()?,
                    None => crate::boot(&image, &header.run, false)?,
                };
                let mut replay =
                    Replay::new(Quiet, recorded)?.starting_at(at as usize)?.until(n as usize);
                if n > at {
                    match crate::run(&mut vm, &mut replay) {
                        Ok(Ran::Stopped) => {}
                        Ok(_) => return Err(format!("the journal has no event {n}").into()),
                        Err(e) => return Err(format!("replaying to event {n}: {e}").into()),
                    }
                }
                let cpu = vm.save_cpu()?;
                (vm.into_state(cpu), replay.end())
            }
        };
        // Its branches' recordings go on from what its VM was given.
        let journal = Some(Prefix { name: file.to_owned(), end });
        let header = header.clone();
        Ok((snapshot, Recorder { host: kept, out: self::journal(None)?, header, journal }))
    };
    forked(ready, |(snapshot, host)| -> ! { exit(serve_snapshot(snapshot, host)) })?;
    Ok(Snapshot { socket: path })
}

/// In a grandchild process, `ready`, then once it is, `serve` what it made,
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
            // A grandchild serves, so a long-lived starter keeps no zombie.
            // SAFETY: as the fork above.
            match unsafe { libc::fork() } {
                0 => {}
                -1 => {
                    let _ = write!(to_parent, "{}", io::Error::last_os_error());
                    // SAFETY: as below.
                    unsafe { libc::_exit(1) }
                }
                // SAFETY: an exit that runs and flushes nothing of ours.
                _ => unsafe { libc::_exit(0) },
            }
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
        // SAFETY: no status written (a null pointer).
        child => _ = unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) },
    }
    drop(to_parent);
    let mut status = String::new();
    from_child.read_to_string(&mut status)?;
    match status.as_str() {
        "up" => Ok(()),
        why => Err(format!("the environment didn't start: {why}").into()),
    }
}

/// A server lets go of its starter's terminal as its stdio and its group:
/// a process group of its own, so a Ctrl-C to the starter's group, or a
/// shell's SIGHUP to its jobs, doesn't reach it, and stdio /dev/null (a
/// harness reads its starter's output until it closes). Not a session of
/// its own (setsid): it never opens a terminal, and with autogroups on
/// (Linux's sched_autogroup_enabled, most distributions' default) a
/// session gets a scheduler task group, a cfs_rq and a sched entity for
/// each host CPU. So the servers one session starts share its autogroup's
/// CPU share, as its other processes do.
fn let_go() -> io::Result<()> {
    // SAFETY: no memory involved; this process's own group.
    unsafe { libc::setpgid(0, 0) };
    let null = File::options().read(true).write(true).open("/dev/null")?;
    for fd in 0..3 {
        // SAFETY: stdio's fds, which std's handles go on using: now
        // /dev/null, a file as good as the terminal they replace.
        unsafe { libc::dup2(null.as_raw_fd(), fd) };
    }
    Ok(())
}

/// End this process when `starter`, its parent, ends (`Owner::Pid`):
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

impl HostIo for Quiet {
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
