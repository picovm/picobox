//! picobox's Python binding: `picobox.Env` and `picobox.Snapshot`
//! over `picobox_runtime::env`, the client `pbox` itself is (docs/running.md,
//! "Python"). A start spawns `pbox` (a fork inside a Python process of
//! many threads could deadlock its child on a lock another thread held)
//! and attaches to the new environment's API socket; everything else
//! is a request on that socket, in this process, on the caller's thread
//! (a command's timeout and Python's signals are checked by `Env::exec`
//! as it waits).

use picobox_runtime::Exec;
use picobox_runtime::env::{self, Source};
use pyo3::create_exception;
use pyo3::exceptions::{PyOSError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

create_exception!(
    picobox,
    Error,
    PyRuntimeError,
    "A start that failed, a journal that diverged, or an environment's end, \
     as `Ended`; from `exec`, with the command's `stdout` and `stderr` as far \
     as they came."
);
create_exception!(
    picobox,
    Ended,
    Error,
    "An environment or snapshot not there: stopped, past a timeout, ended on \
     its own, or never started; or one that ended mid-command."
);
create_exception!(
    picobox,
    Timeout,
    Error,
    "A command past its timeout, which ended its environment; its `stdout` and \
     `stderr` as far as they came."
);

/// A live environment: commands, copies, and its end.
#[pyclass(frozen, module = "picobox")]
struct Env {
    env: env::Env,
    /// The `pbox` serving it, if this process started it (`run`'s, not
    /// a branch's): waited for once it is stopped.
    server: Mutex<Option<Child>>,
    /// Set by the first stop, the one that waits for `server`: another at
    /// once would find the server on its way out and kill it.
    stopped: AtomicBool,
    /// Only the creating process stops it on drop. None for a borrowed name.
    owner: Option<u32>,
}

/// A state held read-only in memory (an environment's, a checkpoint's, or
/// a recording's): it starts environments in its state.
#[pyclass(frozen, module = "picobox")]
struct Snapshot {
    snapshot: env::Snapshot,
    /// Only the creating process stops it on drop. None for a borrowed name.
    owner: Option<u32>,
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

#[pymethods]
impl Ran {
    /// Its code and index, and the start of its output and errors.
    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let start = |bytes: &Py<PyBytes>| -> PyResult<String> {
            let bytes = bytes.as_bytes(py);
            let shown = PyBytes::new(py, &bytes[..bytes.len().min(REPR_BYTES)]).repr()?;
            let cut = if bytes.len() > REPR_BYTES { "..." } else { "" };
            Ok(format!("{shown}{cut}"))
        };
        let (code, index) = (self.exit_code, self.index);
        let (stdout, stderr) = (start(&self.stdout)?, start(&self.stderr)?);
        Ok(format!(
            "picobox.Result(exit_code={code}, index={index}, stdout={stdout}, stderr={stderr})"
        ))
    }
}

/// How many bytes of a command's output and errors its `repr` shows.
const REPR_BYTES: usize = 60;

/// `image`'s manifest digest (`sha256:<hex>`) in pbox's store, the one a
/// start of it runs; None if it isn't there.
#[pyfunction]
fn digest(image: &str) -> PyResult<Option<String>> {
    let data = picobox_runtime::store::data_dir();
    let hex =
        picobox_runtime::image::resolve(&data, image).map_err(|e| Error::new_err(e.to_string()))?;
    Ok(hex.map(|hex| format!("sha256:{hex}")))
}

/// `__version__`: the package's version and the commit
/// (`pbox --version`'s) as a PEP 440 local label, `+g<short>[.dirty]`.
fn version() -> String {
    let package = env!("CARGO_PKG_VERSION");
    let commit = picobox_runtime::COMMIT;
    let (hex, dirty) = match commit.strip_suffix("-dirty") {
        Some(hex) => (hex, ".dirty"),
        None => (commit, ""),
    };
    format!("{package}+g{}{dirty}", &hex[..7])
}

/// Forget `image` and remove the files no image left needs (`pbox gc
/// <image>`): the bytes removed.
#[pyfunction]
fn gc(py: Python<'_>, image: &str) -> PyResult<u64> {
    let data = picobox_runtime::store::data_dir();
    let gone = py.detach(|| picobox_runtime::store::gc(&data, &[image]).map_err(|e| e.to_string()));
    let gone = gone.map_err(Error::new_err)?;
    Ok(gone.iter().map(|(_, size)| size).sum())
}

#[pymethods]
impl Env {
    /// Borrow a running server by name. Leaving the block keeps it running.
    #[staticmethod]
    fn open(name: &str) -> PyResult<Self> {
        let env =
            env::Env::open(&picobox_runtime::store::data_dir(), name).map_err(client_error)?;
        let mut handle = Env::new(env, None);
        handle.owner = None;
        Ok(handle)
    }

    #[getter]
    fn name(&self) -> &str {
        self.env.name()
    }

    fn __repr__(&self) -> String {
        format!("<picobox.Env {}>", self.env.name())
    }

    /// Run `argv` (in `cwd`, or the image's directory; as `user`, docker's
    /// `--user`, or the image's USER; with `env`'s variables added),
    /// `stdin` its input, as `pbox exec` does. Past `timeout` seconds the
    /// whole environment is stopped, not the command alone, and `Timeout`
    /// raised: a hang-up can't end a command spinning without syscalls,
    /// which runs until the host stops the environment. A signal's
    /// exception (Ctrl-C's KeyboardInterrupt), checked for every 100 ms
    /// as it runs, is raised at once, the command left by a hang-up,
    /// which kills it as it ends a command (one spinning without
    /// syscalls runs on). A command that didn't finish raises with its
    /// `stdout` and `stderr` as far as they came.
    /// A borrowed or inherited handle cannot set a timeout, since only the
    /// owner may stop the environment.
    /// With `stat`, its guest instructions are counted (`instructions`).
    #[pyo3(signature = (argv, *, cwd=None, env=None, stdin=None, timeout=None, user=None, stat=false))]
    #[allow(clippy::too_many_arguments)] // Python's keywords, each its own
    fn exec(
        &self,
        py: Python<'_>,
        argv: Vec<String>,
        cwd: Option<String>,
        env: Option<BTreeMap<String, String>>,
        stdin: Option<Vec<u8>>,
        timeout: Option<f64>,
        user: Option<String>,
        stat: bool,
    ) -> PyResult<Ran> {
        if timeout.is_some() && self.owner != Some(process::id()) {
            return Err(PyValueError::new_err(
                "timeout requires an environment owned by this process",
            ));
        }
        let command = Exec {
            cwd: cwd.unwrap_or_default(),
            user: user.unwrap_or_default(),
            argv,
            env: env.into_iter().flatten().map(|(k, v)| format!("{k}={v}")).collect(),
        };
        let deadline = limit(timeout)?.and_then(|limit| Instant::now().checked_add(limit));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ran = py.detach(|| {
            // None for no input: no thread to send it.
            let stdin = stdin.filter(|s| !s.is_empty()).map(|s| Box::new(io::Cursor::new(s)) as _);
            let mut signalled = None;
            let mut check = || {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Python::attach(|py| py.check_signals()).map_err(|raised| {
                    signalled = Some(raised);
                    io::ErrorKind::Interrupted.into()
                })
            };
            let options =
                env::ExecOptions { terminal: false, stat, stdin, check: Some(&mut check) };
            let ran = self.env.exec(&command, options, &mut out, &mut err);
            if let Some(raised) = signalled {
                return Err(raised);
            }
            match ran {
                // Past its limit: what the server's threads were doing,
                // then the environment stopped, which ends the command.
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    let threads = self.server_pid().map_or_default(threads);
                    let _ = self.end_detached();
                    let why =
                        format!("Command timed out after {} seconds{threads}", timeout.unwrap());
                    Err(Timeout::new_err(why))
                }
                ran => ran.map_err(client_error),
            }
        });
        let failed = match ran {
            Ok(env::Exited { code, index, counts }) => {
                return Ok(Ran {
                    stdout: PyBytes::new(py, &out).unbind(),
                    stderr: PyBytes::new(py, &err).unbind(),
                    // Its low byte, as `pbox exec`'s exit leaves it.
                    exit_code: code & 0xFF,
                    index,
                    instructions: counts.and_then(|c| c.instructions.value()),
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

    /// The host's `local` copied into the environment at `path`, owned
    /// by root: a file as the file, a directory's contents into the
    /// directory, made if missing: the journal index after it (`replay`'s
    /// `at`). Errors as `read`'s.
    fn upload(&self, py: Python<'_>, local: PathBuf, path: &str) -> PyResult<u64> {
        py.detach(|| {
            let packed = env::Packed::of(&local)?;
            self.env.upload(packed, path).map_err(transferred)
        })
    }

    /// The environment's `path` copied out to the host's `local`: a file
    /// as the file, a directory's contents into the directory, made if
    /// missing. Errors as `read`'s.
    fn download(&self, py: Python<'_>, path: &str, local: PathBuf) -> PyResult<()> {
        py.detach(|| self.env.download(path, &local).map_err(transferred))
    }

    /// `data` as the file `path` in the environment, replacing what is
    /// there, owned by root, mode 0644: `upload` of bytes, its journal
    /// index returned. Errors as `read`'s.
    fn write(&self, py: Python<'_>, path: &str, data: &[u8]) -> PyResult<u64> {
        py.detach(|| self.env.write(path, data).map_err(transferred))
    }

    /// The bytes of the environment's file `path`, a symlink followed. An
    /// errno in the guest raises as OSError (FileNotFoundError for a path
    /// not there), the environment's end as `Ended`, anything else `Error`.
    fn read<'py>(&self, py: Python<'py>, path: &str) -> PyResult<Bound<'py, PyBytes>> {
        let read = py.detach(|| self.env.read(path).map_err(transferred))?;
        Ok(PyBytes::new(py, &read))
    }

    /// A new environment in this one's state, live and independent: it
    /// ends once dropped, and with this process, as this one does.
    fn branch(&self, py: Python<'_>) -> PyResult<Env> {
        Ok(Env::new(py.detach(|| self.env.branch()).map_err(client_error)?, None))
    }

    /// `copies` new environments in this one's state, made at one pause,
    /// each as `branch`'s.
    fn branches(&self, py: Python<'_>, copies: u32) -> PyResult<Vec<Env>> {
        let made = py.detach(|| self.env.branches(copies)).map_err(client_error)?;
        Ok(made.into_iter().map(|env| Env::new(env, None)).collect())
    }

    /// A snapshot of this environment's state, which branches copies of it.
    fn snapshot(&self, py: Python<'_>) -> PyResult<Snapshot> {
        let snapshot = py.detach(|| self.env.snapshot()).map_err(client_error)?;
        Ok(Snapshot::new(snapshot))
    }

    /// The environment's checkpoint named `name` (a recorded
    /// environment's), a new file beside its journal, which `restore`
    /// starts from: its path.
    fn checkpoint(&self, py: Python<'_>, name: &str) -> PyResult<PathBuf> {
        py.detach(|| self.env.checkpoint(name)).map_err(client_error)
    }

    /// End the environment, its command with it. A stop that fails still
    /// ends and reaps the server this process started, killed first. In
    /// a process forked from the one that made it, nothing.
    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        self.end(py).map_err(client_error)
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
        match self.end(py) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(client_error(e)),
            _ => Ok(false),
        }
    }
}

impl Env {
    /// `stop`, the client's error kept for `__exit__` to tell one gone;
    /// nothing in a process forked from the one that made it, whose
    /// environment it is.
    fn end(&self, py: Python<'_>) -> io::Result<()> {
        if self.owner != Some(process::id()) {
            return Ok(());
        }
        py.detach(|| self.end_detached())
    }

    /// `end` where the GIL isn't held, or Python is gone: the environment
    /// stopped, then the `pbox` this process started, if any and not yet
    /// waited for, killed if the stop failed, and waited for.
    fn end_detached(&self) -> io::Result<()> {
        if self.stopped.swap(true, Ordering::Relaxed) {
            let missing = format!("no such environment: {}", self.env.name());
            return Err(io::Error::new(io::ErrorKind::NotFound, missing));
        }
        let stopped = self.env.stop();
        let server = self.server.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut server) = server {
            if stopped.is_err() {
                let _ = server.kill();
            }
            let _ = server.wait();
        }
        stopped
    }

    /// One of this process's, `server` the `pbox` serving it if this
    /// process started it (`run`'s, not a branch's).
    fn new(env: env::Env, server: Option<Child>) -> Env {
        Env {
            env,
            server: Mutex::new(server),
            stopped: AtomicBool::new(false),
            owner: Some(process::id()),
        }
    }

    /// The pid of the `pbox` this process started, if any (the lock let
    /// go at once: commands at once each have their own limit).
    fn server_pid(&self) -> Option<u32> {
        let server = self.server.lock().unwrap_or_else(PoisonError::into_inner);
        server.as_ref().map(Child::id)
    }
}

