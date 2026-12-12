//! Live environments, as `docker run -d` / `docker exec` make them: the VM
//! runs a small command server, a shell script, which reads commands on
//! its stdin and runs them one at a time, their output (stderr merged) and
//! exit code going out on its console. So the commands and their output
//! are the VM's stdin and output, journaled like any, and the kernel knows
//! nothing of them.
//!
//! A command goes to the guest as lines: the directory (empty for the
//! server's), the argument count, the arguments, each with `\` and
//! newline escaped as `\\` and `\n`, and its stdin's byte count; then
//! those bytes. After its output comes `<nonce> <exit code>\n`; the nonce
//! is random per environment, so output doesn't fake it, and split in the
//! script (`command`), so the server's own argv, which `ps auxww` prints,
//! doesn't hold it whole. Clients (`Env`) reach the environment's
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

use crate::checkpoint;
use crate::journal::{self, Header, Record, Replay};
use crate::respond::{AfterBranch, Live, Net, Source};
use crate::store;
use crate::{Frozen, Layer};
use kernook_abi::{HUGE_PAGE_SIZE, Stream};
use kernook_vmm::{Ran, Vm};
use serde_json::{Value, json};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

/// The server: the environment's own command (as `docker run -d`'s) runs in
/// the background with its output dropped, then each command in a
/// subshell, its stdin the bytes that came with it (none: empty, with no
/// process to feed it). POSIX sh (and `head -c`, which busybox and
/// coreutils have), so it runs on any image. `IFS=` keeps a line's
/// leading and trailing blanks. busybox's `head -c` reads past its count
/// on a pipe: harmless here, since `Server::stdin` gives no byte past the
/// command's. The command is `exec`'d in a subshell of its own, so a
/// builtin (`exit`) can't skip the drain.
const SERVER: &str = r#""$@" </dev/null >/dev/null 2>&1 &
unescape() { case $1 in *\\*) v=$(printf '%bx' "$1"); v=${v%x} ;; *) v=$1 ;; esac; }
while IFS= read -r cwd && IFS= read -r n; do
  set --
  while [ "$n" -gt 0 ]; do IFS= read -r a; unescape "$a"; set -- "$@" "$v"; n=$((n - 1)); done
  IFS= read -r len
  unescape "$cwd"
  if [ "$len" -gt 0 ]; then
    # All of stdin read, whatever the command takes: the next command follows.
    head -c "$len" | (cd "${v:-.}" && (exec "$@"); s=$?; cat > /dev/null; exit $s)
  else
    (if [ -n "$v" ]; then cd "$v" || exit; fi; exec "$@") </dev/null
  fi
  echo "NONCE $?"
done
"#;

/// The guest's command for an environment running `cmd`: the nonce goes
/// in its script as two halves, `ab""cd`, which the shell joins.
pub fn command(nonce: &str, cmd: &[String]) -> Vec<String> {
    let (first, second) = nonce.split_at(nonce.len() / 2);
    let script = SERVER.replace("NONCE", &format!("{first}\"\"{second}"));
    let head = ["/bin/sh", "-c", &script, "sh"].map(String::from);
    head.into_iter().chain(cmd.iter().cloned()).collect()
}

