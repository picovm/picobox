//! picobox's Python binding: `picobox.Env` and `picobox.Snapshot`
//! over `picobox_host::env`, the client `pbox` itself is (docs/running.md,
//! "Python"). A start spawns `pbox` (a fork inside a Python process of
//! many threads could deadlock its child on a lock another thread held)
//! and attaches to the new environment's API socket; everything else
//! is a request on that socket, in this process, on the caller's thread
//! (a command's timeout is the socket's: `Env::exec`'s deadline).

use picobox_host::counts::Count;
use picobox_host::env;
use pyo3::create_exception;
use pyo3::exceptions::{PyOSError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyByteArray, PyBytes, PyMemoryView};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{self, Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

create_exception!(
    picobox,
    Error,
    PyRuntimeError,
    "An environment that ended, a start that failed, or a journal that diverged; \
     from `exec`, with the command's `stdout` and `stderr` as far as they came."
);
create_exception!(
    picobox,
    Timeout,
    Error,
    "A command past its timeout, which ended its environment; its `stdout` and \
     `stderr` as far as they came."
);

/// Linux's MAX_ARG_STRLEN: an argument with its NUL, at most, in an execve.
const MAX_ARG_STRLEN: usize = 128 << 10;

/// Linux's E2BIG, an argument too long.
const E2BIG: i32 = 7;

/// A live environment: commands, copies, and its end.
#[pyclass(frozen, module = "picobox")]
struct Env {
    env: env::Env,
    /// The `pbox` serving it, if this process started it attached
    /// (`run`'s `detach=False`): waited for once it is stopped.
    server: Mutex<Option<Child>>,
}

/// A state held read-only in memory (an environment's, a checkpoint's, or
/// a recording's): it starts environments in its state.
#[pyclass(frozen, module = "picobox")]
struct Snapshot {
    snapshot: env::Snapshot,
}

/// A command's output, errors, exit code, and the journal index after
/// it (`pbox replay <journal> --at` and `replay`'s `at`), and with
/// `stat`, its guest instructions (`pbox exec --stat`'s; None without it,
/// or where this host has no counter or it shared the PMU).
#[pyclass(frozen, get_all, name = "Result", module = "picobox")]
struct Ran {
    stdout: Py<PyBytes>,
    stderr: Py<PyBytes>,
    exit_code: i32,
    index: u64,
    instructions: Option<u64>,
}

/// The environments and snapshots there are (`pbox ps`), live and
/// detached, this process's and others': each one's record as `pbox ps
/// --json` prints it, a dict (`started` in seconds since 1970, `parent`
/// None or `{"name", "index"}`, `memory` its server's resident bytes).
#[pyfunction]
fn list(py: Python<'_>) -> PyResult<Vec<Bound<'_, PyAny>>> {
    let loads = py.import("json")?.getattr("loads")?;
    let all = env::list(&picobox_host::store::data_dir())?;
    all.iter().map(|status| loads.call1((serde_json::to_string(status).unwrap(),))).collect()
}

/// `image`'s manifest digest (`sha256:<hex>`) in pbox's store, the one a
/// start of it runs; None if it isn't there.
#[pyfunction]
fn digest(image: &str) -> PyResult<Option<String>> {
    let data = picobox_host::store::data_dir();
    let hex =
        picobox_host::oci::resolve(&data, image).map_err(|e| Error::new_err(e.to_string()))?;
    Ok(hex.map(|hex| format!("sha256:{hex}")))
}

/// `__version__`: the package's version and, built from git, the commit
/// (`pbox --version`'s) as a PEP 440 local label, `+g<short>[.dirty]`.
fn version() -> String {
    let package = env!("CARGO_PKG_VERSION");
    let commit = picobox_host::COMMIT;
    if commit == package {
        return package.into(); // built without git
    }
    let (hex, dirty) = match commit.strip_suffix("-dirty") {
        Some(hex) => (hex, ".dirty"),
        None => (commit, ""),
    };
    let short = hex.get(..7).unwrap_or(hex);
    format!("{package}+g{short}{dirty}")
}

/// Forget `image` and remove the files no image left needs (`pbox gc
/// <image>`): the bytes removed.
#[pyfunction]
fn gc(py: Python<'_>, image: &str) -> PyResult<u64> {
    let data = picobox_host::store::data_dir();
    let gone = py.detach(|| picobox_host::store::gc(&data, &[image]).map_err(|e| e.to_string()));
    let gone = gone.map_err(Error::new_err)?;
    Ok(gone.iter().map(|(_, size)| size).sum())
}

#[pymethods]
impl Env {
    /// The live environment `name`, started elsewhere (`pbox run -d`).
    #[staticmethod]
    fn open(name: &str) -> PyResult<Env> {
        Ok(Env::of(env::Env::open(&picobox_host::store::data_dir(), name).map_err(ended)?))
    }

    #[getter]
    fn name(&self) -> &str {
        self.env.name()
    }

    /// Run `argv` (in `cwd`, or the image's directory; as `user`, docker's
    /// `--user`, or the image's USER; with `env`'s variables added),
    /// `stdin` its input, as `pbox exec` does. Past `timeout` seconds the
    /// whole environment is stopped, not the command alone, and `Timeout`
    /// raised: a hang-up can't end a command spinning without syscalls,
    /// which runs until the host stops the environment. A command that
    /// didn't finish raises with its `stdout` and `stderr` as far as they came.
    /// With `stat`, its guest instructions are counted (`instructions`).
    #[pyo3(signature = (argv, cwd=None, env=None, stdin=Vec::new(), timeout=None, user=None, stat=false))]
    #[allow(clippy::too_many_arguments)] // Python's keywords, each its own
    fn exec(
        &self,
        py: Python<'_>,
        argv: Vec<String>,
        cwd: Option<String>,
        env: Option<BTreeMap<String, String>>,
        stdin: Vec<u8>,
        timeout: Option<f64>,
        user: Option<String>,
        stat: bool,
    ) -> PyResult<Ran> {
        let cwd = cwd.unwrap_or_default();
        let user = user.unwrap_or_default();
        let vars: Vec<String> =
            env.into_iter().flatten().map(|(k, v)| format!("{k}={v}")).collect();
        // As the host's execve of `pbox exec` refused it.
        if argv.iter().chain(&vars).chain([&cwd]).any(|arg| arg.len() >= MAX_ARG_STRLEN) {
            return Err(PyOSError::new_err((E2BIG, "Argument list too long")));
        }
        let deadline = limit(timeout)?.and_then(|limit| Instant::now().checked_add(limit));
        let flags = if stat { env::COUNTED } else { 0 };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ran = py.detach(|| {
            // None for no input: no thread to send it.
            let stdin = (!stdin.is_empty()).then(|| Box::new(io::Cursor::new(stdin)) as _);
            let ran = self
                .env
                .exec(&cwd, &user, &argv, &vars, flags, deadline, stdin, &mut out, &mut err);
            match ran {
                // Past its limit: what the server's threads were doing,
                // then the environment stopped, which ends the command.
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    let threads = self.server_pid().map_or_default(threads);
                    let _ = self.env.stop();
                    self.reap();
                    let why =
                        format!("Command timed out after {} seconds{threads}", timeout.unwrap());
                    Err(Timeout::new_err(why))
                }
                ran => ran.map_err(ended),
            }
        });
        let failed = match ran {
            Ok((code, index, counts)) => {
                return Ok(Ran {
                    stdout: PyBytes::new(py, &out).unbind(),
                    stderr: PyBytes::new(py, &err).unbind(),
                    // Its low byte, as `pbox exec`'s exit leaves it.
                    exit_code: code & 0xFF,
                    index,
                    instructions: match counts.map(|c| c.instructions) {
                        Some(Count::Counted(n)) => Some(n),
                        _ => None,
                    },
                });
            }
            Err(failed) => failed,
        };
        // What the command printed before it ended, which an agent reads next.
        let raised = failed.value(py);
        raised.setattr("stdout", PyBytes::new(py, &out))?;
        raised.setattr("stderr", PyBytes::new(py, &err))?;
        Err(failed)
    }

    /// `source` copied into the environment at `path`, owned by root:
    /// bytes (`bytes`, `bytearray`, `memoryview`) as the file `path`, mode
    /// 0644, replacing what is there; else a host path (a `str` is always
    /// one, never data, or an `os.PathLike`): a file as the file, a
    /// directory's contents into the directory, made if missing.
    fn upload(&self, py: Python<'_>, source: Bound<'_, PyAny>, path: &str) -> PyResult<()> {
        let is_bytes = source.is_instance_of::<PyBytes>()
            || source.is_instance_of::<PyByteArray>()
            || source.is_instance_of::<PyMemoryView>();
        let copied = if is_bytes {
            let data = py.get_type::<PyBytes>().call1((source,))?;
            let data: &[u8] = data.extract()?;
            py.detach(|| self.env.upload_bytes(path, data).map_err(|e| e.to_string()))
        } else {
            let local: PathBuf = source.extract()?;
            py.detach(|| self.env.upload(&local, path).map_err(|e| e.to_string()))
        };
        copied.map_err(Error::new_err)
    }

    /// The environment's `path` copied out: to the host's `local`, a file
    /// as the file, a directory's contents into the directory, made if
    /// missing; with no `local`, the file's bytes returned, a symlink
    /// followed (a directory needs a `local`).
    #[pyo3(signature = (path, local=None))]
    fn download<'py>(
        &self,
        py: Python<'py>,
        path: &str,
        local: Option<PathBuf>,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let Some(local) = local else {
            let read = py.detach(|| self.env.download_bytes(path).map_err(|e| e.to_string()));
            return Ok(Some(PyBytes::new(py, &read.map_err(Error::new_err)?)));
        };
        let copied = py.detach(|| self.env.download(path, &local).map_err(|e| e.to_string()));
        copied.map_err(Error::new_err).map(|()| None)
    }

    /// A new environment in this one's state, live and independent: it
    /// ends with this process, as this one does, unless detached.
    fn branch(&self, py: Python<'_>) -> PyResult<Env> {
        Ok(Env::of(py.detach(|| self.env.branch()).map_err(ended)?))
    }

    /// `copies` new environments in this one's state, made at one pause,
    /// each as `branch`'s.
    fn branches(&self, py: Python<'_>, copies: u32) -> PyResult<Vec<Env>> {
        let made = py.detach(|| self.env.branches(copies)).map_err(ended)?;
        Ok(made.into_iter().map(Env::of).collect())
    }

    /// A snapshot of this environment's state, which branches copies of it.
    fn snapshot(&self, py: Python<'_>) -> PyResult<Snapshot> {
        let snapshot = py.detach(|| self.env.snapshot()).map_err(ended)?;
        Ok(Snapshot { snapshot })
    }

    /// The environment's checkpoint named `name` (a recorded
    /// environment's), a new file beside its journal, which `restore`
    /// starts from: its path.
    fn checkpoint(&self, py: Python<'_>, name: &str) -> PyResult<PathBuf> {
        py.detach(|| self.env.checkpoint(name)).map_err(ended)
    }

    /// End the environment, its command with it. A stop that fails still
    /// ends and reaps the server this process started, killing it if the
    /// request never reached it.
    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        let stopped = py.detach(|| self.env.stop());
        if stopped.is_err() {
            py.detach(|| self.kill());
        }
        py.detach(|| self.reap());
        stopped.map_err(ended)
    }

    fn __enter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    /// The environment stopped, if it is still there (a timeout ended it).
    fn __exit__(
        &self,
        py: Python<'_>,
        _kind: Py<PyAny>,
        _value: Py<PyAny>,
        _traceback: Py<PyAny>,
    ) -> PyResult<bool> {
        match py.detach(|| self.env.stop()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(ended(e)),
            _ => py.detach(|| self.reap()),
        }
        Ok(false)
    }
}

