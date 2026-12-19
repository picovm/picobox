//! Starting an environment, booted, in a process of its own; and a
//! snapshot of one, replayed to a point of its journal or restored from
//! a checkpoint.

use super::address::reserve_address;
use super::branch::{self, serve_snapshot};
use super::client::{Env, Snapshot, Socket};
use super::list::{Parent, remove_gone};
use super::serve::{Outside, exit, exit_before_teardown, serve};
use super::{pidfd, private_file, random_hex};
use crate::ImageFile;
use crate::checkpoint::Checkpoint;
use crate::journal::{self, Header, Prefix};
use crate::record::Recorder;
use crate::replay::Replay;
use crate::store;
use picobox_abi::{Channel, HUGE_PAGE_SIZE};
use picobox_vmm::live::{HostIo, Live};
use picobox_vmm::{Ran, Vm, VmState};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process;

/// How an environment is started (`pbox run -d`'s flags but `-d`): its
/// run's (`header`) and its server's (`run`).
#[derive(Default)]
pub struct Options<'a> {
    /// `--journal`: its journal.
    pub journal: Option<&'a str>,
    pub entrypoint: Option<&'a str>,
    /// `--no-publish`: the guest's servers its own, at no address on the host.
    pub no_publish: bool,
    /// `--name`: its name (none: a random one).
    pub name: Option<&'a str>,
    pub workdir: Option<&'a str>,
    /// `-m`: RAM's size, in bytes.
    pub memory: Option<u64>,
    /// `--console`: the kernel's console, in `run/<name>.console` (a run's: on stderr).
    pub console: bool,
    /// `--end-with`: the pid of the process it, its branches, and its
    /// snapshots end with (`Server::owner`), its starter, this process's
    /// parent. This process then serves the environment itself (no fork),
    /// printing its name once it is up, killed when the starter ends
    /// (`end_with`). Its pidfd is opened at once, so an owner gone
    /// meanwhile is seen (its pid then perhaps another's).
    pub owner: Option<u32>,
}

/// A run planned: its image's layers, and its header.
pub(super) type Planned = (Vec<ImageFile>, Header);