/// The nonce of an environment's guest command (`command`'s): in its
/// script where the template has `NONCE`, up to the space after it, its
/// halves joined; None if `cmd` is no environment's (a journal of `nook
/// run` without `-d`).
pub fn nonce(cmd: &[String]) -> Option<String> {
    let at = SERVER.find("NONCE").unwrap();
    let script = cmd.get(2).filter(|s| s.starts_with(&SERVER[..at]))?;
    let split = script[at..].split(' ').next()?;
    Some(split.replace("\"\"", ""))
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

/// A command's request: its length (a u64), its lines for the server,
/// then its stdin. The length tells a request whole from one cut short
/// (its client killed while writing it), which the server drops.
fn request(cwd: &str, argv: &[String], stdin: &[u8]) -> Vec<u8> {
    let mut lines = vec![escape(cwd), argv.len().to_string()];
    lines.extend(argv.iter().map(|a| escape(a)));
    lines.push(stdin.len().to_string());
    let body = [(lines.join("\n") + "\n").as_bytes(), stdin].concat();
    [&[Ask::Exec.byte()][..], &(body.len() as u64).to_le_bytes(), &body].concat()
}

/// What a client asks of the control socket, its request's first byte.
#[derive(Clone, Copy, PartialEq)]
enum Ask {
    /// Run a command (`request`).
    Exec,
    Branch,
    Snapshot,
    /// Write a checkpoint (a recorded environment's).
    Checkpoint,
    Stop,
}

impl Ask {
    fn byte(self) -> u8 {
        match self {
            Ask::Exec => b'x',
            Ask::Branch => b'b',
            Ask::Snapshot => b'k',
            Ask::Checkpoint => b'c',
            Ask::Stop => b's',
        }
    }

    fn from(byte: u8) -> Option<Ask> {
        match byte {
            b'x' => Some(Ask::Exec),
            b'b' => Some(Ask::Branch),
            b'k' => Some(Ask::Snapshot),
            b'c' => Some(Ask::Checkpoint),
            b's' => Some(Ask::Stop),
            _ => None,
        }
    }
}

/// The tags of a command's answer: its chunks, `Stdout` or `Stderr`, a
/// u32 length, and the bytes, then `Exited`, an i32 code and a u64
/// position.
#[derive(Clone, Copy, PartialEq)]
enum ExecReply {
    Stdout,
    Stderr,
    Exited,
}

impl ExecReply {
    fn byte(self) -> u8 {
        match self {
            ExecReply::Stdout => b'o',
            ExecReply::Stderr => b'e',
            ExecReply::Exited => b'x',
        }
    }

    fn from(byte: u8) -> Option<ExecReply> {
        match byte {
            b'o' => Some(ExecReply::Stdout),
            b'e' => Some(ExecReply::Stderr),
            b'x' => Some(ExecReply::Exited),
            _ => None,
        }
    }
}

/// A stop's two answers (`stop`), an environment's or a snapshot's.
#[derive(Clone, Copy, PartialEq)]
enum StopReply {
    /// The server has taken the stop.
    Taken,
    /// The server has ended, its journal whole.
    Stopped,
}

impl StopReply {
    fn byte(self) -> u8 {
        match self {
            StopReply::Taken => b't',
            StopReply::Stopped => b's',
        }
    }

    fn from(byte: u8) -> Option<StopReply> {
        match byte {
            b't' => Some(StopReply::Taken),
            b's' => Some(StopReply::Stopped),
            _ => None,
        }
    }
}

/// The host side of a live environment: commands from clients become the
/// VM's stdin, and its output goes back to the client that asked.
pub struct Server {
    listener: UnixListener,
    /// The control socket's path, removed when the environment is gone.
    path: PathBuf,
    marker: Vec<u8>,
    /// What the guest hasn't read yet of the current command.
    request: Vec<u8>,
    /// The client of the command running, if it is still there.
    client: Option<UnixStream>,
    /// Output not yet sent: it may end in part of the marker.
    out: Vec<u8>,
    /// The client that asked to stop, told `Stopped` once the journal is
    /// whole.
    stopper: Option<UnixStream>,
    /// What paused the VM, a branch, snapshot, or checkpoint, and the
    /// client that asked, answered by the copy.
    paused_by: Option<(Ask, UnixStream)>,
    /// The kernel's log, with `--log`: `<id>.log` beside the control socket.
    log: Option<File>,
    /// With `--addr`, what holds the address for this environment alone
    /// (`hold_address`); a copy doesn't keep it.
    pub address: Option<UdpSocket>,
    /// The responses the VM has been given, its journal's (`--at`'s)
    /// position: a copy's goes on from its original's, as its journal does.
    pub at: u64,
    /// With `--end-with`, a pidfd of its owner, the process that started
    /// it (a copy's: its original's, inherited): readable once the owner
    /// has ended, and then the server ends too (`stdin`, `keep`).
    owner: Option<OwnedFd>,
    /// What its idle wait polls (`stdin_fd`): an epoll of the listener and
    /// the owner's pidfd (`waits`).
    wait: OwnedFd,
    /// Its image, as its record names it (`publish`), which its copies'
    /// name too.
    image: String,
}

impl Server {
    pub fn new(
        listener: UnixListener,
        path: PathBuf,
        nonce: &str,
        log: Option<File>,
        owner: Option<OwnedFd>,
        image: String,
    ) -> io::Result<Self> {
        Ok(Server {
            image,
            wait: waits(&listener, owner.as_ref())?,
            owner,
            listener,
            path,
            marker: format!("{nonce} ").into_bytes(),
            request: Vec::new(),
            client: None,
            out: Vec::new(),
            stopper: None,
            paused_by: None,
            log,
            address: None,
            at: 0,
        })
    }

    /// Whether the owner (`--end-with`'s) has ended.
    fn orphaned(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| readable(owner.as_raw_fd(), 0))
    }

    fn send(&mut self, tag: ExecReply, bytes: &[u8]) {
        let ok = self.client.as_mut().is_some_and(|c| {
            let len = (bytes.len() as u32).to_le_bytes();
            c.write_all(&[tag.byte()])
                .and_then(|_| c.write_all(&len))
                .and_then(|_| c.write_all(bytes))
                .is_ok()
        });
        if !ok {
            self.client = None; // gone (timed out): the command runs on
        }
    }

    /// The command's output, up to the marker that ends it: then its
    /// exit code goes to the client.
    fn output(&mut self, bytes: &[u8]) {
        self.out.extend(bytes);
        let found = self.out.windows(self.marker.len()).position(|w| w == self.marker);
        let Some(at) = found else {
            // Keep what could be the start of a marker.
            let keep = self.out.len().min(self.marker.len() - 1);
            let sent: Vec<u8> = self.out.drain(..self.out.len() - keep).collect();
            if !sent.is_empty() {
                self.send(ExecReply::Stdout, &sent);
            }
            return;
        };
        let rest = &self.out[at + self.marker.len()..];
        let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
            return; // the exit code is still coming
        };
        let code: i32 = String::from_utf8_lossy(&rest[..nl]).parse().unwrap_or(-1);
        let output: Vec<u8> = self.out[..at].to_vec();
        self.out.clear();
        if !output.is_empty() {
            self.send(ExecReply::Stdout, &output);
        }
        if let Some(mut c) = self.client.take() {
            let _ = c.write_all(&[ExecReply::Exited.byte()]);
            let _ = c.write_all(&code.to_le_bytes());
            let _ = c.write_all(&self.at.to_le_bytes());
        }
    }

    /// The command's errors, after what it wrote before them: the output
    /// kept back in case it began the marker can't (the marker comes only
    /// once the command is done).
    fn errors(&mut self, bytes: &[u8]) {
        let kept = std::mem::take(&mut self.out);
        if !kept.is_empty() {
            self.send(ExecReply::Stdout, &kept);
        }
        self.send(ExecReply::Stderr, bytes);
    }
}

impl Source for Server {
    fn output(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        match (stream, &mut self.log) {
            (Stream::Stdout, _) => self.output(bytes),
            (Stream::Stderr, _) => self.errors(bytes),
            (_, Some(log)) => log.write_all(bytes)?,
            (_, None) => {}
        }
        Ok(())
    }

    /// The server asks for its next command: a client's, if one is
    /// there; if not, the guest runs on and waits for one (`stdin_fd`).
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        while self.request.is_empty() {
            if !readable(self.stdin_fd(), 0) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if self.orphaned() {
                return Ok(Some(0)); // end of input, as a stop's
            }
            let Ok((mut client, _)) = self.listener.accept() else {
                // Out of fds (EMFILE, the guest's sockets at the hard
                // limit): the client waits, and the guest runs on.
                return Err(io::ErrorKind::WouldBlock.into());
            };
            let mut ask = Vec::new();
            if client.read_to_end(&mut ask).is_err() {
                continue; // a client gone: the next one's
            }
            let Some((&first, request)) = ask.split_first() else { continue };
            match Ask::from(first) {
                Some(Ask::Exec) => {
                    let Some((len, request)) = request.split_first_chunk() else { continue };
                    if u64::from_le_bytes(*len) != request.len() as u64 {
                        continue; // cut short
                    }
                    self.request = request.to_vec();
                    self.client = Some(client);
                }
                Some(Ask::Stop) => {
                    let _ = client.write_all(&[StopReply::Taken.byte()]);
                    self.stopper = Some(client);
                    return Ok(Some(0)); // end of input: the server exits, and the VM
                }
                Some(ask @ (Ask::Branch | Ask::Snapshot | Ask::Checkpoint)) => {
                    // Nothing yet, and the VM stops: it goes on waiting.
                    self.paused_by = Some((ask, client));
                    return Ok(None);
                }
                None => {}
            }
        }
        let n = buf.len().min(self.request.len());
        buf[..n].copy_from_slice(&self.request[..n]);
        self.request.drain(..n);
        Ok(Some(n))
    }

    fn stdin_fd(&self) -> i32 {
        self.wait.as_raw_fd()
    }

    fn responded(&mut self) {
        self.at += 1;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = unpublish(&self.path);
    }
}