impl Env {
    /// One this process didn't start (`pbox` serving it).
    fn of(env: env::Env) -> Env {
        Env { env, server: Mutex::new(None) }
    }

    /// The pid of the `pbox` this process started, if any (the lock let
    /// go at once: commands at once each have their own limit).
    fn server_pid(&self) -> Option<u32> {
        let server = self.server.lock().unwrap_or_else(PoisonError::into_inner);
        server.as_ref().map(Child::id)
    }

    /// Kill the `pbox` this process started, if any and not yet reaped.
    fn kill(&self) {
        let mut server = self.server.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(server) = server.as_mut() {
            let _ = server.kill();
        }
    }

    /// Wait for the `pbox` this process started, if any, once it has ended.
    fn reap(&self) {
        let server = self.server.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut server) = server {
            let _ = server.wait();
        }
    }
}

#[pymethods]
impl Snapshot {
    #[getter]
    fn name(&self) -> &str {
        self.snapshot.name()
    }

    /// A new environment in the snapshot's state.
    fn branch(&self, py: Python<'_>) -> PyResult<Env> {
        Ok(Env::of(py.detach(|| self.snapshot.branch()).map_err(ended)?))
    }

    /// `copies` new environments in the snapshot's state, each as
    /// `branch`'s.
    fn branches(&self, py: Python<'_>, copies: u32) -> PyResult<Vec<Env>> {
        let made = py.detach(|| self.snapshot.branches(copies)).map_err(ended)?;
        Ok(made.into_iter().map(Env::of).collect())
    }

