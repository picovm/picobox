//! Live environments, as `docker run -d` / `docker exec` make them: the VM
//! runs a small command server, a shell script, which reads commands on
//! its stdin and runs them one at a time, their output (stderr merged) and
//! exit code going out on its console. So the commands and their output
//! are the VM's stdin and output, journaled like any, and the kernel knows
//! nothing of them.
//!
//! A command goes to the guest as lines: the directory (empty for the
//! server's), the argument count, and the arguments, each with `\` and
//! newline escaped as `\\` and `\n`; or, to write a file (`Env::put`),
//! its path, `<` and the byte count, and the bytes. After its output comes
//! `<nonce> <exit code>\n`; the nonce is random per environment, so output
//! doesn't fake it. Clients (`Env`) reach the environment's `Server` over a
//! Unix socket: `x` and a command, `f` to fork, `c` to checkpoint, or `s`
//! to stop (and `p` and a command: not a step `undo` takes back, so not
//! checkpointed); for a command the answer is chunks of output (a u32
//! length, then the bytes) and then a zero length and the exit code (i32),
//! and for a fork or checkpoint the new copy's or snapshot's id.
//!
//! A fork pauses the VM between commands (`Exit::Paused`), reads its vCPU
//! (`Vm::save`), and forks the process; the child resumes the VM in a KVM
//! VM of its own (`Snapshot::resume`) and serves its own socket from then
//! on (`serve`). A checkpoint's child instead keeps it as a
//! `kernook_vmm::Snapshot`, answering with its id and serving `<id>.snap`
//! (`keep`): `f` forks a new environment from it, `r` (or `u`, for undo)
//! and an environment's id restore that one, and `s` ends it.

use crate::journal::Record;
use kernook_vmm::{Exit, Host, Vm};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{self, Command};

/// The server: the environment's own command (as `docker run -d`'s) runs in
/// the background with its output dropped, then each command in a
/// subshell, its stdin empty. POSIX sh (and `head -c`, which busybox and
/// coreutils have), so it runs on any image.
const SERVER: &str = r#""$@" </dev/null >/dev/null 2>&1 &
unescape() { case $1 in *\\*) v=$(printf '%bx' "$1"); v=${v%x} ;; *) v=$1 ;; esac; }
while read -r cwd && read -r n; do
  case $n in "<"*) # a file: n's count of bytes follow, for the path in cwd
    unescape "$cwd"
    # All read, whatever the write does: the next command follows.
    head -c "${n#<}" | (cat > "$v"; s=$?; cat > /dev/null; exit $s) 2>&1
    echo "NONCE $?"
    continue ;;
  esac
  set --
  while [ "$n" -gt 0 ]; do read -r a; unescape "$a"; set -- "$@" "$v"; n=$((n - 1)); done
  unescape "$cwd"
  (if [ -n "$v" ]; then cd "$v" || exit; fi; exec "$@") </dev/null 2>&1
  echo "NONCE $?"
done
"#;

/// The guest's command for an environment running `cmd`.
pub fn command(nonce: &str, cmd: &[String]) -> Vec<String> {
    let script = SERVER.replace("NONCE", nonce);
    let head = ["/bin/sh", "-c", &script, "sh"].map(String::from);
    head.into_iter().chain(cmd.iter().cloned()).collect()
}