type Served = Record<Live<Server>, Box<dyn Write>>;

/// Serve an environment: run its VM until a client stops it, branching it
/// or keeping a snapshot of it when one asks. The copy (a branch, `copy`)
/// or the snapshot (`keep`), in a new process, gets a new id and socket
/// beside ours. A copy journals to a file of its own, a branch of
/// `record` (if any, a full path) as far as it is; a snapshot keeps that point for its
/// copies, its process the VM's state then. Returns once the VM is gone,
/// after answering the stop.
pub fn serve(mut vm: Vm, mut host: Served, record: Option<String>) -> Result<(), Box<dyn Error>> {
    // Copies and snapshots, our children, end with no one to wait for them.
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    loop {
        if let Ran::Exited(_) = crate::run(&mut vm, &mut host)? {
            break;
        }
        let (ask, client) = host.host().source.paused_by.take().expect("paused by a client");
        let kind = if ask == Ask::Branch { "sock" } else { "snap" };
        let ready = (|| -> Result<_, Box<dyn Error>> {
            let path = host.host().source.path.with_file_name(format!("{}.{kind}", random_hex(6)?));
            Ok((path, vm.save()?))
        })();
        // A request that fails fails alone: its client, dropped
        // unanswered, hears so, and the environment goes on.
        let Ok((path, state)) = ready else { continue };
        // Both copies give back their free memory at once, dropping it
        // (`AfterBranch`); a checkpoint's child writes it out and exits.
        if ask != Ask::Checkpoint {
            host.host().after_branch = AfterBranch::Cut;
        }
        // SAFETY: the server is one thread, so the child has every lock and
        // allocator state as it was.
        if unsafe { libc::fork() } == 0 {
            respond(ask, vm.freeze(state), host, record.clone(), path, client)
        } // the parent's client dropped: the child's responds, or none did
    }
    let mut env = host.finish()?;
    let stopper = env.source.stopper.take();
    drop(env); // its socket removed: the name is free once the stop returns
    if let Some(mut stopper) = stopper {
        let _ = stopper.write_all(&[StopReply::Stopped.byte()]);
    } // the stop's connection ended: it returns
    // KVM's teardown (closing the VM's fd waits for RCU, 15-20 ms) after
    // the answer, as `nook run` exits before it.
    drop(vm);
    Ok(())
}

/// A paused VM's forked child: answers `ask` (a copy, a snapshot, or a
/// checkpoint, which only a recorded environment has: unanswered, the
/// client fails) and exits, never returning into the parent's code
/// with its socket to remove. `from`: the journal (if any), which `host`
/// has recorded up to the pause.
fn respond(
    ask: Ask,
    snapshot: kernook_vmm::Frozen,
    host: Served,
    from: Option<String>,
    path: PathBuf,
    mut client: UnixStream,
) -> ! {
    let done = match (ask, from) {
        (Ask::Branch, from) => copy(snapshot, host, from, path, client),
        (Ask::Snapshot, from) => keep(snapshot, host, from, path, client),
        (_, Some(name)) => {
            let journal = host.so_far(&name);
            let written = checkpoint::write(&mut client, host.header(), &journal, &snapshot);
            written.map_err(Into::into)
        }
        (_, None) => Err("not recorded".into()),
    };
    process::exit(if done.is_ok() { 0 } else { 1 })
}

/// In a forked child, first: the parent's socket is not ours to remove
/// when we end (until `own` gives us one of our own), nor its VM's
/// sockets ours to use (our copies of them closed: in the copy, a call on
/// a channel dialed before is ECONNRESET). Returns what the copy's record
/// names as its source (`publish`): the parent's id and position.
fn disown(host: &mut Served) -> (String, u64) {
    let live = host.host();
    let parent = (id(&live.source.path).to_owned(), live.source.at);
    live.source.path = PathBuf::new();
    live.source.address = None;
    live.net = Net::default(); // a copy's servers are its own (no address)
    parent
}

/// A forked child's copy: `snapshot` a VM again, serving `path`, a new
/// socket, until it is stopped.
fn copy(
    snapshot: kernook_vmm::Frozen,
    mut host: Served,
    from: Option<String>,
    path: PathBuf,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let parent = disown(&mut host);
    let vm = snapshot.resume()?;
    let journal = own(&mut host, from, path, client, parent)?;
    let server = &mut host.host().source;
    if server.log.is_some() {
        // Its own, not interleaved with the original's.
        server.log = Some(File::create(server.path.with_extension("log"))?);
    }
    serve(vm, host, journal)
}

/// In a new copy or snapshot (after `disown`): serve at `path`, a new
/// socket, from now on, journaling (a copy, with `from`) to
/// `<journal>.<id>` (returned), a branch of `from`'s journal as far as
/// `host` had recorded it, nothing of it copied; then answer `client`
/// with the id, `path`'s stem. Its record (`publish`) names `parent`,
/// the source and its position.
/// The journal is written once the socket is ours, so a copy that fails
/// before it serves leaves none.
fn own(
    host: &mut Served,
    from: Option<String>,
    path: PathBuf,
    mut client: UnixStream,
    (parent, at): (String, u64),
) -> io::Result<Option<String>> {
    let id = path.file_stem().unwrap().to_string_lossy().into_owned();
    let server = &mut host.host().source;
    publish(&path, &server.image, Some((&parent, at)))?;
    let record = path.with_extension("json");
    server.listener = listen(&path).inspect_err(|_| _ = fs::remove_file(&record))?;
    server.path = path; // its socket's, which it removes from here on
    server.wait = waits(&server.listener, server.owner.as_ref())?;
    let journal = match from {
        Some(from) => {
            let journal = format!("{from}.{id}");
            host.branch(Box::new(private_file(&journal)?), &from)?;
            Some(journal)
        }
        None => None,
    };
    let _ = client.write_all(id.as_bytes());
    Ok(journal)
}

