//! Python conversions for the shared client, which starts servers, stops
//! those this process made, and speaks their protocol.

use picobox_client::{
    Check, Env, Exec, ExecOptions, Failed, Packed, Request, Snapshot, Source, data_dir,
};
use pyo3::create_exception;
use pyo3::exceptions::{PyOSError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

create_exception!(picobox, Error, PyRuntimeError, "A request failed.");
create_exception!(picobox, Ended, Error, "The environment or snapshot is gone.");
create_exception!(picobox, Timeout, Error, "A startup or command exceeded its deadline.");

fn client_error(e: io::Error) -> PyErr {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, NotFound, Other, UnexpectedEof};
    match e.kind() {
        NotFound | UnexpectedEof | BrokenPipe | ConnectionReset => Ended::new_err(e.to_string()),
        Other => Error::new_err(e.to_string()),
        _ => e.into(),
    }
}

fn transferred(e: Box<dyn std::error::Error>) -> PyErr {
    let e = match e.downcast::<io::Error>() {
        Ok(e) => return client_error(*e),
        Err(e) => e,
    };
    match e.downcast_ref::<Failed>() {
        Some(Failed { why, errno: Some(errno) }) => PyOSError::new_err((*errno, why.clone())),
        _ => Error::new_err(e.to_string()),
    }
}

enum Target {
    Live(Env),
    Frozen(Snapshot),
}

#[pyclass(frozen)]
struct Handle(Target);

impl Handle {
    fn source(&self) -> &dyn Source {
        match &self.0 {
            Target::Live(env) => env,
            Target::Frozen(snapshot) => snapshot,
        }
    }

    fn live(&self) -> PyResult<&Env> {
        match &self.0 {
            Target::Live(env) => Ok(env),
            Target::Frozen(_) => Err(Error::new_err("expected a live environment")),
        }
    }
}

/// Stops its server with the GIL let go, as a stop may take long; with no
/// interpreter left to ask, `Env`'s drop stops it.
impl Drop for Handle {
    fn drop(&mut self) {
        if self.source().is_ours() {
            Python::try_attach(|py| py.detach(|| _ = self.source().stop()));
        }
    }
}

/// `wait` run without the GIL, with a check for Python's signals; the
/// exception of a handler that raised one, else its error as `error` has it.
fn interruptible<T: Send>(
    py: Python<'_>,
    error: impl FnOnce(io::Error) -> PyErr + Send,
    wait: impl FnOnce(Check) -> io::Result<T> + Send,
) -> PyResult<T> {
    py.detach(|| {
        let mut raised = None;
        let mut check = || {
            Python::attach(|py| py.check_signals()).map_err(|e| {
                raised = Some(e);
                io::ErrorKind::Interrupted.into()
            })
        };
        let done = wait(&mut check);
        // A Ctrl-C may have ended what was waited for, not yet checked for.
        done.map_err(|e| {
            let signalled = || Python::attach(|py| py.check_signals()).err();
            raised.or_else(signalled).unwrap_or_else(|| error(e))
        })
    })
}

/// `timeout` seconds, if given.
fn limit(timeout: Option<f64>) -> PyResult<Option<Duration>> {
    let limit = timeout.map(Duration::try_from_secs_f64).transpose();
    limit.map_err(|e| PyValueError::new_err(format!("timeout: {e}")))
}

type Output<'py> = (i32, u64, Bound<'py, PyBytes>, Bound<'py, PyBytes>, Option<u64>);

#[pymethods]
impl Handle {
    #[new]
    fn open(name: &str, frozen: bool) -> PyResult<Self> {
        if name.is_empty() || name.contains('/') {
            return Err(PyValueError::new_err("invalid environment name"));
        }
        let data = data_dir();
        let target = if frozen {
            Snapshot::open(&data, name).map(Target::Frozen)
        } else {
            Env::open(&data, name).map(Target::Live)
        };
        target.map(Self).map_err(client_error)
    }