impl Drop for Env {
    /// The environment stopped (if it is still there), in the process
    /// that made it alone: a forked child has a copy of the handle.
    fn drop(&mut self) {
        if self.owner == Some(process::id()) {
            ended_on_drop(|| self.end_detached());
        }
    }
}

impl Snapshot {
    fn new(snapshot: env::Snapshot) -> Snapshot {
        Snapshot { snapshot, owner: Some(process::id()) }
    }

    /// `stop`, the client's error kept for `__exit__`; nothing in a
    /// process forked from the one that made it.
    fn end(&self, py: Python<'_>) -> io::Result<()> {
        if self.owner != Some(process::id()) {
            return Ok(());
        }
        py.detach(|| self.snapshot.stop())
    }
}

impl Drop for Snapshot {
    /// Stopped (if it is still there), in the process that made it alone.
    fn drop(&mut self) {
        if self.owner == Some(process::id()) {
            ended_on_drop(|| self.snapshot.stop());
        }
    }
}

/// `end` run as a handle is dropped, the GIL let go for it while Python
/// is up (not as it shuts down), its error dropped: an object's end has
/// no caller to raise to.
fn ended_on_drop(end: impl Fn() -> io::Result<()> + Sync) {
    let ended = Python::try_attach(|py| py.detach(&end));
    if ended.is_none() {
        let _ = end();
    }
}