/// `cmd` under `env` setting `vars` (`K=V`), as `nook exec -e` runs it.
pub fn argv(vars: &[&str], cmd: &[&str]) -> Vec<String> {
    let env = (!vars.is_empty()).then_some("env");
    env.into_iter()
        .chain(vars.iter().copied())
        .chain(cmd.iter().copied())
        .map(String::from)
        .collect()
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

/// A command's lines for the server.
fn request(cwd: &str, argv: &[String]) -> Vec<u8> {
    let mut lines = vec![escape(cwd), argv.len().to_string()];
    lines.extend(argv.iter().map(|a| escape(a)));
    (lines.join("\n") + "\n").into_bytes()
}

/// The host side of a live environment: commands from clients become the
/// VM's stdin, and its output goes back to the client that asked.
pub struct Server {
    listener: UnixListener,
    /// The listener's socket, removed when the environment is gone.
    path: PathBuf,
    marker: Vec<u8>,
    /// What the guest hasn't read yet of the current command.
    request: Vec<u8>,
    /// The client of the command running, if it is still there.
    client: Option<UnixStream>,
    /// Output not yet sent: it may end in part of the marker.
    out: Vec<u8>,
    /// The client that asked to stop, answered when the VM is gone.
    stopper: Option<UnixStream>,
    /// What paused the VM, `f` (fork) or `c` (checkpoint), and the client
    /// that asked, answered by the copy.
    paused_by: Option<(u8, UnixStream)>,
    /// The kernel's log, with `--log`: `<id>.log` beside the socket.
    log: Option<File>,
    /// Commands that `undo` can take back: a checkpoint before each, the
    /// last `undo` kept (0: none taken), their ids in `<id>.undo` beside
    /// the socket.
    undo: usize,
    /// The answer of the checkpoint taken before the command coming,
    /// from its snapshot once it serves.
    checkpointed: Option<UnixStream>,
}

impl Server {
    pub fn new(
        listener: UnixListener,
        path: PathBuf,
        nonce: &str,
        log: Option<File>,
        undo: usize,
    ) -> Self {
        Server {
            listener,
            path,
            marker: format!("{nonce} ").into_bytes(),
            request: Vec::new(),
            client: None,
            out: Vec::new(),
            stopper: None,
            paused_by: None,
            log,
            undo,
            checkpointed: None,
        }
    }

    /// After the checkpoint before a command: keep its snapshot for undo,
    /// and end the oldest beyond `undo`.
    fn keep_step(&mut self, answer: UnixStream) -> io::Result<()> {
        let Ok(id) = answered(answer, "") else { return Ok(()) }; // none taken
        let file = self.path.with_extension("undo");
        let mut ids = steps(&file);
        ids.push(id);
        if ids.len() > self.undo {
            let _ = ask(&snapshot(&self.path, &ids.remove(0)).socket, b"s"); // not waited for
        }
        fs::write(file, ids.join("\n"))
    }

    fn send(&mut self, bytes: &[u8]) {
        let ok = self.client.as_mut().is_some_and(|c| {
            let len = (bytes.len() as u32).to_le_bytes();
            c.write_all(&len).and_then(|_| c.write_all(bytes)).is_ok()
        });
        if !ok {
            self.client = None; // gone (timed out): the command runs on
        }
    }
}

impl Host for Server {
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.extend(bytes);
        let found = self.out.windows(self.marker.len()).position(|w| w == self.marker);
        let Some(at) = found else {
            // Keep what could be the start of a marker.
            let keep = self.out.len().min(self.marker.len() - 1);
            let sent: Vec<u8> = self.out.drain(..self.out.len() - keep).collect();
            if !sent.is_empty() {
                self.send(&sent);
            }
            return Ok(());
        };
        let rest = &self.out[at + self.marker.len()..];
        let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
            return Ok(()); // the exit code is still coming
        };
        let code: i32 = String::from_utf8_lossy(&rest[..nl]).parse().unwrap_or(-1);
        let output: Vec<u8> = self.out[..at].to_vec();
        self.out.clear();
        if !output.is_empty() {
            self.send(&output);
        }
        if let Some(mut c) = self.client.take() {
            let _ = c.write_all(&0u32.to_le_bytes());
            let _ = c.write_all(&code.to_le_bytes());
        }
        Ok(())
    }

    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.log {
            Some(log) => log.write_all(bytes),
            None => Ok(()),
        }
    }

    /// The server asks for its next command: wait for a client.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.request.is_empty() {
            let (mut client, _) = self.listener.accept()?;
            let mut ask = Vec::new();
            client.read_to_end(&mut ask)?;
            match ask.split_first() {
                Some((&ask @ (b'x' | b'p'), request)) => {
                    self.request = request.to_vec();
                    self.client = Some(client);
                    if ask == b'x' && self.undo > 0 {
                        // A checkpoint first, its snapshot answering us.
                        let (ours, theirs) = UnixStream::pair()?;
                        self.checkpointed = Some(ours);
                        self.paused_by = Some((b'c', theirs));
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                }
                Some((b's', _)) => {
                    self.stopper = Some(client);
                    return Ok(0); // end of input: the server exits, and the VM
                }
                Some((&ask @ (b'f' | b'c'), _)) => {
                    self.paused_by = Some((ask, client));
                    return Err(io::ErrorKind::Interrupted.into()); // pause
                }
                _ => {}
            }
        }
        let n = buf.len().min(self.request.len());
        buf[..n].copy_from_slice(&self.request[..n]);
        self.request.drain(..n);
        Ok(n)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        forget_steps(&self.path);
    }
}