/// As `docker run`: the image's layers and a run of it, whose config
/// decides the command (with `args` and `--entrypoint` overriding it), the
/// environment, and the directory; of the image `store::local` found (its
/// manifest's digest and its layers). The command may be empty: an
/// environment's, for none (`--entrypoint ''`, or an image with none).
pub fn plan(
    data: &Path,
    (hex, image): store::Stored,
    args: &[&str],
    opts: &Options,
) -> Result<Planned, Box<dyn Error>> {
    let config = crate::image::config(data, &hex)?;
    let cmd = config.argv(args, opts.entrypoint);
    let mut run = config.run(cmd);
    if let Some(dir) = opts.workdir {
        run.exec.cwd = dir.into();
    }
    if let Some(memory) = opts.memory {
        // Whole 2 MiB pages, the host's unit of RAM (`Memory::new`).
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
    Ok((image, Header { image: hex, run }))
}

/// `pbox run -d`: a new environment of the run `header` (`plan`'s of
/// `reference`), its command run in the background and the commands
/// asked of it served by its kernel (`Run::serve`), its VM served by a
/// process of its own until it is stopped. As `replay` and
/// `restore`, it forks: the caller must have one thread.
pub fn run(
    data: &Path,
    reference: &str,
    image: &[ImageFile],
    mut header: Header,
    opts: &Options,
) -> Result<Env, Box<dyn Error>> {
    header.run.serve = true;
    let name = opts.name.map_or_else(|| random_hex(6), |n| Ok(n.into()))?;
    // `pbox run -d` prints the name as a line, read back trimmed (`$(...)`)
    // and empty for a failed start (picobox-py's `started`).
    let is_name = !name.is_empty() && name.trim() == name && !name.contains('/');
    if !is_name {
        let why = "a name is not empty, with no '/' and no whitespace at its ends";
        return Err(format!("{name:?}: {why}").into());
    }
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.sock"));
    remove_gone(&path)?;
    if path.with_extension("json").exists() {
        return Err(format!("{name} exists (pbox rm -f {name})").into());
    }
    let journal = opts.journal.map(absolute).transpose()?;
    // Held here, so with none free it fails before the fork; the child keeps it.
    let place = if opts.no_publish { None } else { Some(reserve_address()?) };
    let addr = place.as_ref().map(|&(address, _)| address);
    let owner = opts.owner.map(pidfd).transpose()?;
    // The environment ready to serve: its VM booted, its socket bound here
    // (so `pbox stop` can kill this pid if it is too busy to answer), and
    // its recording begun.
    let booted = |out| -> Result<(Vm, Outside), Box<dyn Error>> {
        // From its record on, what is made here is removed by this process
        // if the start fails (by `Server`'s drop once there is one), never
        // by the starter, which may find a name another start took.
        let dest = branch::Launch {
            path: path.clone(),
            parent: None,
            owner,
            image: reference.to_owned(),
            console: None,
        };
        let mut server = dest.bind(addr, &[])?;
        if opts.console {
            server.console = Some(File::create(path.with_extension("console"))?);
        }
        let mut env = Live::new(server);
        if let Some((address, socket)) = place {
            env.net.listen_at = Some(address);
            env.source.held = Some(socket);
        }
        let vm = crate::boot(data, image, &header.run, opts.console)?;
        Ok((vm, Recorder::new(env, out, &header, journal.clone())?))
    };
    let ready = || -> Result<(Vm, Outside), Box<dyn Error>> {
        close_inherited()?;
        // A journal this start opens it made (`journal` makes only new
        // files), so it goes with a start that fails; a FIFO, the caller's,
        // stays.
        let made = journal.as_deref().filter(|&file| !is_fifo(file));
        let out = self::journal(journal.as_deref())?;
        booted(out).inspect_err(|_| _ = made.map(fs::remove_file))
    };
    let served = |(vm, host)| -> ! { exit(serve(vm, host).map(exit_before_teardown)) };
    if let Some(starter) = opts.owner {
        end_with(starter)?;
        let ready = ready().map_err(|e| format!("the environment didn't start: {e}"))?;
        println!("{name}");
        io::stdout().flush()?;
        if let_go().is_err() {
            process::exit(1);
        }
        served(ready)
    }
    start_server(ready, served)?;
    Ok(Env { socket: Socket::open(path)? })
}

/// `path` in full: an environment's journal is named so, as its
/// branches' and checkpoints' files are named after it.
fn absolute(path: &str) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// A saved point to branch once or keep as a snapshot. Both operations
/// fork a server and require a single-threaded caller.
#[derive(Clone, Copy)]
pub enum Saved<'a> {
    Checkpoint(&'a str),
    Journal { file: &'a str, at: usize },
}

impl Saved<'_> {
    /// Start one live environment, without publishing a temporary snapshot.
    pub fn branch(self, data: &Path, owner: Option<u32>) -> Result<Env, Box<dyn Error>> {
        let path = saved_socket(data, "sock")?;
        let ready = || {
            let (mut dest, snapshot) = self.load(data, owner, &path)?;
            let file = match self {
                Self::Checkpoint(file) | Self::Journal { file, .. } => file,
            };
            let name = Path::new(file)
                .file_name()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
                .to_string_lossy()
                .into_owned();
            dest.parent = Some(Parent { name, index: snapshot.index });
            dest.branch(snapshot)
        };
        start_server(ready, |(vm, host)| -> ! { exit(serve(vm, host).map(exit_before_teardown)) })?;
        Ok(Env { socket: Socket::open(path)? })
    }

    /// Keep a frozen server for repeated branches.
    pub fn snapshot(self, data: &Path, owner: Option<u32>) -> Result<Snapshot, Box<dyn Error>> {
        let path = saved_socket(data, "snap")?;
        let ready = || {
            let (dest, snapshot) = self.load(data, owner, &path)?;
            Ok((snapshot, dest.bind(None, &[])?))
        };
        start_server(ready, |(snapshot, server)| -> ! { exit(serve_snapshot(snapshot, server)) })?;
        Ok(Snapshot { socket: Socket::open(path)? })
    }

    fn load(
        self,
        data: &Path,
        owner: Option<u32>,
        path: &Path,
    ) -> Result<(branch::Launch, branch::Snapshot), Box<dyn Error>> {
        close_inherited()?;
        let owner = owner.map(pidfd).transpose()?;
        let (file, checkpoint, n) = match self {
            Self::Journal { file, at } => {
                let file = absolute(file)?;
                let nearest = nearest_checkpoint(&file, at as u64)?;
                (file, nearest, at as u64)
            }
            Self::Checkpoint(file) => {
                let checkpoint =
                    Checkpoint::open(File::open(file).map_err(|e| format!("{file}: {e}"))?)?;
                let journal = Path::new(file).with_file_name(&checkpoint.journal.name);
                let index = checkpoint.index;
                (absolute(&journal.to_string_lossy())?, Some(checkpoint), index)
            }
        };
        // There, read or not: its branches' journals point at it.
        fs::metadata(&file).map_err(|e| format!("{file}: {e}"))?;
        let live_image = |header: &Header| {
            if !header.run.serve {
                return Err("not a live environment's journal".into());
            }
            store::local_layers(data, &header.image)
        };
        let (header, state, end) = match checkpoint {
            None => {
                let recorded = journal::read(file.as_ref())?;
                let header = journal::parse(&recorded)?.0;
                let image = live_image(&header)?;
                let vm = crate::boot(data, &image, &header.run, false)?;
                let (state, end) = replay_to(vm, &recorded, 0, n)?;
                (header, state, end)
            }
            Some(mut checkpoint) => {
                let image = live_image(&checkpoint.header)?;
                let state = checkpoint.read(data, &image)?;
                let (state, end) = if checkpoint.index < n {
                    let recorded = journal::read(file.as_ref())?;
                    replay_to(state.resume()?, &recorded, checkpoint.index, n)?
                } else {
                    (state, checkpoint.journal.end)
                };
                (checkpoint.header, state, end)
            }
        };
        let image = format!("sha256:{}", header.image);
        let dest =
            branch::Launch { path: path.to_owned(), image, owner, parent: None, console: None };
        let journal = Some(Prefix { name: file, end });
        // Restores get an address of their own but inherit no host listeners.
        let listeners = Some(Vec::new());
        Ok((dest, branch::Snapshot { state, header, journal, index: n, listeners }))
    }
}

fn saved_socket(data: &Path, kind: &str) -> io::Result<std::path::PathBuf> {
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}.{kind}", random_hex(6)?)))
}

