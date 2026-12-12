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
//! is random per environment, so output doesn't fake it. Clients (`Env`)
//! reach the environment's `Server` over a Unix socket: `x` and a command,
//! `b` to branch, `k` to keep a snapshot, `c` for a checkpoint, or `s` to
//! stop; for a command the answer is chunks, each a tag (`STDOUT`,
//! `STDERR`), a u32 length, and the bytes, in the order the command wrote
//! them, then `EXITED` and the exit code (i32); for a branch or snapshot,
//! the new copy's or snapshot's id; for a checkpoint, its stream
//! (`checkpoint`).
//!
//! A branch pauses the VM between commands (`Exit::Paused`), reads its vCPU
//! (`Vm::save`), and forks the process; the child resumes the VM in a KVM
//! VM of its own (`Snapshot::resume`) and serves its own socket from then
//! on (`serve`). A snapshot's child instead keeps it as a
//! `kernook_vmm::Snapshot`, answering with its id and serving `<id>.snap`
//! (`keep`): `b` branches a new environment from it, `r` and an
//! environment's id restore that one, `c` writes it as a checkpoint, and
//! `s` ends it. A checkpoint's child writes the snapshot it holds to the
//! client and exits. Recorded, the
//! server also pauses at each wait for a command, and `serve` marks it in
//! the journal (`Record::mark`), where a replay can stop.

use crate::checkpoint;
use crate::journal::Record;
use kernook_vmm::{Exit, Host, Vm};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process;

/// The server: the environment's own command (as `docker run -d`'s) runs in
/// the background with its output dropped, then each command in a
/// subshell, its stdin the bytes that came with it (none: empty, with no
/// process to feed it). POSIX sh (and `head -c`, which busybox and
/// coreutils have), so it runs on any image. `IFS=` keeps a line's
/// leading and trailing blanks. busybox's `head -c` reads past its count
/// on a pipe: harmless here, since `Server::read` gives no byte past the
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

/// The guest's command for an environment running `cmd`.
pub fn command(nonce: &str, cmd: &[String]) -> Vec<String> {
    let script = SERVER.replace("NONCE", nonce);
    let head = ["/bin/sh", "-c", &script, "sh"].map(String::from);
    head.into_iter().chain(cmd.iter().cloned()).collect()
}

/// The nonce of an environment's guest command (`command`'s): in its
/// script where the template has `NONCE`, up to the space after it; None
/// if `cmd` is no environment's (a journal of `nook run` without `-d`).
pub fn nonce(cmd: &[String]) -> Option<&str> {
    let at = SERVER.find("NONCE").unwrap();
    let script = cmd.get(2).filter(|s| s.starts_with(&SERVER[..at]))?;
    script[at..].split(' ').next()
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

/// A command's request: its lines for the server, then its stdin.
fn request(cwd: &str, argv: &[String], stdin: &[u8]) -> Vec<u8> {
    let mut lines = vec![escape(cwd), argv.len().to_string()];
    lines.extend(argv.iter().map(|a| escape(a)));
    lines.push(stdin.len().to_string());
    [b"x", (lines.join("\n") + "\n").as_bytes(), stdin].concat()
}

/// A command's answer, chunk by chunk: each a tag, then (but for
/// `EXITED`'s code, an i32) a u32 length and the bytes.
const STDOUT: u8 = b'o';
const STDERR: u8 = b'e';
const EXITED: u8 = b'x';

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
    /// What paused the VM, `b` (branch), `k` (snapshot), or `c`
    /// (checkpoint), and the client that asked, answered by the copy.
    paused_by: Option<(u8, UnixStream)>,
    /// The kernel's log, with `--log`: `<id>.log` beside the socket.
    log: Option<File>,
    /// Steps are marked in the journal (it is recorded somewhere: `serve`).
    marks: bool,
    /// This wait for a command is marked; `stepping`, its mark is due.
    marked: bool,
    stepping: bool,
}