/// The ids of the snapshots kept for undo, oldest first, in `file`.
fn steps(file: &Path) -> Vec<String> {
    let ids = fs::read_to_string(file).unwrap_or_default();
    ids.lines().map(String::from).collect()
}

/// End the snapshots kept for undo of the environment at `socket`, not
/// waiting for them (each frees its memory: ten could hold up `stop`).
fn forget_steps(socket: &Path) {
    let file = socket.with_extension("undo");
    for id in steps(&file) {
        let _ = ask(&snapshot(socket, &id).socket, b"s");
    }
    let _ = fs::remove_file(file);
}

/// The snapshot `id`, beside the environment at `socket`.
fn snapshot(socket: &Path, id: &str) -> Snapshot {
    Snapshot { socket: socket.with_file_name(format!("{id}.snap")) }
}

type Served = Record<Server, Box<dyn Write>>;

/// Serve an environment: run its VM until a client stops it, forking it
/// or checkpointing it when one asks. The copy (a fork, `copy`) or the
/// snapshot (a checkpoint, `keep`), in a new process, gets a new id and
/// socket beside ours, and its own journal: `record`'s (if any) so far.
/// Returns once the VM is gone.
pub fn serve(mut vm: Vm, mut host: Served, record: Option<String>) -> Result<(), Box<dyn Error>> {
    // Copies and snapshots, our children, end with no one to wait for them.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    let exit = loop {
        let exit = vm.run(&mut host)?;
        if exit != Exit::Paused {
            break exit;
        }
        let (ask, client) = host.host().paused_by.take().expect("paused by a client");
        let kind = if ask == b'f' { "sock" } else { "snap" };
        let path = host.host().path.with_file_name(format!("{}.{kind}", random_hex(6)?));
        // Here, before we go on and may journal more.
        let journal = branch(&record, &path)?;
        let state = vm.save()?;
        match unsafe { libc::fork() } {
            -1 => return Err(io::Error::last_os_error().into()),
            0 => {
                let snapshot = vm.snapshot(state);
                let done = match ask {
                    b'f' => copy(snapshot, host, journal, path, false, client),
                    _ => keep(snapshot, host, journal, path, client),
                };
                process::exit(if done.is_ok() { 0 } else { 1 })
            }
            _ => {
                // The copy or the snapshot answers: for undo, us.
                drop(client); // theirs: its answer ends where it does
                if let Some(answer) = host.host().checkpointed.take() {
                    // Failing, the command runs with none kept before it.
                    let _ = host.host().keep_step(answer);
                }
            }
        }
    };
    let env = host.finish(&exit)?;
    drop(vm); // gone before `nook stop` returns: dropping `env` answers it
    drop(env);
    Ok(())
}

/// In a forked child, first: the parent's socket is not ours to remove
/// when we end (until `own` gives us one of our own).
fn disown(host: &mut Served) {
    let server = host.host();
    server.path = PathBuf::new();
    // Nor its command coming, when checkpointed for undo before it: a
    // restore must not run it again.
    server.request.clear();
    server.client = None;
    server.checkpointed = None;
}

/// The journal of a new copy or snapshot served at `path`: `record`'s (if
/// any) so far, copied to `<journal>.new` (`own` renames it), where
/// `<journal>` is `<record>.<id>`, which a fork of it copies in turn.
fn branch(record: &Option<String>, path: &Path) -> io::Result<Option<String>> {
    let id = path.file_stem().unwrap().to_string_lossy();
    copy_journal(record, |file| format!("{file}.{id}"))
}

/// `record` (if any) copied to `<journal>.new`, `journal` naming it from
/// `record`'s name.
fn copy_journal(
    record: &Option<String>,
    journal: impl FnOnce(&str) -> String,
) -> io::Result<Option<String>> {
    let Some(file) = record else { return Ok(None) };
    let journal = journal(file);
    fs::copy(file, format!("{journal}.new"))?;
    Ok(Some(journal))
}