    /// The snapshot's checkpoint named `name` (a recorded environment's),
    /// a new file beside its journal, which `restore` makes a snapshot of
    /// again: its path.
    fn checkpoint(&self, py: Python<'_>, name: &str) -> PyResult<PathBuf> {
        py.detach(|| self.snapshot.checkpoint(name)).map_err(ended)
    }

    /// End the snapshot, freeing its memory.
    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.snapshot.stop()).map_err(ended)
    }
}

/// A new environment of `image` running its command (or `args`), as
/// `pbox run -d` with those flags makes one (`memory` in bytes, or a size
/// as `-m` takes it: `8g`; `publish` an address as `--publish` takes it,
/// False for none, and by default a free one); it stays up when the
/// command ends, and ends with this process unless `detach`. Not up within
/// `timeout` seconds, its `pbox` is killed and `Timeout` raised, saying
/// what its threads were doing (not with `detach`, whose `pbox` forks the
/// server, which a kill would miss).
#[pyfunction]
#[pyo3(signature = (
    image, args=Vec::new(), *, memory=None, publish=None, journal=None,
    name=None, entrypoint=None, console=false, detach=false, timeout=None,
))]
#[allow(clippy::too_many_arguments)] // Python's keywords, `pbox run`'s flags
fn run(
    py: Python<'_>,
    image: String,
    args: Vec<String>,
    memory: Option<Bound<'_, PyAny>>,
    publish: Option<Bound<'_, PyAny>>,
    journal: Option<PathBuf>,
    name: Option<String>,
    entrypoint: Option<String>,
    console: bool,
    detach: bool,
    timeout: Option<f64>,
) -> PyResult<Env> {
    let mut flags = flags(memory, publish, journal, name, console)?;
    if let Some(entrypoint) = entrypoint {
        flags.extend(["--entrypoint".into(), entrypoint]);
    }
    let rest = [flags, vec![image], args].concat();
    started(py, rest, detach, timeout)
}