impl Server {
    pub fn new(listener: UnixListener, path: PathBuf, nonce: &str, log: Option<File>) -> Self {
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
            marks: false,
            marked: false,
            stepping: false,
        }
    }

    /// Resuming in a wait its journal already marks (a branch of a
    /// recording, `Replay::until`).
    pub fn in_marked_wait(mut self) -> Self {
        self.marked = true;
        self
    }

    fn send(&mut self, tag: u8, bytes: &[u8]) {
        let ok = self.client.as_mut().is_some_and(|c| {
            let len = (bytes.len() as u32).to_le_bytes();
            c.write_all(&[tag])
                .and_then(|_| c.write_all(&len))
                .and_then(|_| c.write_all(bytes))
                .is_ok()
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
                self.send(STDOUT, &sent);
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
            self.send(STDOUT, &output);
        }
        if let Some(mut c) = self.client.take() {
            let _ = c.write_all(&[EXITED]);
            let _ = c.write_all(&code.to_le_bytes());
        }
        Ok(())
    }

    /// The command's errors, after what it wrote before them: the output
    /// kept back in case it began the marker can't (the marker comes only
    /// once the command is done).
    fn stderr(&mut self, bytes: &[u8]) -> io::Result<()> {
        let kept = std::mem::take(&mut self.out);
        if !kept.is_empty() {
            self.send(STDOUT, &kept);
        }
        self.send(STDERR, bytes);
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
            if self.marks && !self.marked {
                // A step: `serve` marks it in the journal first.
                self.marked = true;
                self.stepping = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let (mut client, _) = self.listener.accept()?;
            let mut ask = Vec::new();
            client.read_to_end(&mut ask)?;
            match ask.split_first() {
                Some((b'x', request)) => {
                    self.request = request.to_vec();
                    self.client = Some(client);
                    self.marked = false; // the next wait is a step of its own
                }
                Some((b's', _)) => {
                    self.stopper = Some(client);
                    return Ok(0); // end of input: the server exits, and the VM
                }
                Some((&ask @ (b'b' | b'k' | b'c'), _)) => {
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
    }
}

/// The snapshot `id`, beside the environment at `socket`.
fn snapshot(socket: &Path, id: &str) -> Snapshot {
    Snapshot { socket: socket.with_file_name(format!("{id}.snap")) }
}

type Served = Record<Server, Box<dyn Write>>;

/// Serve an environment: run its VM until a client stops it, branching it
/// or keeping a snapshot of it when one asks. The copy (a branch, `copy`)
/// or the snapshot (`keep`), in a new process, gets a new id and
/// socket beside ours, and its own journal: `record`'s (if any) so far.
/// Returns once the VM is gone.
pub fn serve(mut vm: Vm, mut host: Served, record: Option<String>) -> Result<(), Box<dyn Error>> {
    // Copies and snapshots, our children, end with no one to wait for them.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    // A journal not written anywhere needs no steps.
    host.host().marks = record.is_some();
    let exit = loop {
        let exit = vm.run(&mut host)?;
        if exit != Exit::Paused {
            break exit;
        }
        if host.host().stepping {
            host.host().stepping = false;
            host.mark()?;
            continue;
        }
        let (ask, mut client) = host.host().paused_by.take().expect("paused by a client");
        let kind = if ask == b'b' { "sock" } else { "snap" };
        let path = host.host().path.with_file_name(format!("{}.{kind}", random_hex(6)?));
        // Here, before we go on and may journal more.
        let journal = if ask == b'c' { None } else { new_journal(&record, &path)? };
        let state = vm.save()?;
        match unsafe { libc::fork() } {
            -1 => return Err(io::Error::last_os_error().into()),
            0 => {
                let snapshot = vm.snapshot(state);
                let done = match ask {
                    b'b' => copy(snapshot, host, journal, path, false, client),
                    b'k' => keep(snapshot, host, journal, path, client),
                    // Not `?`: an error here must exit, not return into
                    // the parent's code with its socket to remove.
                    _ => {
                        checkpoint::write(&mut client, host.header(), &snapshot).map_err(Into::into)
                    }
                };
                process::exit(if done.is_ok() { 0 } else { 1 })
            }
            _ => drop(client), // theirs: the copy or the snapshot answers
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
}

/// The journal of a new copy or snapshot served at `path`: `record`'s (if
/// any) so far, copied to `<journal>.new` (`own` renames it), where
/// `<journal>` is `<record>.<id>`, which a branch of it copies in turn.
fn new_journal(record: &Option<String>, path: &Path) -> io::Result<Option<String>> {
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
/// (`take_over`), journaling to `journal` (`new_journal`'s); then answer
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
/// shared copy-on-write with the environment, and no KVM VM) and serves
/// `path`, `<id>.snap` beside the environment's socket: `b` makes a new
/// environment from it, `r` and an
/// environment's id restore that one to it in place, `c` writes it to
/// the client as a checkpoint, and `s` ends it, removing its journal. Each
/// copy resumes, and each checkpoint is written, in a child, so the
/// snapshot stays for the next.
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
            Some((b'b', _)) => {
                let Ok(id) = random_hex(6) else { continue };
                (id, false)
            }
            Some((b'r', env)) => (String::from_utf8_lossy(env).into_owned(), true),
            Some((b'c', _)) => {
                if unsafe { libc::fork() } == 0 {
                    let done = checkpoint::write(&mut client, host.header(), &snapshot);
                    process::exit(if done.is_ok() { 0 } else { 1 })
                }
                continue; // the child answers (or fails to fork: nothing)
            }
            Some((b's', _)) => {
                // Our memory freed and socket removed before `client` is
                // answered. Our journal goes too: the environment's up to
                // here, copied for copies.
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
        // leaves the environment as it was.
        let Ok(journal) = new_journal(&record, &path) else { continue };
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

/// A client of a live environment, what `nook exec`, `nook branch`, `nook stop`,
/// and the others are (and a benchmark client's `_exec` speaks): each call a
/// request on its socket or a snapshot's.
pub struct Env {
    pub socket: PathBuf,
}

impl Env {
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

    /// Run `argv` in directory `cwd` (empty: the environment's), `stdin`
    /// its input, writing its output to `out` and its errors to `err` as
    /// they come; returns its exit code.
    pub fn exec(
        &self,
        cwd: &str,
        argv: &[String],
        stdin: &[u8],
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<i32> {
        let mut s = ask(&self.socket, &request(cwd, argv, stdin))?;
        let mut tag = [0u8];
        let mut word = [0u8; 4];
        loop {
            s.read_exact(&mut tag)?;
            s.read_exact(&mut word)?;
            if tag[0] == EXITED {
                return Ok(i32::from_le_bytes(word));
            }
            let mut chunk = vec![0; u32::from_le_bytes(word) as usize];
            s.read_exact(&mut chunk)?;
            let to: &mut dyn Write = if tag[0] == STDERR { err } else { out };
            to.write_all(&chunk)?;
            to.flush()?;
        }
    }

    /// A copy of the environment, between commands, beside it.
    pub fn branch(&self) -> io::Result<Env> {
        branch(&self.socket)
    }

    /// A snapshot of the environment, between commands: it runs nothing,
    /// but makes environments in this state (`Snapshot::branch`) or puts
    /// one back in it (`restore`).
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        let id = answered(ask(&self.socket, b"k")?, "the snapshot failed")?;
        Ok(snapshot(&self.socket, &id))
    }

    /// Write the environment's state, between commands, to `out` as a
    /// checkpoint (`checkpoint`); it goes on once the state is read.
    pub fn checkpoint(&self, out: &mut dyn Write) -> io::Result<()> {
        write_checkpoint(&self.socket, out)
    }

    /// Put the environment back in `snapshot`'s state, in place: the same
    /// id and socket. A command running (one that never ends) is ended.
    pub fn restore(&self, snapshot: &Snapshot) -> io::Result<()> {
        let request = [b"r", self.id().as_bytes()].concat();
        answered(ask(&snapshot.socket, &request)?, "the restore failed").map(|_| ())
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
                fs::remove_file(&self.socket)
            }
            r => r.map(|_| ()),
        }
    }
}

/// A snapshot of an environment (`Env::snapshot`), served by a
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
    pub fn branch(&self) -> io::Result<Env> {
        branch(&self.socket)
    }

    /// Write the snapshot to `out` as a checkpoint (`checkpoint`).
    pub fn checkpoint(&self, out: &mut dyn Write) -> io::Result<()> {
        write_checkpoint(&self.socket, out)
    }

    /// End the snapshot, freeing its memory.
    pub fn stop(&self) -> io::Result<()> {
        ask(&self.socket, b"s")?.read_to_end(&mut Vec::new()).map(|_| ())
    }
}

/// Ask the environment or snapshot at `socket` for a new environment.
fn branch(socket: &Path) -> io::Result<Env> {
    let id = answered(ask(socket, b"b")?, "the branch failed")?;
    Ok(Env { socket: socket.with_file_name(format!("{id}.sock")) })
}

/// Ask the environment or snapshot at `socket` for a checkpoint, copied
/// to `out`; one that doesn't end in `checkpoint::END` was cut short (the
/// writer failed, or was killed).
fn write_checkpoint(socket: &Path, out: &mut dyn Write) -> io::Result<()> {
    let mut s = ask(socket, b"c")?;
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
        return Err(io::Error::other("the checkpoint failed"));
    }
    out.flush()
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
