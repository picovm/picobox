//! Live environments, as `docker run -d` / `docker exec` make them: the VM
//! runs a small command server, a shell script, which reads commands on
//! its stdin and runs them one at a time, their output (stderr merged) and
//! exit code going out on its console. So the commands and their output
//! are the VM's stdin and output, journaled like any, and the kernel knows
//! nothing of them.
//!
//! A command goes to the guest as lines: the directory (empty for the
//! server's), the argument count, and the arguments, each with `\` and
//! newline escaped as `\\` and `\n`. After its output comes `<nonce>
//! <exit code>\n`; the nonce is random per environment, so output doesn't
//! fake it. Clients (`Env`) reach the environment's `Server` over a Unix
//! socket: `x` and a command's lines, `f` to fork, or `s` to stop; for a
//! command the answer is chunks of output (a u32 length, then the bytes)
//! and then a zero length and the exit code (i32), and for a fork the new
//! copy's id.
//!
//! A fork pauses the VM between commands (`Exit::Paused`) and copies it
//! (`Vm::fork`); the copy serves its own socket from then on (`serve`).

use crate::journal::Record;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use worldline_vmm::{Exit, Host, Net, Vm};

/// The server: the environment's own command (as `docker run -d`'s) runs in
/// the background with its output dropped, then each command in a
/// subshell, its stdin empty. POSIX sh, so it runs on any image.
const SERVER: &str = r#""$@" </dev/null >/dev/null 2>&1 &
unescape() { case $1 in *\\*) v=$(printf '%bx' "$1"); v=${v%x} ;; *) v=$1 ;; esac; }
while read -r cwd && read -r n; do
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

/// A command's lines for the server.
fn request(cwd: &str, argv: &[String]) -> Vec<u8> {
    let escape = |s: &str| s.replace('\\', "\\\\").replace('\n', "\\n");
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
    /// The client that asked to fork, answered by the copy.
    forker: Option<UnixStream>,
    net: Net,
    log: Box<dyn Write>,
}

impl Server {
    pub fn new(
        listener: UnixListener,
        path: PathBuf,
        nonce: &str,
        net: Net,
        log: Box<dyn Write>,
    ) -> Self {
        Server {
            listener,
            path,
            marker: format!("{nonce} ").into_bytes(),
            request: Vec::new(),
            client: None,
            out: Vec::new(),
            stopper: None,
            forker: None,
            net,
            log,
        }
    }

    /// In the forked copy: serve at `path` from now on, the parent's
    /// connections reset, and answer who asked with our `id`.
    fn forked(&mut self, id: &str, listener: UnixListener, path: PathBuf) {
        self.listener = listener;
        self.path = path;
        self.net.reset();
        if let Some(mut forker) = self.forker.take() {
            let _ = forker.write_all(id.as_bytes());
        }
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
        self.log.write_all(bytes)
    }

    /// The server asks for its next command: wait for a client.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.request.is_empty() {
            let (mut client, _) = self.listener.accept()?;
            let mut ask = Vec::new();
            client.read_to_end(&mut ask)?;
            match ask.split_first() {
                Some((b'x', request)) => {
                    self.request = request.to_vec();
                    self.client = Some(client);
                }
                Some((b's', _)) => {
                    self.stopper = Some(client);
                    return Ok(0); // end of input: the server exits, and the VM
                }
                Some((b'f', _)) => {
                    self.forker = Some(client);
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

    fn net(&mut self, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        Ok(self.net.call(request, answer))
    }

    fn now(&mut self) -> io::Result<u64> {
        Ok(worldline_vmm::host_time())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Serve an environment: run its VM until a client stops it, forking it
/// when one asks. The copy, in a new process, gets a new id and socket
/// beside ours, and its own journal: `record`'s (if any) so far. Returns
/// once the VM is gone.
pub fn serve(
    mut vm: Vm,
    mut host: Record<Server, Box<dyn Write>>,
    mut record: Option<String>,
) -> Result<(), Box<dyn Error>> {
    let exit = loop {
        match vm.run(&mut host)? {
            Exit::Paused if vm.fork()? => {
                let id = random_hex(6)?;
                let path = host.host().path.with_file_name(format!("{id}.sock"));
                if let Some(file) = &record {
                    let copy = format!("{file}.{id}");
                    fs::copy(file, &copy)?;
                    host.set_out(Box::new(File::options().append(true).open(&copy)?));
                    record = Some(copy); // a fork of the copy copies its journal
                }
                host.host().forked(&id, UnixListener::bind(&path)?, path);
            }
            Exit::Paused => host.host().forker = None, // the copy answers
            exit => break exit,
        }
    };
    let env = host.finish(&exit)?;
    drop(vm); // gone before `wl stop` returns: dropping `env` answers it
    drop(env);
    Ok(())
}

/// Random hex, for ids and nonces.
pub fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// A client of a live environment, what `wl exec`, `wl fork`, and `wl stop`
/// are (and `python/worldline.py` mirrors): each call a request on its
/// socket.
pub struct Env {
    pub socket: PathBuf,
}

impl Env {
    /// `wl run -d args`, with the `wl` at `wl`: a new environment.
    pub fn start(wl: &Path, args: &[&str]) -> io::Result<Env> {
        let run = Command::new(wl).args(["run", "-d"]).args(args).output()?;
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
        let mut s = ask(&self.socket, &[b"x", &request(cwd, argv)[..]].concat())?;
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

    /// A copy of the environment, between commands, beside it.
    pub fn fork(&self) -> io::Result<Env> {
        let mut id = String::new();
        ask(&self.socket, b"f")?.read_to_string(&mut id)?;
        if id.is_empty() {
            return Err(io::Error::other("the fork failed"));
        }
        Ok(Env { socket: self.socket.with_file_name(format!("{id}.sock")) })
    }

    /// End the environment, returning once its VM is gone. One busy with
    /// a command that never ends (a harness gave up on it) never reads
    /// the request: after a second, its process is killed.
    pub fn stop(&self) -> io::Result<()> {
        let mut s = ask(&self.socket, b"s")?;
        let pid = peer_pid(&s)?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        match s.read_to_end(&mut Vec::new()) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                unsafe { libc::kill(pid, libc::SIGKILL) };
                while unsafe { libc::kill(pid, 0) } == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                fs::remove_file(&self.socket)
            }
            r => r.map(|_| ()),
        }
    }
}

/// Send `request` to the server at `socket`; the connection, for the answer.
fn ask(socket: &Path, request: &[u8]) -> io::Result<UnixStream> {
    let mut s = UnixStream::connect(socket)?;
    s.write_all(request)?;
    s.shutdown(std::net::Shutdown::Write)?;
    Ok(s)
}

/// The process listening on `s`'s other end.
fn peer_pid(s: &UnixStream) -> io::Result<i32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let fd = std::os::fd::AsRawFd::as_raw_fd(s);
    let opt = (&raw mut cred).cast();
    match unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, opt, &mut len) } {
        0 => Ok(cred.pid),
        _ => Err(io::Error::last_os_error()),
    }
}
