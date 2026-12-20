//! Python conversions for the shared client. Python owns server processes
//! and contexts, Rust owns the socket handles and their protocol.

use picobox_client::{Env, Exec, ExecOptions, Failed, Packed, Snapshot, Source, data_dir};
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
        let limit = timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_| PyValueError::new_err("invalid timeout"))?;
        let deadline = limit.and_then(|limit| Instant::now().checked_add(limit));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ran = py.detach(|| {
            let stdin =
                stdin.filter(|s| !s.is_empty()).map(|s| Box::new(io::Cursor::new(s.to_vec())) as _);
            let mut interrupted = None;
            let mut check = || {
                Python::attach(|py| py.check_signals()).map_err(|raised| {
                    interrupted = Some(raised);
                    io::ErrorKind::Interrupted.into()
                })
            };
            let options =
                ExecOptions { terminal: false, stat, stdin, deadline, check: Some(&mut check) };
            let ran = env.exec(&command, options, &mut out, &mut err);
            if let Some(raised) = interrupted {
                return Err(raised);
            }
            ran.map_err(|e| match e.kind() {
                io::ErrorKind::TimedOut => Timeout::new_err("command timed out"),
                _ => client_error(e),
            })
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