/// A forked child's copy: `snapshot` a VM again, serving `path` (a new
/// socket, or the environment's to `restore`) until it is stopped.
fn copy(
    snapshot: kernook_vmm::Snapshot,
    mut host: Served,
    journal: Option<String>,
    path: PathBuf,
    restore: bool,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    disown(&mut host);
    let vm = snapshot.resume()?;
    own(&mut host, &journal, path, restore, client)?;
    let server = host.host();
    if server.log.is_some() {
        // Its own, not interleaved with the original's (a restored one's
        // goes on with the environment's).
        let log = server.path.with_extension("log");
        server.log = Some(File::options().create(true).append(true).open(log)?);
    }
    serve(vm, host, journal)
}

/// In a new copy or snapshot (after `disown`): serve at `path` from now
/// on, a new socket or, to `restore`, the environment's there
/// (`take_over`), journaling to `journal` (`branch`'s); then answer
/// `client` with the id, `path`'s stem.
fn own(
    host: &mut Served,
    journal: &Option<String>,
    path: PathBuf,
    restore: bool,
    mut client: UnixStream,
) -> io::Result<()> {
    let listener = if restore { take_over(&path) } else { UnixListener::bind(&path) };
    if let (Err(_), Some(journal)) = (&listener, journal) {
        let _ = fs::remove_file(format!("{journal}.new"));
    }
    let id = path.file_stem().unwrap().to_string_lossy().into_owned();
    let server = host.host();
    server.listener = listener?;
    server.path = path;
    if let Some(journal) = journal {
        // Renamed: a predecessor restored from here too, killed, may still
        // be writing the one it replaces.
        fs::rename(format!("{journal}.new"), journal)?;
        host.set_out(Box::new(File::options().append(true).open(journal)?));
    }
    let _ = client.write_all(id.as_bytes());
    Ok(())
}

/// A snapshot's process: it holds `snapshot` (guest RAM and the disk,
/// shared copy-on-write with the environment checkpointed, and no KVM VM)
/// and serves `path`, `<id>.snap` beside the environment's socket: `f`
/// makes a new environment from it, `r` (or `u`, for undo) and an
/// environment's id restore that one to it in place, and `s` ends it,
/// removing its journal. Each copy resumes in
/// a child, so the snapshot stays for the next.
fn keep(
    snapshot: kernook_vmm::Snapshot,
    mut host: Served,
    record: Option<String>,
    path: PathBuf,
    client: UnixStream,
) -> Result<(), Box<dyn Error>> {
    disown(&mut host);
    own(&mut host, &record, path, false, client)?;
    loop {
        let Ok((mut client, _)) = host.host().listener.accept() else { continue };
        let mut ask = Vec::new();
        if client.read_to_end(&mut ask).is_err() {
            continue; // a client gone: the snapshot stays for the next
        }
        let (id, restore) = match ask.split_first() {
            Some((b'f', _)) => {
                let Ok(id) = random_hex(6) else { continue };
                (id, false)
            }
            Some((b'r' | b'u', env)) => (String::from_utf8_lossy(env).into_owned(), true),
            Some((b's', _)) => {
                // Our memory freed and socket removed before `client` is
                // answered. Our journal goes too: the environment's up to
                // here, copied for copies (undo's snapshots, one a
                // command, would leave one each).
                drop(snapshot);
                if let Some(journal) = &record {
                    let _ = fs::remove_file(journal);
                }
                drop(host);
                return Ok(());
            }
            _ => continue,
        };
        let ours = host.host().path.clone();
        let path = ours.with_file_name(format!("{id}.sock"));
        // Copied before a restore takes the socket, so that a failed copy
        // leaves the environment as it was. An undo's replaces the
        // environment's (ours is `<its journal>.<our id>`): a name that
        // grew with each undo would pass NAME_MAX after nine.
        let journal = if ask[0] == b'u' {
            let suffix = format!(".{}", ours.file_stem().unwrap().to_string_lossy());
            copy_journal(&record, |file| file.strip_suffix(&suffix).unwrap().to_owned())
        } else {
            branch(&record, &path)
        };
        let Ok(journal) = journal else { continue };
        match unsafe { libc::fork() } {
            -1 => continue, // the client answered with nothing: failed
            0 => {
                let done = copy(snapshot, host, journal, path, restore, client);
                process::exit(if done.is_ok() { 0 } else { 1 })
            }
            _ => {} // the copy answers
        }
    }
}

