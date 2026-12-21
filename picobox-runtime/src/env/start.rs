//! Starting an environment, booted, in a process of its own; and a
//! snapshot of one, replayed to a point of its journal or restored from
//! a checkpoint.

use super::address::reserve_address;
use super::branch::{self, serve_snapshot};
use super::registry::{Parent, remove_gone};
use super::serve::{Outside, exit, exit_before_teardown, serve};
use super::{Env, Snapshot, name_of};
use super::{pidfd, private_file, random_hex};
use crate::Image;
use crate::checkpoint::Checkpoint;
use crate::journal::{self, Header, Prefix};
use crate::record::Recorder;
use crate::replay::Replay;
use crate::store;
use picobox_abi::{Channel, HUGE_PAGE_SIZE};
use picobox_client::Run;
use picobox_vmm::live::{HostIo, Live};
use picobox_vmm::{Ran, Vm, VmState};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process;

/// A planned run's image and header.
pub(super) type Planned = (Image, Header);

/// As `docker run`: the image and a run of it, whose config
/// decides the command (with `opts`' arguments and entrypoint over it), the
/// environment, and the directory; of the image `store::local` found (its
/// manifest's digest and its layers). The command may be empty: an
/// environment's, for none (`--entrypoint ''`, or an image with none).
pub fn plan(
    data: &Path,
    (hex, image): store::Stored,
    opts: &Run,
) -> Result<Planned, Box<dyn Error>> {
    let config = crate::image::config(data, &hex)?;
    let cmd = config.argv(&opts.args, opts.entrypoint.as_deref());
    let mut run = config.run(cmd);
    if let Some(dir) = &opts.workdir {
        run.exec.cwd.clone_from(dir);
    }
    if let Some(size) = &opts.memory {
        // Whole 2 MiB pages, the host's unit of RAM (`Memory::new`).
        run.ram = memory_size(size)?
            .checked_next_multiple_of(HUGE_PAGE_SIZE)
            .ok_or("RAM size too large")?;
    }
    // A journal is never written over, so what points at one (a branch,
    // a checkpoint beside it) finds its prefix as it was. A FIFO holds
    // nothing to point at.
    if let Some(file) = &opts.journal
        && Path::new(file).is_file()
    {
        return Err(format!("{file} exists: a journal is recorded to a new name").into());
    }
    Ok((image, Header { image: hex, run }))
}

/// A size as docker's `-m` takes it: bytes, or with b, k, m, or g.
pub fn memory_size(size: &str) -> Result<u64, Box<dyn Error>> {
    let digits = size.find(|c: char| !c.is_ascii_digit()).unwrap_or(size.len());
    let unit = match &size[digits..].to_ascii_lowercase()[..] {
        "" | "b" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return Err(format!("{size}: not a size (512m, 2g)").into()),
    };
    let n: u64 = size[..digits].parse().map_err(|_| format!("{size}: not a size"))?;
    Ok(n.checked_mul(unit).ok_or(format!("{size}: too large"))?)
}

/// `pbox run -d`: a new environment of the run `header` (`plan`'s of
/// `opts`), its command run in the background and the commands
/// asked of it served by its kernel (`Run::serve`), its VM served by a
/// process of its own until it is stopped. As `replay` and
/// `restore`, it forks: the caller must have one thread.
///
/// With an `owner` (`--end-with`), the pid of this process's parent, it
/// doesn't: this process serves the environment itself, printing its name
/// once it is up, and is killed when the owner ends (`end_with`); its
/// branches and snapshots end with the owner too (`Server::owner`).
pub fn run(
    data: &Path,
    image: &Image,
    mut header: Header,
    opts: Run,
    owner: Option<u32>,
) -> Result<Env, Box<dyn Error>> {
    header.run.serve = true;
    let name = opts.name.map_or_else(|| random_hex(6), Ok)?;
    // `pbox run -d` prints the name as a line, read back trimmed (`$(...)`)
    // and empty for a failed start.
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
    let journal = opts.journal.as_deref().map(absolute).transpose()?;
    // Held here, so with none free it fails before the fork; the child keeps it.
    let published = opts.publish != Some(false);
    let place = published.then(reserve_address).transpose()?;
    let addr = place.as_ref().map(|&(address, _)| address);
    // The environment ready to serve: its VM booted, its socket bound here
    // (so `pbox stop` can kill this pid if it is too busy to answer), and
    // its recording begun.
    let booted = |out, owner| -> Result<(Vm, Outside), Box<dyn Error>> {
        // From its record on, what is made here is removed by this process
        // if the start fails (by `Server`'s drop once there is one), never
        // by the starter, which may find a name another start took.
        let dest = branch::Launch {
            path: path.clone(),
            parent: None,
            owner,
            image: opts.image,
            console: None,
        };
        let mut server = dest.bind(&header.image, addr, &[])?;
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
    let ready = |owner| -> Result<(Vm, Outside), Box<dyn Error>> {
        // A journal this start opens it made (`journal` makes only new
        // files), so it goes with a start that fails; a FIFO, the caller's,
        // stays.
        let made = journal.as_deref().filter(|&file| !is_fifo(file));
        let out = self::journal(journal.as_deref())?;
        booted(out, owner).inspect_err(|_| _ = made.map(fs::remove_file))
    };
    start_server(&path, Start::api(owner), ready, serve_live)?;
    Ok(Env::open(data, name_of(&path))?)
}

fn serve_live((vm, host): (Vm, Outside)) -> ! {
    exit(serve(vm, host).map(exit_before_teardown))
}

/// `path` in full: an environment's journal is named so, as its
/// branches' and checkpoints' files are named after it.
fn absolute(path: &str) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// A client keeps its child. A detached launch returns a handle instead,
/// optionally tying the server to another process.
pub enum Start {
    Child(u32),
    Detached(Option<u32>),
}

impl Start {
    pub fn api(owner: Option<u32>) -> Self {
        owner.map_or(Self::Detached(None), Self::Child)
    }
}

/// A saved point to branch once or keep as a snapshot. The caller must
/// have one thread, as a detached start forks.
pub struct Saved<'a> {
    pub file: &'a str,
    /// An index selects a journal prefix. Without one, the file is a checkpoint.
    pub at: Option<usize>,
}