#[pymethods]
impl Snapshot {
    /// Borrow a running server by name. Leaving the block keeps it running.
    #[staticmethod]
    fn open(name: &str) -> PyResult<Self> {
        let snapshot =
            env::Snapshot::open(&picobox_runtime::store::data_dir(), name).map_err(client_error)?;
        Ok(Snapshot { snapshot, owner: None })
    }

    #[getter]
    fn name(&self) -> &str {
        self.snapshot.name()
    }

    fn __repr__(&self) -> String {
        format!("<picobox.Snapshot {}>", self.snapshot.name())
    }

    /// A new environment in the snapshot's state.
    fn branch(&self, py: Python<'_>) -> PyResult<Env> {
        Ok(Env::new(py.detach(|| self.snapshot.branch()).map_err(client_error)?, None))
    }

    /// `copies` new environments in the snapshot's state, each as
    /// `branch`'s.
    fn branches(&self, py: Python<'_>, copies: u32) -> PyResult<Vec<Env>> {
        let made = py.detach(|| self.snapshot.branches(copies)).map_err(client_error)?;
        Ok(made.into_iter().map(|env| Env::new(env, None)).collect())
    }

    /// The snapshot's checkpoint named `name` (a recorded environment's),
    /// a new file beside its journal, which `restore` makes a snapshot of
    /// again: its path.
    fn checkpoint(&self, py: Python<'_>, name: &str) -> PyResult<PathBuf> {
        py.detach(|| self.snapshot.checkpoint(name)).map_err(client_error)
    }