    /// What the JSON `request` asks of the program `pbox`.
    #[staticmethod]
    fn start(py: Python<'_>, pbox: PathBuf, request: &str, timeout: Option<f64>) -> PyResult<Self> {
        let limit = limit(timeout)?;
        let request: Request =
            serde_json::from_str(request).map_err(|e| Error::new_err(e.to_string()))?;
        let error = |e: io::Error| match e.kind() {
            io::ErrorKind::TimedOut => Timeout::new_err(e.to_string()),
            _ => client_error(e),
        };
        interruptible(py, error, |check| match request {
            Request::Snapshot { .. } => {
                request.start(&pbox, limit, Some(check), Snapshot::open).map(Target::Frozen)
            }
            _ => request.start(&pbox, limit, Some(check), Env::open).map(Target::Live),
        })
        .map(Self)
    }

    /// Whether this process made it, so stops it.
    #[getter]
    fn owned(&self) -> bool {
        self.source().is_ours()
    }

    #[getter]
    fn name(&self) -> &str {
        self.source().name()
    }

    fn branches(&self, py: Python<'_>, n: u32) -> PyResult<Vec<Self>> {
        let made = py.detach(|| self.source().branches(n)).map_err(client_error)?;
        Ok(made.into_iter().map(|env| Self(Target::Live(env))).collect())
    }

    fn checkpoint(&self, py: Python<'_>, name: &str) -> PyResult<PathBuf> {
        py.detach(|| self.source().checkpoint(name)).map_err(client_error)
    }

    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.source().stop()).map_err(client_error)
    }

    fn snapshot(&self, py: Python<'_>) -> PyResult<Self> {
        let env = self.live()?;
        let snapshot = py.detach(|| env.snapshot()).map_err(client_error)?;
        Ok(Self(Target::Frozen(snapshot)))
    }

    fn upload(&self, py: Python<'_>, local: PathBuf, path: &str) -> PyResult<u64> {
        let env = self.live()?;
        py.detach(|| env.upload(Packed::of(&local)?, path).map_err(transferred))
    }

    fn download(&self, py: Python<'_>, path: &str, local: PathBuf) -> PyResult<()> {
        let env = self.live()?;
        py.detach(|| env.download(path, &local).map_err(transferred))
    }

    fn write(&self, py: Python<'_>, path: &str, data: &[u8]) -> PyResult<u64> {
        let env = self.live()?;
        py.detach(|| env.write(path, data).map_err(transferred))
    }

    fn read<'py>(&self, py: Python<'py>, path: &str) -> PyResult<Bound<'py, PyBytes>> {
        let env = self.live()?;
        let bytes = py.detach(|| env.read(path).map_err(transferred))?;
        Ok(PyBytes::new(py, &bytes))
    }

    fn exec<'py>(
        &self,
        py: Python<'py>,
        command: (Vec<String>, String, String, Vec<String>),
        stdin: Option<&[u8]>,
        timeout: Option<f64>,
        stat: bool,
    ) -> PyResult<Output<'py>> {
        let env = self.live()?;
        let (argv, cwd, user, env_vars) = command;
        let command = Exec { argv, cwd, user, env: env_vars };
        let deadline = limit(timeout)?.and_then(|limit| Instant::now().checked_add(limit));
        let stdin =
            stdin.filter(|s| !s.is_empty()).map(|s| Box::new(io::Cursor::new(s.to_vec())) as _);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let error = |e: io::Error| {
            if e.kind() != io::ErrorKind::TimedOut {
                return client_error(e);
            }
            let (seconds, threads) = (timeout.unwrap(), env.threads());
            let _ = env.stop();
            Timeout::new_err(format!("Command timed out after {seconds} seconds{threads}"))
        };
        let ran = interruptible(py, error, |check| {
            let options =
                ExecOptions { terminal: false, stat, stdin, deadline, check: Some(check) };
            env.exec(&command, options, &mut out, &mut err)
        });
        let stdout = PyBytes::new(py, &out);
        let stderr = PyBytes::new(py, &err);
        match ran {
            Ok(r) => Ok((
                r.code & 255,
                r.index,
                stdout,
                stderr,
                r.counts.and_then(|c| c.instructions.value()),
            )),
            Err(e) => {
                e.value(py).setattr("stdout", stdout)?;
                e.value(py).setattr("stderr", stderr)?;
                Err(e)
            }
        }
    }
}

#[pymodule]
mod _client {
    #[pymodule_export]
    use super::{Ended, Error, Handle, Timeout};
}