/// A listener at `path` in place of its environment's, whose process is
/// then killed, busy or not: a restore ends a command that never would.
/// Not waited for (its exit, freeing 2 GiB of mappings, takes ~20 ms).
fn take_over(path: &Path) -> io::Result<UnixListener> {
    let old = peer(&UnixStream::connect(path)?)?;
    let temp = path.with_extension(random_hex(4)?);
    let listener = UnixListener::bind(&temp)?;
    fs::rename(&temp, path)?;
    kill(&old);
    Ok(listener)
}

/// Random hex, for ids and nonces.
pub fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// A client of a live environment, what `nook exec`, `nook fork`, `nook stop`,
/// and the others are (and `python/kernook.py` mirrors): each call a
/// request on its socket or a snapshot's.
pub struct Env {
    pub socket: PathBuf,
}

impl Env {
    /// `nook run -d args`, with the `nook` at `nook`: a new environment.
    pub fn start(nook: &Path, args: &[&str]) -> io::Result<Env> {
        let run = Command::new(nook).args(["run", "-d"]).args(args).output()?;
        if !run.status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&run.stderr).trim().to_owned()));
        }
        Env::open(&crate::store::data_dir(), String::from_utf8_lossy(&run.stdout).trim())
    }

    /// The environment `id`, in the data directory `data`.
    pub fn open(data: &Path, id: &str) -> io::Result<Env> {
        let socket = data.join("run").join(format!("{id}.sock"));
        if !socket.exists() {
            let missing = format!("no such environment: {id}");
            return Err(io::Error::new(io::ErrorKind::NotFound, missing));
        }
        Ok(Env { socket })
    }

    pub fn id(&self) -> &str {
        self.socket.file_stem().unwrap().to_str().unwrap()
    }

    /// Run `argv` in directory `cwd` (empty: the environment's), writing
    /// its output to `out`; returns its exit code.
    pub fn exec(&self, cwd: &str, argv: &[String], out: &mut dyn Write) -> io::Result<i32> {
        self.command(&[b"x", &request(cwd, argv)[..]].concat(), out)
    }

    /// Send the request for a command, writing its output to `out`;
    /// returns its exit code.
    fn command(&self, request: &[u8], out: &mut dyn Write) -> io::Result<i32> {
        let mut s = ask(&self.socket, request)?;
        let mut word = [0u8; 4];
        loop {
            s.read_exact(&mut word)?;
            match u32::from_le_bytes(word) {
                0 => {
                    s.read_exact(&mut word)?;
                    return Ok(i32::from_le_bytes(word));
                }
                len => {
                    let mut chunk = vec![0; len as usize];
                    s.read_exact(&mut chunk)?;
                    out.write_all(&chunk)?;
                    out.flush()?;
                }
            }
        }
    }

    /// Write `data` to the file `path` in the environment: a command to
    /// the server, as `exec`'s, whose bytes follow its lines.
    pub fn put(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let lines = format!("{}\n<{}\n", escape(path), data.len());
        self.output(&[b"x", lines.as_bytes(), data].concat()).map(|_| ())
    }

    /// The file `path` in the environment, by its `cat`: not a step to
    /// `undo` (it changes nothing).
    pub fn get(&self, path: &str) -> io::Result<Vec<u8>> {
        let cat = ["cat", "--", path].map(String::from);
        self.output(&[b"p", &request("", &cat)[..]].concat())
    }

    /// A command's output; failing, an error saying it.
    fn output(&self, request: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        match self.command(request, &mut out)? {
            0 => Ok(out),
            _ => Err(io::Error::other(String::from_utf8_lossy(&out).trim().to_owned())),
        }
    }

    /// A copy of the environment, between commands, beside it.
    pub fn fork(&self) -> io::Result<Env> {
        fork(&self.socket)
    }

    /// A snapshot of the environment, between commands: it runs nothing,
    /// but makes environments in this state (`Snapshot::fork`) or puts one
    /// back in it (`restore`).
    pub fn checkpoint(&self) -> io::Result<Snapshot> {
        let id = answered(ask(&self.socket, b"c")?, "the checkpoint failed")?;
        Ok(snapshot(&self.socket, &id))
    }

    /// Put the environment back in `snapshot`'s state, in place: the same
    /// id and socket. A command running (one that never ends) is ended.
    /// The commands `undo` kept are gone: they were the branch left.
    pub fn restore(&self, snapshot: &Snapshot) -> io::Result<()> {
        self.put_back(b"r", snapshot)?;
        forget_steps(&self.socket);
        Ok(())
    }

    /// Restore as request `r`, or as `u`: undo's, whose journal replaces
    /// the environment's.
    fn put_back(&self, r: &[u8], snapshot: &Snapshot) -> io::Result<()> {
        let request = [r, self.id().as_bytes()].concat();
        answered(ask(&snapshot.socket, &request)?, "the restore failed").map(|_| ())
    }

    /// Take the environment back `k` commands, processes included, to the
    /// checkpoint kept before the k-th last (`nook run -d --undo`), as
    /// `restore` puts one back: a command running is ended. What is taken back is
    /// gone (no redo).
    pub fn undo(&self, k: usize) -> io::Result<()> {
        let file = self.socket.with_extension("undo");
        let mut ids = steps(&file);
        if k == 0 || k > ids.len() {
            return Err(io::Error::other(format!("can't undo {k}: {} kept", ids.len())));
        }
        let back: Vec<Snapshot> =
            ids.split_off(ids.len() - k).iter().map(|id| snapshot(&self.socket, id)).collect();
        self.put_back(b"u", &back[0])?;
        fs::write(file, ids.join("\n"))?;
        back.iter().try_for_each(Snapshot::stop)
    }

    /// End the environment, returning once its VM is gone. One busy with
    /// a command that never ends (a harness gave up on it) never reads
    /// the request: after a second, its process is killed.
    pub fn stop(&self) -> io::Result<()> {
        let mut s = ask(&self.socket, b"s")?;
        let server = peer(&s)?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        match s.read_to_end(&mut Vec::new()) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                kill(&server);
                // A pidfd reads as ready once its process has exited.
                let mut exited =
                    libc::pollfd { fd: server.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                unsafe { libc::poll(&mut exited, 1, -1) };
                forget_steps(&self.socket);
                fs::remove_file(&self.socket)
            }
            r => r.map(|_| ()),
        }
    }
}

