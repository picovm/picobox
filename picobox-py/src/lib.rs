//! Python conversions for the shared client, which starts servers, stops
//! those this process made, and speaks their protocol.

use picobox_client as client;
use picobox_client::{
    Check, Exec, ExecOptions, Failed, Packed, Request, Run, Source, Stdin, data_dir,
};
use pyo3::create_exception;
use pyo3::exceptions::{PyOSError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::collections::BTreeMap;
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

#[pyclass(frozen, get_all, module = "picobox", name = "Result")]
struct Output {
    exit_code: i32,
    index: u64,
    stdout: Py<PyBytes>,
    stderr: Py<PyBytes>,
    instructions: Option<u64>,
}

#[pymethods]
impl Output {
    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let preview = |data: &Py<PyBytes>| -> PyResult<String> {
            let bytes = data.bind(py).as_bytes();
            let prefix = PyBytes::new(py, &bytes[..bytes.len().min(60)]);
            let rest = if bytes.len() > 60 { "..." } else { "" };
            Ok(format!("{}{rest}", prefix.repr()?))
        };
        Ok(format!(
            "picobox.Result(exit_code={}, index={}, stdout={}, stderr={})",
            self.exit_code,
            self.index,
            preview(&self.stdout)?,
            preview(&self.stderr)?
        ))
    }
}

// Both Python classes expose the same Source operations. Only Env takes commands.
macro_rules! source {
    ($name:ident, $($extra:item),* $(,)?) => {
        #[pyclass(frozen, module="picobox")]
        struct $name(client::$name);

        // A stop can block. Release the GIL even on implicit cleanup.
        impl Drop for $name {
            fn drop(&mut self) {
                Python::try_attach(|py| py.detach(|| _ = self.0.stop_owned()));
            }
        }

        #[pymethods]
        impl $name {
            #[staticmethod]
            fn open(name: &str) -> PyResult<Self> {
                if name.is_empty() || name.contains('/') {
                    return Err(PyValueError::new_err("invalid environment name"));
                }
                client::$name::open(&data_dir(), name).map(Self).map_err(client_error)
            }

            #[getter]
            fn name(&self) -> &str {
                self.0.name()
            }

            fn __repr__(&self) -> String {
                format!("<picobox.{} {}>", stringify!($name), self.name())
            }

            fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
                slf
            }

            fn __exit__(
                &self,
                py: Python<'_>,
                _ty: &Bound<'_, PyAny>,
                _value: &Bound<'_, PyAny>,
                _tb: &Bound<'_, PyAny>,
            ) -> PyResult<()> {
                match self.stop(py) {
                    Err(e) if e.is_instance_of::<Ended>(py) => Ok(()),
                    result => result,
                }
            }

            fn branch(&self, py: Python<'_>) -> PyResult<Env> {
                py.detach(|| self.0.branch()).map(Env).map_err(client_error)
            }

            fn branches(&self, py: Python<'_>, n: u32) -> PyResult<Vec<Env>> {
                let made = py.detach(|| self.0.branches(n)).map_err(client_error)?;
                Ok(made.into_iter().map(Env).collect())
            }

            fn checkpoint(&self, py: Python<'_>, name: &str) -> PyResult<PathBuf> {
                py.detach(|| self.0.checkpoint(name)).map_err(client_error)
            }

            fn stop(&self, py: Python<'_>) -> PyResult<()> {
                py.detach(|| self.0.stop_owned()).map_err(client_error)
            }

            $($extra)*
        }
    };
}