    /// End the snapshot, freeing its memory; in a process forked from the
    /// one that made it, nothing.
    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        self.end(py).map_err(client_error)
    }

    fn __enter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    /// The snapshot stopped, if it is still there.
    fn __exit__(
        &self,
        py: Python<'_>,
        _kind: Py<PyAny>,
        _value: Py<PyAny>,
        _traceback: Py<PyAny>,
    ) -> PyResult<bool> {
        match self.end(py) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(client_error(e)),
            _ => Ok(false),
        }
    }
}

/// A new environment of `image` (its command, or `args`; none for an
/// `entrypoint` of "" and no `args`), as `pbox run -d`
/// with those flags makes one (`memory` in bytes, or a size as `-m` takes
/// it: `8g`; `publish` False for `--no-publish`); it ends once dropped, and with
/// this process. Not up within `timeout` seconds, its `pbox` is killed and
/// `Timeout` raised, saying what its threads were doing.
#[pyfunction]
#[pyo3(signature = (
    image, args=Vec::new(), *, memory=None, publish=true, journal=None,
    name=None, entrypoint=None, console=false, timeout=None,
))]
#[allow(clippy::too_many_arguments)] // Python's keywords, `pbox run`'s flags
fn run(
    py: Python<'_>,
    image: String,
    args: Vec<String>,
    memory: Option<Bound<'_, PyAny>>,
    publish: bool,
    journal: Option<PathBuf>,
    name: Option<String>,
    entrypoint: Option<String>,
    console: bool,
    timeout: Option<f64>,
) -> PyResult<Env> {
    let memory = memory.map(|size| size.str()).transpose()?;
    let memory = memory.map(|size| size.to_string());
    let mut flags: Vec<String> = Vec::new();
    if !publish {
        flags.push("--no-publish".into());
    }
    let options = [
        ("-m", memory),
        ("--journal", journal.map(|path| path.to_string_lossy().into_owned())),
        ("--name", name),
        ("--entrypoint", entrypoint),
    ];
    for (flag, value) in options {
        if let Some(value) = value {
            flags.extend([flag.into(), value]);
        }
    }
    if console {
        flags.push("--console".into());
    }
    let rest = [flags, vec![image], args].concat();
    start_env(py, rest, limit(timeout)?)
}