/// A snapshot's process: it holds `snapshot` (guest RAM and the disk,
/// shared copy-on-write with the environment, and no KVM VM) and serves
/// `path`, `<id>.snap` beside the environment's control socket: `b` makes a new
/// environment from it, and `s` ends it. Each copy resumes in a child, so
/// the snapshot stays for the next. It has no journal: `from`
/// is the environment's, `host` its recording as far as the snapshot,
/// and each copy's is a branch of it there (`own`), so a snapshot costs
/// the same whatever the journal's size.
fn keep(
    snapshot: kernook_vmm::Frozen,
    mut host: Served,
    from: Option<String>,
    path: PathBuf,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    let parent = disown(&mut host);
    own(&mut host, None, path, client, parent)?;
    loop {
        let server = &host.host().source;
        if !readable(server.wait.as_raw_fd(), -1) {
            continue; // a signal cut the wait short
        }
        if server.orphaned() {
            return Ok(()); // its socket removed with `host`, as a stop's
        }
        let Ok((mut client, _)) = server.listener.accept() else { continue };
        let mut ask = Vec::new();
        if client.read_to_end(&mut ask).is_err() {
            continue; // a client gone: the snapshot stays for the next
        }
        let one = match ask[..] {
            [byte] => Ask::from(byte),
            _ => None,
        };
        match one {
            Some(Ask::Branch) => {
                let Ok(id) = random_hex(6) else { continue };
                let path = host.host().source.path.with_file_name(format!("{id}.sock"));
                // The child answers (or fails to fork: nothing).
                // SAFETY: as `serve`'s fork.
                if unsafe { libc::fork() } == 0 {
                    respond(Ask::Branch, snapshot, host, from, path, client)
                }
            }
            Some(Ask::Stop) => {
                let _ = client.write_all(&[StopReply::Taken.byte()]);
                // Our memory freed and socket removed before `client` is
                // told.
                drop(snapshot);
                drop(host);
                let _ = client.write_all(&[StopReply::Stopped.byte()]);
                return Ok(());
            }
            _ => {}
        }
    }
}

/// A new file at `path` (emptied if there) that only its owner reads,
/// whatever the umask: a journal or checkpoint, which holds all that came
/// in (a password written through `nook exec -i` too).
pub fn private_file(path: impl AsRef<Path>) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options().write(true).create(true).truncate(true).mode(0o600).open(path)
}

/// `nook run -d --addr`'s address held for one environment: in 127/8,
/// not in 127.0.0.0/24 (127.0.0.1, where the host's services are, a
/// guest's gateway, and systemd-resolved's 127.0.0.53), and no other live
/// environment's. A UDP socket bound at
/// its port 65535 holds it (a guest's listeners are TCP), freed when the
/// environment's process ends.
fn hold_address(address: Ipv4Addr) -> io::Result<UdpSocket> {
    let [a, b, c, _] = address.octets();
    if a != 127 || (b, c) == (0, 0) {
        let why = format!("--addr {address}: not in 127/8 outside 127.0.0.0/24");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    let taken = |_| io::Error::other(format!("--addr {address}: another environment's"));
    UdpSocket::bind((address, 65535)).map_err(taken)
}

/// Random hex, for ids and nonces.
fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// How an environment is started (`nook run -d`'s flags but `-d`): its
/// run's (`header`) and its server's (`start`).
#[derive(Default)]
pub struct Options<'a> {
    /// `--record`: its journal.
    pub record: Option<&'a str>,
    pub entrypoint: Option<&'a str>,
    /// `--addr`: where the guest's servers are on the host (none: its own
    /// only).
    pub addr: Option<Ipv4Addr>,
    /// `--name`: its id (none: a random one).
    pub name: Option<&'a str>,
    pub workdir: Option<&'a str>,
    /// `-m`: RAM's size, in bytes.
    pub memory: Option<u64>,
    /// `--seed`: the random stream's seed (`time.md`), 0 by default.
    pub seed: u32,
    /// `--log`: the kernel's log, in `run/<id>.log` (a run's: on stderr).
    pub log: bool,
    /// `--end-with`: the starter's pid, this process's parent. This process
    /// serves the environment itself (no fork), printing its id on stdout
    /// once it is up and never returning, and it, its branches, and its
    /// snapshots end when the starter, their owner, does (`end_with`, and
    /// `Server::owner` for the copies, which outlive what they were copied
    /// from): a Python program's environments end with it.
    pub end_with: Option<u32>,
}

/// A run planned: its image's layers, and its header.
pub type Planned = (Vec<Layer>, Header);

/// As `docker run`: the image's layers and a run of it, whose config
/// decides the command (with `args` and `--entrypoint` overriding it), the
/// environment, and the directory. None if there is no command.
pub fn plan(
    data: &Path,
    image: &str,
    args: &[&str],
    opts: &Options,
) -> Result<Option<Planned>, Box<dyn Error>> {
    let (hex, image) = store::image(data, image)?;
    let config = store::config(data, &hex)?;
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
        // boundaries of guest memory (`Mmap::memory`).
        run.ram = memory.next_multiple_of(HUGE_PAGE_SIZE);
    }
    run.seed = opts.seed;
    // A journal is never written over, so what points at one (a branch,
    // a checkpoint anywhere) finds its prefix as it was. A FIFO holds
    // nothing to point at.
    if let Some(file) = opts.record
        && Path::new(file).is_file()
    {
        return Err(format!("{file} exists: a journal is recorded to a new name").into());
    }
    Ok(Some((image, Header { image: hex, run })))
}

/// `nook run -d`: a new environment of the run `header` (`plan`'s of
/// `reference`), its command under the command server (`command`), served
/// by a process of its own until it is stopped. As `replay_at` and
/// `restore`, it forks: the caller must have one thread.
pub fn start(
    data: &Path,
    reference: &str,
    image: &[Layer],
    mut header: Header,
    opts: &Options,
) -> Result<Env, Box<dyn Error>> {
    // The command server's marker, random per environment.
    header.run.cmd = command(&random_hex(8)?, &header.run.cmd);
    detach(data, image, &header, opts, Start::Boot { reference })
}

/// `nook branch <journal> --at <n>`: the recorded environment as it was
/// after its n-th response (a position: `journal::responses`), whatever the
/// guest was doing, live: a new environment's VM starts from the nearest
/// checkpoint of the journal at or before there (a file beside it named
/// `<journal>.<anything>.checkpoint` pointing at this journal), or
/// boots, replays the journal on to there, then serves as `start`'s do,
/// journaling to `<journal>.<id>`, a branch of the recording there (a
/// fork, as `start`'s).
pub fn replay_at(
    data: &Path,
    file: &str,
    n: usize,
    end_with: Option<u32>,
) -> Result<Env, Box<dyn Error>> {
    let journal = journal::read(file.as_ref())?;
    let (header, _) = journal::parse(&journal)?;
    let image = store::layers(data, &header.image)?;
    let mut nearest = None;
    let dir = Path::new(file).parent().unwrap();
    let name = format!("{}.", Path::new(file).file_name().unwrap().to_string_lossy());
    for entry in fs::read_dir(if dir.as_os_str().is_empty() { Path::new(".") } else { dir })? {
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
        let at = journal::responses(responses);
        if at <= n && nearest.as_ref().is_none_or(|(_, near)| at > *near) {
            nearest = Some((input, at));
        }
    }
    let state = match nearest {
        Some((mut input, at)) => {
            Some((Box::new(checkpoint::read(&mut input, &header, &image)?), at))
        }
        None => None,
    };
    let start = Start::Replay { file, journal: &journal, n, state };
    detach(data, &image, &header, &Options { end_with, ..Options::default() }, start)
}