/// Replaying has already created the KVM VM a branch needs.
#[expect(clippy::large_enum_variant, reason = "one temporary on the host stack per start")]
enum Loaded {
    Running(Vm),
    Frozen(VmState),
}

impl Saved<'_> {
    /// Start one live environment, without publishing a temporary snapshot.
    pub fn branch(self, data: &Path, start: Start) -> Result<Env, Box<dyn Error>> {
        let path = saved_socket(data, "sock")?;
        let ready = |owner| {
            let (mut dest, source, loaded) = self.load(data, owner, &path)?;
            let vm = match loaded {
                Loaded::Running(mut vm) => {
                    // Replay can leave a whole installation's scratch space resident.
                    vm.memory.give_back(libc::MADV_DONTNEED);
                    vm
                }
                Loaded::Frozen(state) => state.resume()?,
            };
            let name = Path::new(self.file)
                .file_name()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
                .to_string_lossy()
                .into_owned();
            dest.parent = Some(Parent { name, index: source.index });
            dest.branch(vm, source)
        };
        start_server(&path, start, ready, serve_live)?;
        Ok(Env::open(data, name_of(&path))?)
    }

    /// Keep a frozen server for repeated branches.
    pub fn snapshot(self, data: &Path, start: Start) -> Result<Snapshot, Box<dyn Error>> {
        let path = saved_socket(data, "snap")?;
        let ready = |owner| {
            let (dest, source, loaded) = self.load(data, owner, &path)?;
            let state = match loaded {
                Loaded::Running(mut vm) => {
                    let cpu = vm.prepare_fork()?;
                    vm.into_state(cpu)
                }
                Loaded::Frozen(state) => state,
            };
            let server = dest.bind(&source.header.image, None, &[])?;
            Ok((branch::Snapshot { state, source }, server))
        };
        start_server(&path, start, ready, |(snapshot, server)| -> ! {
            exit(serve_snapshot(snapshot, server))
        })?;
        Ok(Snapshot::open(data, name_of(&path))?)
    }

    fn load(
        &self,
        data: &Path,
        owner: Option<OwnedFd>,
        path: &Path,
    ) -> Result<(branch::Launch, branch::Source, Loaded), Box<dyn Error>> {
        let file = self.file;
        let (file, checkpoint, n) = if let Some(at) = self.at {
            let file = absolute(file)?;
            let nearest = nearest_checkpoint(&file, at as u64)?;
            (file, nearest, at as u64)
        } else {
            let checkpoint =
                Checkpoint::open(File::open(file).map_err(|e| format!("{file}: {e}"))?)?;
            let journal = Path::new(file).with_file_name(&checkpoint.journal.name);
            let index = checkpoint.index;
            (absolute(&journal.to_string_lossy())?, Some(checkpoint), index)
        };
        // There, read or not: its branches' journals point at it.
        fs::metadata(&file).map_err(|e| format!("{file}: {e}"))?;
        let live_image = |header: &Header| {
            if !header.run.serve {
                return Err("not a live environment's journal".into());
            }
            store::local_image(data, &header.image)
        };
        let (header, loaded, end, is_branch) = match checkpoint {
            None => {
                let recorded = journal::read_from(file.as_ref(), 0)?;
                let (header, events) = journal::parse(&recorded.bytes)?;
                let image = live_image(&header)?;
                let vm = crate::boot(data, &image, &header.run, false)?;
                let replay = Replay::from_events(Quiet, events, 0, recorded.bytes.len() as u64);
                let (loaded, end) = replay_to(vm, replay, n)?;
                (header, loaded, end, recorded.is_branch)
            }
            Some(mut checkpoint) => {
                let image = live_image(&checkpoint.header)?;
                let state = checkpoint.read(data, &image)?;
                let (loaded, end) = if checkpoint.index < n {
                    let suffix = journal::read_from(file.as_ref(), checkpoint.journal.end)?;
                    let end = checkpoint.journal.end + suffix.bytes.len() as u64;
                    let replay =
                        Replay::from_events(Quiet, &suffix.bytes, checkpoint.index as usize, end);
                    replay_to(state.resume()?, replay, n)?
                } else {
                    (Loaded::Frozen(state), checkpoint.journal.end)
                };
                // A boot checkpoint can supply the prefix of a branch.
                let inherited = !Path::new(&file).ends_with(&checkpoint.journal.name);
                (checkpoint.header, loaded, end, inherited || checkpoint.journal.is_branch)
            }
        };
        let image = format!("sha256:{}", header.image);
        let dest =
            branch::Launch { path: path.to_owned(), image, owner, parent: None, console: None };
        let journal = Some(Prefix { name: file, end, is_branch });
        // Restores get an address of their own but inherit no host listeners.
        let listeners = Some(Vec::new());
        Ok((dest, branch::Source { header, journal, index: n, listeners }, loaded))
    }
}