/// A snapshot of the checkpoint at `path` (`Env.checkpoint`), as `pbox
/// restore <file>`; it stays until stopped (`stop`, a `with` block's end,
/// or dropped), or this process ends.
#[pyfunction]
fn restore(py: Python<'_>, path: PathBuf) -> PyResult<Snapshot> {
    start_saved(py, "restore", path, None, env::Snapshot::open).map(Snapshot::new)
}

/// A snapshot of the recorded environment of `journal` as it was at index
/// `at` (a command's `index`), as `pbox replay <journal> --at`; it stays
/// as `restore`'s does.
#[pyfunction]
fn replay(py: Python<'_>, journal: PathBuf, at: u64) -> PyResult<Snapshot> {
    start_saved(py, "replay", journal, Some(at), env::Snapshot::open).map(Snapshot::new)
}

/// Start one environment from a checkpoint, or from a journal at event `at`.
#[pyfunction]
#[pyo3(signature = (path, *, at=None))]
fn branch(py: Python<'_>, path: PathBuf, at: Option<u64>) -> PyResult<Env> {
    let env = start_saved(py, "branch", path, at, env::Env::open)?;
    Ok(Env::new(env, None))
}

/// The server prints its name once ready. It and its branches end with
/// this process (`--end-with`, a pidfd of it).
fn start_saved<T: Send>(
    py: Python<'_>,
    command: &str,
    path: PathBuf,
    at: Option<u64>,
    open: fn(&Path, &str) -> io::Result<T>,
) -> PyResult<T> {
    let mut pbox = Command::new(pbox(py)?);
    pbox.arg(command).arg(path);
    if let Some(index) = at {
        pbox.arg("--at").arg(index.to_string());
    }
    pbox.arg("--end-with").arg(process::id().to_string());
    py.detach(|| {
        let output = pbox.stdin(Stdio::null()).output()?;
        if !output.status.success() {
            return Err(Error::new_err(String::from_utf8_lossy(&output.stderr).trim().to_owned()));
        }
        let name = String::from_utf8_lossy(&output.stdout);
        open(&picobox_runtime::store::data_dir(), name.trim()).map_err(client_error)
    })
}