/// A new environment of `image` running no command, up until it is
/// stopped (`pbox run -d --idle`); `run`'s keywords.
#[pyfunction]
#[pyo3(signature = (
    image, *, memory=None, publish=None, journal=None, name=None, console=false,
    detach=false, timeout=None,
))]
#[allow(clippy::too_many_arguments)] // Python's keywords, `pbox run`'s flags
fn start(
    py: Python<'_>,
    image: String,
    memory: Option<Bound<'_, PyAny>>,
    publish: Option<Bound<'_, PyAny>>,
    journal: Option<PathBuf>,
    name: Option<String>,
    console: bool,
    detach: bool,
    timeout: Option<f64>,
) -> PyResult<Env> {
    let flags = flags(memory, publish, journal, name, console)?;
    let rest = [vec!["--idle".into()], flags, vec![image]].concat();
    started(py, rest, detach, timeout)
}

/// `pbox run`'s flags for `run`'s and `start`'s keywords of the same names.
fn flags(
    memory: Option<Bound<'_, PyAny>>,
    publish: Option<Bound<'_, PyAny>>,
    journal: Option<PathBuf>,
    name: Option<String>,
    console: bool,
) -> PyResult<Vec<String>> {
    let memory = memory.map(|size| size.str()).transpose()?;
    let memory = memory.map(|size| size.to_string());
    let mut flags: Vec<String> = Vec::new();
    // `publish=False`: `--no-publish`; an address: `--publish`; none: a free one.
    let addr = match publish {
        Some(addr) if addr.is_instance_of::<PyBool>() && !addr.is_truthy()? => {
            flags.push("--no-publish".into());
            None
        }
        addr => addr.map(|addr| addr.extract::<String>()).transpose()?,
    };
    let options = [
        ("-m", memory),
        ("--publish", addr),
        ("--journal", journal.map(|path| path.to_string_lossy().into_owned())),
        ("--name", name),
    ];
    for (flag, value) in options {
        if let Some(value) = value {
            flags.extend([flag.into(), value]);
        }
    }
    if console {
        flags.push("--console".into());
    }
    Ok(flags)
}