source!(Snapshot,);
source!(
    Env,
    fn snapshot(&self, py: Python<'_>) -> PyResult<Snapshot> {
        let snapshot = py.detach(|| self.0.snapshot()).map_err(client_error)?;
        Ok(Snapshot(snapshot))
    },
    fn upload(&self, py: Python<'_>, local: PathBuf, path: &str) -> PyResult<u64> {
        py.detach(|| self.0.upload(Packed::of(&local)?, path).map_err(transferred))
    },
    fn download(&self, py: Python<'_>, path: &str, local: PathBuf) -> PyResult<()> {
        py.detach(|| self.0.download(path, &local).map_err(transferred))
    },
    fn write(&self, py: Python<'_>, path: &str, data: &[u8]) -> PyResult<u64> {
        py.detach(|| self.0.write(path, data).map_err(transferred))
    },
    fn read<'py>(&self, py: Python<'py>, path: &str) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = py.detach(|| self.0.read(path).map_err(transferred))?;
        Ok(PyBytes::new(py, &bytes))
    },
    #[pyo3(signature = (argv, *, cwd=None, env=None, stdin=None, timeout=None, user=None, stat=false))]
    #[expect(clippy::too_many_arguments, reason = "Python keyword arguments")]
    /// Run argv and collect both streams. A timeout stops the environment.
    fn exec(
        &self,
        py: Python<'_>,
        argv: Vec<String>,
        cwd: Option<String>,
        env: Option<BTreeMap<String, String>>,
        stdin: Option<&[u8]>,
        timeout: Option<f64>,
        user: Option<String>,
        stat: bool,
    ) -> PyResult<Output> {
        let variables =
            env.unwrap_or_default().into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        let command = Exec {
            argv,
            cwd: cwd.unwrap_or_default(),
            user: user.unwrap_or_default(),
            env: variables,
        };
        let env = &self.0;
        if timeout.is_some() && !env.is_ours() {
            return Err(PyValueError::new_err(
                "timeout requires an environment owned by this process",
            ));
        }
        let deadline = limit(timeout)?.and_then(|limit| Instant::now().checked_add(limit));
        let stdin = stdin.map(Stdin::Bytes);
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
            Ok(r) => Ok(Output {
                exit_code: r.code & 255,
                index: r.index,
                stdout: stdout.unbind(),
                stderr: stderr.unbind(),
                instructions: r.counts.and_then(|c| c.instructions.value()),
            }),
            Err(e) => {
                e.value(py).setattr("stdout", stdout)?;
                e.value(py).setattr("stderr", stderr)?;
                Err(e)
            }
        }
    }
);

fn start<S: Source + Send>(
    py: Python<'_>,
    pbox: PathBuf,
    request: Request,
    timeout: Option<f64>,
    open: fn(&std::path::Path, &str) -> io::Result<S>,
) -> PyResult<S> {
    let limit = limit(timeout)?;
    let error = |e: io::Error| match e.kind() {
        io::ErrorKind::TimedOut => Timeout::new_err(e.to_string()),
        _ => client_error(e),
    };
    interruptible(py, error, |check| request.start(&pbox, limit, Some(check), open))
}

#[pyfunction]
#[expect(clippy::too_many_arguments, reason = "Python keyword arguments")]
fn run(
    py: Python<'_>,
    pbox: PathBuf,
    image: String,
    args: Vec<String>,
    memory: Option<String>,
    publish: bool,
    journal: Option<String>,
    name: Option<String>,
    entrypoint: Option<String>,
    console: bool,
    timeout: Option<f64>,
) -> PyResult<Env> {
    let run = Run {
        image,
        args,
        memory,
        publish: Some(publish),
        journal,
        name,
        entrypoint,
        console,
        workdir: None,
    };
    start(py, pbox, Request::Run(run), timeout, client::Env::open).map(Env)
}

#[pyfunction]
fn branch(py: Python<'_>, pbox: PathBuf, path: String, at: Option<usize>) -> PyResult<Env> {
    start(py, pbox, Request::Branch { path, at }, None, client::Env::open).map(Env)
}

#[pyfunction]
fn snapshot(py: Python<'_>, pbox: PathBuf, path: String, at: Option<usize>) -> PyResult<Snapshot> {
    start(py, pbox, Request::Snapshot { path, at }, None, client::Snapshot::open).map(Snapshot)
}

#[pyfunction]
fn digest(py: Python<'_>, image: &str) -> PyResult<Option<String>> {
    py.detach(|| {
        picobox_runtime::image::resolve(&data_dir(), image)
            .map(|hex| hex.map(|value| format!("sha256:{value}")))
            .map_err(|e| Error::new_err(e.to_string()))
    })
}

#[pyfunction]
fn gc(py: Python<'_>, image: &str) -> PyResult<u64> {
    py.detach(|| {
        picobox_runtime::store::gc(&data_dir(), &[image])
            .map(|gone| gone.iter().map(|(_, size)| size).sum())
            .map_err(|e| Error::new_err(e.to_string()))
    })
}

#[pymodule]
mod _client {
    #[pymodule_export]
    use super::{Ended, Env, Error, Output, Snapshot, Timeout, branch, digest, gc, run, snapshot};

    #[pymodule_init]
    fn init(m: &pyo3::Bound<'_, pyo3::types::PyModule>) -> pyo3::PyResult<()> {
        use pyo3::prelude::*;
        let commit = picobox_runtime::COMMIT;
        let dirty = if commit.ends_with("-dirty") { ".dirty" } else { "" };
        m.add("__version__", format!("{}+g{}{dirty}", env!("CARGO_PKG_VERSION"), &commit[..7]))
    }
}