fn saved_socket(data: &Path, kind: &str) -> io::Result<std::path::PathBuf> {
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}.{kind}", random_hex(6)?)))
}

/// The latest checkpoint on this history. A parent can keep recording
/// after a fork, so its index alone cannot tell whether we share it.
fn nearest_checkpoint(file: &str, n: u64) -> Result<Option<Checkpoint>, Box<dyn Error>> {
    let path = Path::new(file);
    let journal = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let dir = path.parent().unwrap();
    let mut candidates = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if name.ends_with(".checkpoint") && entry.file_type()?.is_file() {
            candidates.push(name);
        }
    }
    let mut nearest: Option<Checkpoint> = None;
    let mut name = journal.to_string_lossy().into_owned();
    let mut cut = u64::MAX;
    let mut may_branch = true;
    loop {
        let prefix = format!("{name}.");
        for found in &candidates {
            if !found.starts_with(&prefix) {
                continue;
            }
            // A root's prefix also matches unrelated branches.
            let Ok(file) = File::open(dir.join(found)) else { continue };
            let Ok(cp) = Checkpoint::open(file) else { continue };
            if cp.journal.name != name || cp.journal.end > cut || cp.index > n {
                continue;
            }
            if cp.index == n {
                return Ok(Some(cp));
            }
            if nearest.as_ref().is_none_or(|best| cp.index > best.index) {
                nearest = Some(cp);
            }
        }
        let path = dir.join(&name);
        if candidates.is_empty() || !may_branch || !path.is_file() {
            break;
        }
        let header = journal::read_field(&mut File::open(path)?)?;
        let journal::Origin::Branch(parent) = journal::origin(&header)? else { break };
        // A branch can rewind before its own parent's fork.
        cut = cut.min(parent.end);
        if nearest.as_ref().is_some_and(|cp| cp.journal.end >= cut) {
            break;
        }
        name = parent.name;
        may_branch = parent.is_branch;
    }
    Ok(nearest)
}

/// Stop at event count `n`, keeping the VM and its logical journal position.
fn replay_to(
    mut vm: Vm,
    replay: Replay<'_, Quiet>,
    n: u64,
) -> Result<(Loaded, u64), Box<dyn Error>> {
    let mut replay = replay.until(n as usize);
    if n != 0 {
        match crate::run(&mut vm, &mut replay) {
            Ok(Ran::Stopped) => {}
            Ok(_) => return Err(format!("the journal has no event {n}").into()),
            Err(e) => return Err(format!("replaying to event {n}: {e}").into()),
        }
    }
    Ok((Loaded::Running(vm), replay.end()))
}

/// A child serves in this process. Only a detached start forks and
/// returns to the caller. Bind the owner before loading or replaying.
fn start_server<T>(
    path: &Path,
    start: Start,
    ready: impl FnOnce(Option<OwnedFd>) -> Result<T, Box<dyn Error>>,
    serve: impl FnOnce(T) -> !,
) -> Result<(), Box<dyn Error>> {
    let prepare = |owner| {
        close_inherited()?;
        ready(owner)
    };
    let owner = match start {
        Start::Child(pid) => {
            end_with(pid)?;
            let state = prepare(Some(pidfd(pid)?))
                .map_err(|e| format!("the environment didn't start: {e}"))?;
            let_go(Some(name_of(path)))?;
            serve(state)
        }
        Start::Detached(owner) => owner.map(pidfd).transpose()?,
    };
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
            let ready = prepare(owner).and_then(|ready| {
                let_go(None)?;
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
fn let_go(name: Option<&str>) -> io::Result<()> {
    // SAFETY: no memory involved; this process's own group.
    unsafe { libc::setpgid(0, 0) };
    let null = File::options().read(true).write(true).open("/dev/null")?;
    if let Some(name) = name {
        writeln!(io::stdout(), "{name}")?;
        io::stdout().flush()?;
    }
    for fd in 0..3 {
        // SAFETY: stdio's fds, which std's handles go on using: now
        // /dev/null, a file as good as the terminal they replace.
        unsafe { libc::dup2(null.as_raw_fd(), fd) };
    }
    Ok(())
}

/// End this process when `starter`, its parent, ends:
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