/// A checkpoint of an environment (`Env::checkpoint`), served by a
/// process of its own that holds its memory but no VM.
pub struct Snapshot {
    pub socket: PathBuf,
}

impl Snapshot {
    /// The snapshot `id`, in the data directory `data`.
    pub fn open(data: &Path, id: &str) -> io::Result<Snapshot> {
        let socket = data.join("run").join(format!("{id}.snap"));
        if !socket.exists() {
            let missing = format!("no such snapshot: {id}");
            return Err(io::Error::new(io::ErrorKind::NotFound, missing));
        }
        Ok(Snapshot { socket })
    }

    pub fn id(&self) -> &str {
        self.socket.file_stem().unwrap().to_str().unwrap()
    }

    /// A new environment in the snapshot's state, beside it.
    pub fn fork(&self) -> io::Result<Env> {
        fork(&self.socket)
    }

    /// End the snapshot, freeing its memory.
    pub fn stop(&self) -> io::Result<()> {
        ask(&self.socket, b"s")?.read_to_end(&mut Vec::new()).map(|_| ())
    }
}

/// Ask the environment or snapshot at `socket` for a new environment.
fn fork(socket: &Path) -> io::Result<Env> {
    let id = answered(ask(socket, b"f")?, "the fork failed")?;
    Ok(Env { socket: socket.with_file_name(format!("{id}.sock")) })
}

/// The id `s` answers with; none is `failed`.
fn answered(mut s: UnixStream, failed: &str) -> io::Result<String> {
    let mut id = String::new();
    s.read_to_string(&mut id)?;
    if id.is_empty() {
        return Err(io::Error::other(failed.to_owned()));
    }
    Ok(id)
}

/// Send `request` to the server at `socket`; the connection, for the answer.
fn ask(socket: &Path, request: &[u8]) -> io::Result<UnixStream> {
    let mut s = UnixStream::connect(socket)?;
    s.write_all(request)?;
    s.shutdown(std::net::Shutdown::Write)?;
    Ok(s)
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
    match unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, SO_PEERPIDFD, opt, &mut len) } {
        0 => Ok(unsafe { OwnedFd::from_raw_fd(pidfd) }),
        _ => Err(io::Error::last_os_error()),
    }
}

/// SIGKILL the process `pidfd` is (if it still runs).
fn kill(pidfd: &OwnedFd) {
    let no_info = std::ptr::null::<libc::siginfo_t>();
    let fd = pidfd.as_raw_fd();
    unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd, libc::SIGKILL, no_info, 0) };
}