/// The environment `pbox run -d <rest>` starts, with `--end-with` this
/// process: `pbox` serves it itself, this process's child to its end.
/// Past `limit`, the `pbox` is killed and the error is `Timeout`.
fn start_env(py: Python<'_>, rest: Vec<String>, limit: Option<Duration>) -> PyResult<Env> {
    let ends_with = ["--end-with".into(), process::id().to_string()];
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
        let (name_tx, name_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut name = String::new();
            let _ = name_tx.send(stdout.read_to_string(&mut name).map(|_| name));
        });
        let Ok(name) = name_rx.recv_timeout(limit.unwrap_or(Duration::MAX)) else {
            let seconds = limit.unwrap().as_secs_f64();
            let why = format!("pbox run passed {seconds} s{}", threads(server.id()));
            let _ = server.kill();
            server.wait()?;
            return Err(Timeout::new_err(why));
        };
        let name = name?;
        let name = name.strip_suffix('\n').unwrap_or(&name);
        if name.is_empty() {
            let mut why = String::new();
            server.stderr.take().unwrap().read_to_string(&mut why)?;
            server.wait()?;
            return Err(Error::new_err(why.trim().to_owned()));
        }
        let env =
            env::Env::open(&picobox_runtime::store::data_dir(), name).map_err(client_error)?;
        Ok(Env::new(env, Some(server)))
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
    let same_process = matches!(&*spawner, Some((pid, _)) if *pid == process::id());
    if !same_process {
        let (request_tx, request_rx) = mpsc::channel::<(Command, Sender<io::Result<Child>>)>();
        thread::spawn(move || {
            for (mut command, reply_tx) in request_rx {
                let _ = reply_tx.send(command.spawn());
            }
        });
        *spawner = Some((process::id(), request_tx));
    }
    let (reply_tx, reply_rx) = mpsc::channel();
    spawner.as_ref().unwrap().1.send((command, reply_tx)).unwrap();
    drop(spawner);
    reply_rx.recv().unwrap()
}

/// The `pbox` to spawn: the one beside this module (a wheel's), else the
/// PATH's.
fn pbox(py: Python<'_>) -> PyResult<PathBuf> {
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

/// An error of the API socket or its server: `Ended` for an environment
/// not there or ended (gone mid-command: the answer cut short, or the
/// socket reset), `Error` for one that refused (a checkpoint's name
/// taken, a stop not taken), else the OSError it is, with its errno.
fn client_error(e: io::Error) -> PyErr {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, NotFound, Other, UnexpectedEof};
    match (e.kind(), e.raw_os_error()) {
        (NotFound | UnexpectedEof | BrokenPipe | ConnectionReset, _) => {
            Ended::new_err(e.to_string())
        }
        (Other, _) => Error::new_err(e.to_string()),
        (_, Some(errno)) => PyOSError::new_err((errno, e.to_string())),
        _ => e.into(),
    }
}

/// A file call's error: `client_error`'s for the socket's, OSError for an errno
/// init's tool ended on in the guest, else `Error` (a fifo not copied, a
/// path naming no file).
fn transferred(e: Box<dyn std::error::Error>) -> PyErr {
    let e = match e.downcast::<io::Error>() {
        Ok(e) => return client_error(*e),
        Err(e) => e,
    };
    match e.downcast_ref::<env::Failed>() {
        Some(env::Failed { why, errno: Some(errno) }) => PyOSError::new_err((*errno, why.clone())),
        _ => Error::new_err(e.to_string()),
    }
}

#[pymodule(name = "picobox")]
mod python {
    #[pymodule_export]
    use super::{
        Ended, Env, Error, Ran, Snapshot, Timeout, branch, digest, gc, replay, restore, run,
    };

    use pyo3::prelude::*;

    #[pymodule_init]
    fn init(m: &Bound<'_, PyModule>) -> PyResult<()> {
        m.add("__version__", super::version())
    }
}