/// `path` in full: an environment's journal is named so, as a checkpoint
/// of it, written anywhere, points at it by that name.
fn full(path: &str) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// `nook branch <file>`: a new environment from the checkpoint `file`, in
/// the image it names (which must be in the store: it names only the
/// digest), recorded on from the checkpoint's journal, a branch of it
/// there in `<journal>.<id>`; a fork, as `start`'s.
pub fn restore(data: &Path, file: &str, end_with: Option<u32>) -> Result<Env, Box<dyn Error>> {
    let mut input = BufReader::new(File::open(file).map_err(|e| format!("{file}: {e}"))?);
    let (header, parent) = checkpoint::header(&mut input)?;
    let image = store::layers(data, &header.image)
        .map_err(|e| format!("image sha256:{} (nook pull it): {e}", header.image))?;
    let state = Box::new(checkpoint::read(&mut input, &header, &image)?);
    let journal = parent.journal(Path::new("/"), &mut Vec::new())?; // named in full
    let n = journal::responses(journal::parse(&journal)?.1);
    let start = Start::Replay { file: &parent.name, journal: &journal, n, state: Some((state, n)) };
    detach(data, &image, &header, &Options { end_with, ..Options::default() }, start)
}

/// How `detach`'s VM begins: booted (`start`, of the image `reference`);
/// or a journal (its file and bytes, as `journal::read` gives them)
/// replayed to its `n`-th response, from a boot or from a checkpoint's
/// `state` at its position, and recorded on in `<file>.<id>`, a branch of
/// it there (`replay_at`, and `restore` with nothing to replay).
enum Start<'a> {
    Boot { reference: &'a str },
    Replay { file: &'a str, journal: &'a [u8], n: usize, state: Option<(Box<Frozen>, usize)> },
}