/// A snapshot of the checkpoint at `path` (`Env.checkpoint`), as `pbox
/// restore <file>`; it stays until dropped.
#[pyfunction]
fn restore(py: Python<'_>, path: PathBuf) -> PyResult<Snapshot> {
    kept(py, &["restore".into(), path.into_os_string()])
}

/// A snapshot of the recorded environment of `journal` as it was at index
/// `at` (a command's `index`), as `pbox replay <journal> --at`; it stays
/// until dropped.
#[pyfunction]
fn replay(py: Python<'_>, journal: PathBuf, at: u64) -> PyResult<Snapshot> {
    kept(py, &["replay".into(), journal.into_os_string(), "--at".into(), at.to_string().into()])
}

/// The snapshot `pbox <args>` makes, its name printed once it is up; it
/// and its branches end with this process (`--end-with`, a pidfd of it).
fn kept(py: Python<'_>, args: &[std::ffi::OsString]) -> PyResult<Snapshot> {
    let pbox = pbox(py)?;
    let owner = ["--end-with".to_string(), process::id().to_string()];
    py.detach(|| {
        let made = Command::new(&pbox).args(args).args(owner).stdin(Stdio::null()).output()?;
        if !made.status.success() {
            return Err(Error::new_err(String::from_utf8_lossy(&made.stderr).trim().to_owned()));
        }
        let name = String::from_utf8_lossy(&made.stdout);
        let snapshot = env::Snapshot::open(&picobox_host::store::data_dir(), name.trim());
        Ok(Snapshot { snapshot: snapshot.map_err(ended)? })
    })
}

/// The environment `pbox run -d <rest>` starts, with `--end-with` this
/// process unless `detach`: then `pbox` serves it itself, this process's
/// child to its end, which it ends with. Past `timeout` seconds, the
/// `pbox` is killed and the error is `Timeout`.
fn started(py: Python<'_>, rest: Vec<String>, detach: bool, timeout: Option<f64>) -> PyResult<Env> {
    if detach && timeout.is_some() {
        return Err(PyValueError::new_err("timeout: not with detach"));
    }
    let limit = limit(timeout)?;
    let ends_with =
        if detach { vec![] } else { vec!["--end-with".into(), process::id().to_string()] };
    let pbox = pbox(py)?;
    py.detach(|| {
        let mut command = Command::new(&pbox);
        command.args(["run", "-d"]).args(ends_with).args(rest);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut server = spawn(command)?;
        // To its end: the name once the environment is up (the server's
        // stdout then /dev/null), or nothing; read by a thread of its own,
        // for a start stuck past `limit` (Duration::MAX: none).
        let mut stdout = server.stdout.take().unwrap();
        let (read, said) = mpsc::channel();
        thread::spawn(move || {
            let mut name = String::new();
            let _ = read.send(stdout.read_to_string(&mut name).map(|_| name));
        });
        let Ok(name) = said.recv_timeout(limit.unwrap_or(Duration::MAX)) else {
            let seconds = limit.unwrap().as_secs_f64();
            let why = format!("pbox run passed {seconds} s{}", threads(server.id()));
            let _ = server.kill();
            server.wait()?;
            return Err(Timeout::new_err(why));
        };
        let name = name?;
        if name.trim().is_empty() {
            let mut why = String::new();
            server.stderr.take().unwrap().read_to_string(&mut why)?;
            server.wait()?;
            return Err(Error::new_err(why.trim().to_owned()));
        }
        let env = env::Env::open(&picobox_host::store::data_dir(), name.trim()).map_err(ended)?;
        if detach {
            server.wait()?; // `pbox run -d` exits once the environment is up
            return Ok(Env::of(env));
        }
        Ok(Env { env, server: Mutex::new(Some(server)) })
    })
}