/// The last checkpoint at or before event n of this journal.
fn nearest_checkpoint(file: &str, n: u64) -> io::Result<Option<Checkpoint>> {
    let path = Path::new(file);
    let journal = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
        .to_string_lossy();
    let name = format!("{journal}.");
    let mut nearest: Option<Checkpoint> = None;
    for entry in fs::read_dir(path.parent().unwrap())? {
        let path = entry?.path();
        let found = path.file_name().unwrap().to_string_lossy();
        if !(found.starts_with(&name) && found.ends_with(".checkpoint")) {
            continue;
        }
        let Ok(checkpoint) = Checkpoint::open(File::open(&path)?) else { continue };
        // One of another journal (a branch's, named so) is passed over.
        if checkpoint.journal.name != journal {
            continue;
        }
        let index = checkpoint.index;
        if index <= n && nearest.as_ref().is_none_or(|nearest| index > nearest.index) {
            nearest = Some(checkpoint);
        }
    }
    Ok(nearest)
}

/// `vm`, at index `at` of the journal `recorded`, replayed to its first
/// `n` events, stopped there: its state and the journal's end there.
fn replay_to(
    mut vm: Vm,
    recorded: &[u8],
    at: u64,
    n: u64,
) -> Result<(VmState, u64), Box<dyn Error>> {
    let mut replay = Replay::new(Quiet, recorded)?.starting_at(at as usize)?.until(n as usize);
    if n > at {
        match crate::run(&mut vm, &mut replay) {
            Ok(Ran::Stopped) => {}
            Ok(_) => return Err(format!("the journal has no event {n}").into()),
            Err(e) => return Err(format!("replaying to event {n}: {e}").into()),
        }
    }
    let cpu = vm.prepare_fork()?;
    Ok((vm.into_state(cpu), replay.end()))
}

/// In a grandchild process, `ready`, then once it is, `serve` what it made,
/// never returning, after letting go of our stdio; Ok once it is up, else
/// why not. The caller must have one thread.
fn start_server<T>(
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

/// A server lets go of its starter's terminal: a process group of its
/// own, so a Ctrl-C or a shell's SIGHUP doesn't reach it, and stdio
/// /dev/null (a harness reads its starter's output until it closes). Not a
/// session of its own (setsid): with autogroups on, a session gets its own
/// scheduler group per host CPU, and the servers would no longer share
/// their starter's session's CPU share.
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

/// End this process when `starter`, its parent, ends (`Options::owner`):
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

/// The fds our caller left open (a flock'd lock, say), which an
/// environment would otherwise hold for as long as it lives; Firecracker's
/// jailer closes them too. Inherited fds are the ones without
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

fn is_fifo(path: &str) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_fifo())
}

/// Where an environment's journal goes: `--journal`'s file, or nowhere
/// (one is recorded either way, so both run the same code).
pub fn journal(file: Option<&str>) -> io::Result<Box<dyn Write>> {
    match file {
        // A FIFO the caller made, to read the journal as it is written.
        Some(file) if is_fifo(file) => Ok(Box::new(File::options().write(true).open(file)?)),
        Some(file) => Ok(Box::new(private_file(file)?)),
        None => Ok(Box::new(io::sink())),
    }
}