/// A child process boots the VM (or replays to `start`'s point) and serves
/// the environment (`serve`); the environment once it is up. The child
/// lets go of our stdout and stderr at once: a harness reads them until
/// they close.
fn detach(
    data: &Path,
    image: &[Layer],
    header: &Header,
    opts: &Options,
    start: Start,
) -> Result<Env, Box<dyn Error>> {
    let nonce = nonce(&header.run.cmd).ok_or("not a live environment's journal")?;
    let id = opts.name.map_or_else(|| random_hex(6), |n| Ok(n.into()))?;
    let dir = data.join("run");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{id}.sock"));
    let json = path.with_extension("json");
    if json.exists() && listed(&json).is_none() {
        let _ = unpublish(&path); // a gone server's, as `list` removes it
    }
    if path.exists() || json.exists() {
        return Err(format!("{id} exists (nook rm -f {id})").into());
    }
    let record = match start {
        Start::Replay { file, .. } => Some(full(&format!("{file}.{id}"))?),
        Start::Boot { .. } => opts.record.map(full).transpose()?,
    };
    // A replay's or a restore's image by its digest, all its journal or
    // checkpoint names, and no parent: neither names an environment.
    let image_named = match start {
        Start::Boot { reference } => reference.to_owned(),
        Start::Replay { .. } => format!("sha256:{}", header.image),
    };
    // Held here, so a taken address fails before the fork; the child keeps it.
    let address = opts.addr.map(hold_address).transpose()?;
    // The environment ready to serve: its VM booted (or replayed to its
    // point), its socket bound (so the socket names this process as its
    // peer: `nook stop` kills it by that pid if it is too busy to answer),
    // and its recording begun.
    let ready = || -> Result<(Vm, Served), Box<dyn Error>> {
        close_inherited()?;
        let out = journal(record.as_deref())?;
        let owner = opts.end_with.map(pidfd).transpose()?;
        // From its record on, what is made here is removed by this process
        // if the start fails (by `Server`'s drop once there is one), never
        // by the starter, which may find a name another start took.
        publish(&path, &image_named, None)?;
        let json = path.with_extension("json");
        let listener = listen(&path).inspect_err(|_| _ = fs::remove_file(&json))?;
        let mut server = Server::new(listener, path.clone(), &nonce, None, owner, image_named)?;
        if opts.log {
            server.log = Some(File::create(path.with_extension("log"))?);
        }
        let boot = || crate::boot(image, &header.run, opts.log);
        let mut env = Live::new(server);
        (env.source.address, env.net.listen_at) = (address, opts.addr);
        let (file, bytes, n, state) = match start {
            Start::Boot { .. } => return Ok((boot()?, Record::new(env, out, header)?)),
            Start::Replay { file, journal: bytes, n, state } => (file, bytes, n, state),
        };
        let (mut vm, at) = match state {
            Some((state, at)) => (state.resume()?, at),
            None => (boot()?, 0),
        };
        let mut replay = Replay::new(Quiet, bytes)?.from(at)?.until(n);
        if n > at {
            match crate::run(&mut vm, &mut replay) {
                Ok(Ran::Stopped) => {}
                Ok(_) => return Err(format!("the journal has no response {n}").into()),
                Err(e) => return Err(format!("replaying to response {n}: {e}").into()),
            }
        }
        // A replay's recording goes on from what its VM was given.
        env.source.at = n as u64; // its responses so far, replayed
        Ok((vm, replay.record(env, out, file)?))
    };
    if let Some(starter) = opts.end_with {
        end_with(starter)?;
        let (vm, host) = match ready() {
            Ok(ready) => ready,
            Err(e) => {
                // A journal begun for a start that failed (a replay's).
                let _ = record.as_deref().map(fs::remove_file);
                return Err(format!("the environment didn't start: {e}").into());
            }
        };
        println!("{id}");
        io::stdout().flush()?;
        if let_go().is_err() {
            process::exit(1);
        }
        serve_alone(vm, host, record)
    }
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
            let (vm, host) = match ready {
                Ok(ready) => ready,
                Err(e) => {
                    let _ = write!(to_parent, "{e}");
                    let _ = record.as_deref().map(fs::remove_file);
                    process::exit(1);
                }
            };
            let _ = to_parent.write_all(b"up");
            drop(to_parent);
            serve_alone(vm, host, record)
        }
        _ => {}
    }
    drop(to_parent);
    let mut status = String::new();
    from_child.read_to_string(&mut status)?;
    match status.as_str() {
        "up" => Ok(Env { socket: path }),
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

/// Serve the environment `host` is, in this process, until it is stopped,
/// then exit: never returning into the caller's code.
fn serve_alone(vm: Vm, host: Served, record: Option<String>) -> ! {
    process::exit(if serve(vm, host, record).is_err() { 1 } else { 0 })
}

/// A control socket listening at `path`, a new name: bound (and listening)
/// under a name of its own first, then linked there, so it is never at
/// `path` between its bind and its listen, when a connect is refused as at
/// a dead server's (`stale`); a name taken fails the link.
fn listen(path: &Path) -> io::Result<UnixListener> {
    let bound = path.with_extension(format!("{}.new", process::id()));
    let listener = UnixListener::bind(&bound)?;
    let linked = fs::hard_link(&bound, path);
    fs::remove_file(&bound)?;
    linked?;
    Ok(listener)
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

/// An epoll of `listener` and, if any, the owner's pidfd: what a server's
/// idle wait polls, readable once a client or the owner's end is there.
/// One pollable fd for the two, so the VMM's wait, which polls a single
/// `stdin_fd`, takes it as it is (respond.rs unchanged). Each copy makes
/// its own (a fork shares the epoll with its original).
fn waits(listener: &UnixListener, owner: Option<&OwnedFd>) -> io::Result<OwnedFd> {
    // SAFETY: no memory involved.
    let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epoll < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd, owned by nothing else.
    let epoll = unsafe { OwnedFd::from_raw_fd(epoll) };
    let owner = owner.map(|owner| owner.as_raw_fd());
    for fd in [Some(listener.as_raw_fd()), owner].into_iter().flatten() {
        let mut event = libc::epoll_event { events: libc::EPOLLIN as u32, u64: 0 };
        // SAFETY: one event, `event`, which the kernel reads.
        if unsafe { libc::epoll_ctl(epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(epoll)
}

/// Whether `fd` is readable within `ms` milliseconds (-1: waiting as long
/// as it takes; false if a signal cut the wait short).
fn readable(fd: i32, ms: i32) -> bool {
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, `ready`.
    unsafe { libc::poll(&mut ready, 1, ms) > 0 }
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

/// A replay's host to its point (`replay_at`): output dropped, no stdin.
struct Quiet;

impl Source for Quiet {
    fn output(&mut self, _: Stream, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

/// Where a run's journal goes: `--record`'s file, or nowhere (a run is
/// recorded either way, so both run the same code).
pub fn journal(record: Option<&str>) -> io::Result<Box<dyn Write>> {
    match record {
        Some(file) => Ok(Box::new(private_file(file)?)),
        None => Ok(Box::new(io::sink())),
    }
}

/// A live environment, what `nook exec`, `nook branch`, `nook snapshot`,
/// `nook checkpoint`, and `nook stop` take: requests on its control
/// socket, `<id>.sock`.
#[derive(Clone)]
pub struct Env {
    pub socket: PathBuf,
}

/// A snapshot of a live environment (`Env::snapshot`): it runs nothing,
/// and makes environments in its state (`branch`) until it is stopped.
/// Its control socket is `<id>.snap`.
pub struct Snapshot {
    pub socket: PathBuf,
}

impl Env {
    /// The live environment `id`, in the data directory `data` (a
    /// snapshot's id is none).
    pub fn open(data: &Path, id: &str) -> io::Result<Env> {
        Ok(Env { socket: socket(data, id, "sock")? })
    }

    pub fn id(&self) -> &str {
        id(&self.socket)
    }

    /// Run `argv` in directory `cwd` (empty: the environment's), `stdin`
    /// its input, writing its output to `out` and its errors to `err` as
    /// they come; returns its exit code and the journal position after it
    /// (`Server::at`).
    pub fn exec(
        &self,
        cwd: &str,
        argv: &[String],
        stdin: &[u8],
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<(i32, u64)> {
        let mut s = ask(&self.socket, &request(cwd, argv, stdin))?;
        let mut tag = [0u8];
        let mut word = [0u8; 4];
        loop {
            let ended = "the command ended unfinished";
            s.read_exact(&mut tag).map_err(|_| io::Error::other(ended))?;
            s.read_exact(&mut word)?;
            let reply = ExecReply::from(tag[0]);
            if reply == Some(ExecReply::Exited) {
                let mut position = [0u8; 8];
                s.read_exact(&mut position)?;
                return Ok((i32::from_le_bytes(word), u64::from_le_bytes(position)));
            }
            let mut chunk = vec![0; u32::from_le_bytes(word) as usize];
            s.read_exact(&mut chunk)?;
            let to: &mut dyn Write = if reply == Some(ExecReply::Stderr) { err } else { out };
            to.write_all(&chunk)?;
            to.flush()?;
        }
    }

    /// A new environment beside this one, in its state between commands.
    pub fn branch(&self) -> io::Result<Env> {
        branch(&self.socket)
    }

    /// A snapshot of the environment, which makes environments in this
    /// state: it can be branched or stopped, and runs no command.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        Ok(Snapshot { socket: copy_of(&self.socket, Ask::Snapshot)? })
    }

    /// Write the environment's state, between commands (it goes on once
    /// the state is read), to `out` as a checkpoint (`checkpoint`); one
    /// that doesn't end in `checkpoint::END` was cut short (the writer
    /// failed, or was killed) or refused (an unrecorded environment's).
    pub fn checkpoint(&self, out: &mut dyn Write) -> io::Result<()> {
        let mut s = ask(&self.socket, &[Ask::Checkpoint.byte()])?;
        let mut buf = vec![0; 1 << 16];
        let mut tail: Vec<u8> = Vec::new(); // the stream's last bytes
        loop {
            let n = s.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            tail.extend(&buf[..n]);
            tail.drain(..tail.len().saturating_sub(checkpoint::END.len()));
        }
        if tail != checkpoint::END {
            let why = "the checkpoint failed (only a recorded environment has one)";
            return Err(io::Error::other(why));
        }
        out.flush()
    }

    /// `checkpoint` to `file`, a new one as a journal is (it may be one):
    /// `nook checkpoint`'s. A file left by a failure is removed.
    pub fn checkpoint_to(&self, file: &Path) -> Result<(), Box<dyn Error>> {
        if file.exists() {
            let exists =
                format!("{} exists: a checkpoint is written to a new name", file.display());
            return Err(exists.into());
        }
        let written = self.checkpoint(&mut private_file(file)?);
        if written.is_err() {
            let _ = fs::remove_file(file);
        }
        Ok(written?)
    }

    /// End the environment (`stop`).
    pub fn stop(&self) -> io::Result<()> {
        stop(&self.socket)
    }
}

impl Snapshot {
    /// The snapshot `id`, in the data directory `data`.
    pub fn open(data: &Path, id: &str) -> io::Result<Snapshot> {
        Ok(Snapshot { socket: socket(data, id, "snap")? })
    }

    pub fn id(&self) -> &str {
        id(&self.socket)
    }

    /// A new environment in the snapshot's state.
    pub fn branch(&self) -> io::Result<Env> {
        branch(&self.socket)
    }

    /// End the snapshot, freeing its memory (`stop`).
    pub fn stop(&self) -> io::Result<()> {
        stop(&self.socket)
    }
}

/// The id of the environment or snapshot whose control socket is `socket`.
fn id(socket: &Path) -> &str {
    socket.file_stem().unwrap().to_str().unwrap()
}

/// A new environment from the one or the snapshot at `socket`.
fn branch(socket: &Path) -> io::Result<Env> {
    Ok(Env { socket: copy_of(socket, Ask::Branch)? })
}

/// `ask`'s answer from the server at `socket` (a branch or a snapshot),
/// the id of a copy, whose socket is `<id>.sock` or `<id>.snap` (none: the
/// copy failed).
fn copy_of(socket: &Path, ask: Ask) -> io::Result<PathBuf> {
    let (kind, what) = if ask == Ask::Branch { ("sock", "branch") } else { ("snap", "snapshot") };
    let mut id = String::new();
    self::ask(socket, &[ask.byte()])?.read_to_string(&mut id)?;
    if id.is_empty() {
        return Err(io::Error::other(format!("the {what} failed")));
    }
    Ok(socket.with_file_name(format!("{id}.{kind}")))
}

/// End the environment or snapshot at `socket` (`Env::stop`,
/// `Snapshot::stop`), returning once its journal is whole and its socket
/// gone (its VM torn down after), or the snapshot's memory freed. An
/// environment busy with a command that never ends (a harness gave up on
/// it) never takes the request: after a second without `Taken`, its
/// process is killed. One that took it is waited for however long it
/// takes (its journal's end slow to write), and fails if it ends without
/// `Stopped` (that end not written).
fn stop(socket: &Path) -> io::Result<()> {
    let mut s = ask(socket, &[Ask::Stop.byte()])?;
    let server = peer(&s)?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
    match s.read(&mut [0]) {
        Ok(_) => {
            s.set_read_timeout(None)?;
            let mut end = Vec::new();
            s.read_to_end(&mut end)?;
            let stopped = match end[..] {
                [byte] => StopReply::from(byte),
                _ => None,
            };
            if stopped != Some(StopReply::Stopped) {
                let why = format!(
                    "{} failed as it stopped: its journal, if any, is cut short",
                    id(socket)
                );
                return Err(io::Error::other(why));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            kill(&server);
            // A pidfd reads as ready once its process has exited.
            readable(server.as_raw_fd(), -1);
            unpublish(socket)
        }
        Err(e) => Err(e),
    }
}

/// The control socket of `id` in the data directory `data`, `<id>.<kind>`.
fn socket(data: &Path, id: &str, kind: &str) -> io::Result<PathBuf> {
    let socket = data.join("run").join(format!("{id}.{kind}"));
    if !socket.exists() {
        let missing = format!("no such environment: {id}");
        return Err(io::Error::new(io::ErrorKind::NotFound, missing));
    }
    Ok(socket)
}

/// Send `request` to the server at `socket`; the connection, for the answer.
fn ask(socket: &Path, request: &[u8]) -> io::Result<UnixStream> {
    let mut s = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) => {
            match e.kind() {
                io::ErrorKind::NotFound => {} // stopped since it was opened
                // No server listens on it: its server was killed (SIGKILL,
                // as `end_with`'s), so it couldn't remove the socket.
                io::ErrorKind::ConnectionRefused => _ = unpublish(socket),
                _ => return Err(e),
            }
            let missing = format!("no such environment: {}", id(socket));
            return Err(io::Error::new(io::ErrorKind::NotFound, missing));
        }
    };
    s.write_all(request)?;
    s.shutdown(std::net::Shutdown::Write)?;
    Ok(s)
}

/// Whether `socket`, an environment's or a snapshot's, is one no server
/// listens on any more (`nook gc` sweeps those; `ask` removes one it
/// meets).
pub fn stale(socket: &Path) -> bool {
    let refused = UnixStream::connect(socket).err().map(|e| e.kind());
    refused == Some(io::ErrorKind::ConnectionRefused)
}

/// An environment's or a snapshot's record, `<id>.json` beside its control
/// socket (`publish`), with its server's memory as it is listed (`list`).
pub struct Status {
    pub id: String,
    /// Its image's reference (`nook run`'s), or `sha256:<digest>` for a
    /// replay or a restore (all a journal or checkpoint names); a copy's
    /// is its source's.
    pub image: String,
    /// Its server's process, and when that process started, in clock
    /// ticks since boot (`pid_start`): one given the pid since has another.
    pub pid: u32,
    pub pid_start: u64,
    /// When its server started, in seconds since 1970.
    pub started: u64,
    /// A copy's (a branch's or a snapshot's) source and the position it
    /// was copied at; none for one started, replayed, or restored.
    pub parent: Option<(String, u64)>,
    /// Its server's resident memory (VmRSS) as it is listed, in bytes (not
    /// in the record): the guest RAM it has touched, what it shares with
    /// its copies counted in each.
    pub memory: u64,
}

impl Status {
    /// Its record with its `memory` (`nook ps --json`'s).
    pub fn json(&self) -> Value {
        let parent = self.parent.as_ref().map(|(id, at)| (id.as_str(), *at));
        let process = (self.pid, self.pid_start);
        let mut json = record(&self.id, &self.image, process, self.started, parent);
        json["memory"] = self.memory.into();
        json
    }
}

/// An environment's or a snapshot's record (`Status`), as its file holds
/// it: `process` is its server's pid and `pid_start`.
fn record(
    id: &str,
    image: &str,
    (pid, pid_start): (u32, u64),
    started: u64,
    parent: Option<(&str, u64)>,
) -> Value {
    let parent = parent.map(|(id, position)| json!({"id": id, "position": position}));
    json!({
        "id": id, "image": image, "pid": pid, "pid_start": pid_start, "started": started,
        "parent": parent,
    })
}

/// This process's record as the server of the control socket `socket`,
/// `<id>.json` beside it, before the socket is bound (so a socket always
/// has one; one without a socket yet is starting): written aside, then
/// linked into place whole, so no reader sees part of one; a name taken
/// fails the link, as `listen`'s.
fn publish(socket: &Path, image: &str, parent: Option<(&str, u64)>) -> io::Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let pid = process::id();
    let process = (pid, pid_start(pid).ok_or_else(|| io::Error::other("no /proc/self/stat"))?);
    let record = record(id(socket), image, process, now, parent);
    let aside = socket.with_extension(format!("{}.json.new", process::id()));
    fs::write(&aside, record.to_string())?;
    let linked = fs::hard_link(&aside, socket.with_extension("json"));
    fs::remove_file(&aside)?;
    linked
}

/// Remove the control socket `socket` and, first, its record (`publish`).
fn unpublish(socket: &Path) -> io::Result<()> {
    let _ = fs::remove_file(socket.with_extension("json"));
    fs::remove_file(socket)
}

/// The environments and snapshots in the data directory `data`, by their
/// records (`run/<id>.json`), those whose servers are there (`listed`): a
/// record whose server has gone is removed with its socket, as `ask`
/// removes a refused socket.
pub fn list(data: &Path) -> io::Result<Vec<Status>> {
    let run = data.join("run");
    let mut all = Vec::new();
    if !run.exists() {
        return Ok(all);
    }
    for entry in fs::read_dir(run)? {
        let path = entry?.path();
        if path.extension() != Some("json".as_ref()) {
            continue;
        }
        match listed(&path) {
            Some(status) => all.push(status),
            None => _ = unpublish(&socket_of(&path)),
        }
    }
    Ok(all)
}

/// The record at `path`, if its server is there: its pid is a process's
/// that started when the record's did (not another's since), and not a
/// zombie's (which holds no memory). Read from /proc alone: a connect to
/// the socket would wake the guest, a few responses in its journal. One
/// whose socket isn't bound yet, its server starting, is there. None for
/// one removed since too.
pub(crate) fn listed(path: &Path) -> Option<Status> {
    let json: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let pid = u32::try_from(json["pid"].as_u64()?).ok()?;
    let started_at = json["pid_start"].as_u64()?;
    if pid_start(pid) != Some(started_at) {
        return None;
    }
    let memory = resident(pid)?;
    let parent = match &json["parent"] {
        Value::Null => None,
        parent => Some((parent["id"].as_str()?.to_owned(), parent["position"].as_u64()?)),
    };
    let text = |key: &str| Some(json[key].as_str()?.to_owned());
    Some(Status {
        id: text("id")?,
        image: text("image")?,
        pid,
        pid_start: started_at,
        started: json["started"].as_u64()?,
        parent,
        memory,
    })
}

/// When process `pid` started, in clock ticks since boot (its stat's 22nd
/// field); None if there is no such process.
fn pid_start(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The fields from the third on, after the name (which may hold
    // spaces) in parentheses.
    let (_, fields) = stat.rsplit_once(") ")?;
    fields.split(' ').nth(22 - 3)?.parse().ok()
}

/// The control socket beside the record `path`: `<id>.snap` if it is
/// there (a snapshot's), else `<id>.sock`.
fn socket_of(path: &Path) -> PathBuf {
    let snap = path.with_extension("snap");
    if snap.exists() { snap } else { path.with_extension("sock") }
}

/// Process `pid`'s resident memory (its VmRSS), in bytes; None if there
/// is no such process, or it is a zombie, which has none.
fn resident(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kib: u64 = rss.trim().strip_suffix(" kB")?.parse().ok()?;
    Some(kib << 10)
}

/// Linux's since 6.5; not in libc yet.
const SO_PEERPIDFD: i32 = 77;

/// The process listening on `s`'s other end, as a pidfd: a signal through
/// it reaches that process or none, never another that took its pid after
/// it exited.
fn peer(s: &UnixStream) -> io::Result<OwnedFd> {
    let mut pidfd: i32 = -1;
    let mut len = size_of::<i32>() as libc::socklen_t;
    let fd = s.as_raw_fd();
    let opt = (&raw mut pidfd).cast();
    // SAFETY: the kernel writes at most `len` bytes, `pidfd`'s.
    match unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, SO_PEERPIDFD, opt, &mut len) } {
        // SAFETY: a new fd, owned by nothing else.
        0 => Ok(unsafe { OwnedFd::from_raw_fd(pidfd) }),
        _ => Err(io::Error::last_os_error()),
    }
}

/// SIGKILL the process `pidfd` is (if it still runs).
fn kill(pidfd: &OwnedFd) {
    let no_info = std::ptr::null::<libc::siginfo_t>();
    let fd = pidfd.as_raw_fd();
    // SAFETY: no memory involved (no siginfo).
    unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd, libc::SIGKILL, no_info, 0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record is listed while its pid is the process that wrote it, and
    /// not once that pid is another's (its start differs) or no process's;
    /// `list` then removes it and its socket. One with no socket yet (its
    /// server starting) is listed.
    #[test]
    fn a_record_is_its_servers_alone() {
        let run = std::env::temp_dir().join(format!("nook-records-{}", process::id()));
        let _ = fs::remove_dir_all(&run);
        fs::create_dir_all(run.join("run")).unwrap();
        let socket = run.join("run/env.sock");
        publish(&socket, "busybox", Some(("parent", 7))).unwrap();
        let record = socket.with_extension("json");
        let ours = listed(&record).expect("its own record");
        assert_eq!(
            (ours.id.as_str(), ours.image.as_str(), ours.pid),
            ("env", "busybox", process::id())
        );
        assert_eq!(ours.parent, Some(("parent".into(), 7)));
        assert!(ours.memory > 0);
        let mut json: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        json["pid_start"] = (ours.pid_start + 1).into();
        fs::write(&record, json.to_string()).unwrap();
        assert!(listed(&record).is_none(), "a pid reused since");
        json["pid_start"] = ours.pid_start.into();
        json["pid"] = u32::MAX.into(); // past any pid_max
        fs::write(&record, json.to_string()).unwrap();
        assert!(listed(&record).is_none(), "no such process");
        fs::write(&socket, "").unwrap();
        assert!(list(&run).unwrap().is_empty());
        assert!(!record.exists() && !socket.exists(), "a gone record or its socket left");
        fs::remove_dir_all(&run).unwrap();
    }
}