/// `command` spawned by one thread that never ends: the kernel ends a
/// server started with `--end-with` when the thread that spawned it ends
/// (PR_SET_PDEATHSIG follows the parent thread), and Python's calls come
/// on threads that do (asyncio's pool). A new one in a forked process,
/// which has only the thread that forked.
fn spawn(command: Command) -> io::Result<Child> {
    type Spawner = Sender<(Command, Sender<io::Result<Child>>)>;
    static SPAWNER: Mutex<Option<(u32, Spawner)>> = Mutex::new(None);
    let mut spawner = SPAWNER.lock().unwrap_or_else(PoisonError::into_inner);
    let ours = matches!(&*spawner, Some((pid, _)) if *pid == process::id());
    if !ours {
        let (to, from) = mpsc::channel::<(Command, Sender<io::Result<Child>>)>();
        thread::spawn(move || {
            for (mut command, answer) in from {
                let _ = answer.send(command.spawn());
            }
        });
        *spawner = Some((process::id(), to));
    }
    let (answer, spawned) = mpsc::channel();
    spawner.as_ref().unwrap().1.send((command, answer)).unwrap();
    drop(spawner);
    spawned.recv().unwrap()
}

/// The `pbox` to spawn: `PICOBOX_PBOX`, else the one beside this module
/// (a wheel's), else the PATH's.
fn pbox(py: Python<'_>) -> PyResult<PathBuf> {
    if let Some(pbox) = std::env::var_os("PICOBOX_PBOX") {
        return Ok(pbox.into());
    }
    let module: PathBuf = py.import("picobox")?.getattr("__file__")?.extract()?;
    let beside = module.with_file_name("pbox");
    Ok(if beside.exists() { beside } else { "pbox".into() })
}

/// `timeout` seconds, if given.
fn limit(timeout: Option<f64>) -> PyResult<Option<Duration>> {
    let limit = timeout.map(Duration::try_from_secs_f64).transpose();
    limit.map_err(|e| PyValueError::new_err(format!("timeout: {e}")))
}

/// What each thread of process `pid` is doing, for a start or a command
/// stuck past its limit: a line each, after "; its threads:", of its
/// ids, state, kernel wait, and CPU ticks (Yama lets a user read neither
/// a stack nor a syscall).
fn threads(pid: u32) -> String {
    let mut said = String::from("; its threads:");
    let tasks = fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten();
    for task in tasks {
        let stat = fs::read_to_string(task.path().join("stat")).unwrap_or_default();
        let wait = fs::read_to_string(task.path().join("wchan")).unwrap_or_default();
        // After the command's name (which may hold spaces): the state
        // first, user and system ticks 12th and 13th.
        let after_name = stat.rsplit_once(") ").map_or("", |(_, fields)| fields);
        let fields: Vec<&str> = after_name.split(' ').collect();
        let tick = |i: usize| fields.get(i).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        let tid = task.file_name().to_string_lossy().into_owned();
        said += &format!("\n{pid}/{tid} {} {wait} {}", fields[0], tick(11) + tick(12));
    }
    said
}

/// An error of the API socket or its server: `Error` for an
/// environment not there or ended (gone mid-command: the answer cut short,
/// or the socket reset), else the OSError it is, with its errno.
fn ended(e: io::Error) -> PyErr {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, NotFound, Other, UnexpectedEof};
    match (e.kind(), e.raw_os_error()) {
        (NotFound | Other | UnexpectedEof | BrokenPipe | ConnectionReset, _) => {
            Error::new_err(e.to_string())
        }
        (_, Some(errno)) => PyOSError::new_err((errno, e.to_string())),
        _ => e.into(),
    }
}

#[pymodule(name = "picobox")]
mod python {
    #[pymodule_export]
    use super::{
        Env, Error, Ran, Snapshot, Timeout, digest, gc, list, replay, restore, run, start,
    };

    use pyo3::prelude::*;

    #[pymodule_init]
    fn init(m: &Bound<'_, PyModule>) -> PyResult<()> {
        m.add("__version__", super::version())
    }
}
