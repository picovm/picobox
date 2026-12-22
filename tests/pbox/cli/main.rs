//! `pbox` as a command: a module a topic, and here what several share.

use picobox::Source;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Output, Stdio};
use tests_common::reference;

mod binary;
mod exec;
mod images;
mod network;
mod observe;
mod replay;
mod run;
mod snapshot;
mod stop;

/// A child the test owns, killed and waited on when dropped, so a test
/// that fails leaves none running.
struct Owned(Option<Child>);

impl Owned {
    fn new(child: Child) -> Self {
        Owned(Some(child))
    }

    fn wait_with_output(mut self) -> io::Result<Output> {
        self.0.take().unwrap().wait_with_output()
    }
}

impl std::ops::Deref for Owned {
    type Target = Child;
    fn deref(&self) -> &Child {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Owned {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // None once waited on; the kill of one that ended fails, ignored.
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The built `pbox`, and `pbox-oci` beside it, as a command's arguments.
fn pbox_exe() -> &'static str {
    tests_common::pbox().to_str().unwrap()
}
fn pbox_oci() -> String {
    tests_common::pbox().with_file_name("pbox-oci").to_str().unwrap().into()
}

/// `pbox`, run from the repository.
fn pbox_command() -> Command {
    let mut c = tests_common::command(pbox_exe());
    c.current_dir(tests_common::root());
    c
}

fn pbox(args: &[&str]) -> String {
    String::from_utf8(pbox_command().args(args).output().unwrap().stdout).unwrap()
}

/// An environment or snapshot a test started (its name), stopped when
/// dropped, on a panic too. Bounded: a panic can leave one wedged (a full
/// journal FIFO), whose stop would wait.
struct Stopping(String);

impl Stopping {
    /// The one `pbox <args>` starts (`create`, `branch`, `snapshot`).
    fn start(args: &[&str]) -> Stopping {
        let out = pbox_command().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        Stopping(String::from_utf8(out.stdout).unwrap().trim().to_owned())
    }

    fn run(args: &[&str]) -> Stopping {
        Self::start(&[&["create"], args].concat())
    }
}

/// `pbox exec id args`, ended after `seconds` if it hangs.
fn exec_within(seconds: u32, id: &str, args: &[&str]) -> Output {
    let mut timeout = tests_common::command("timeout");
    timeout.args([&seconds.to_string(), pbox_exe(), "exec", id]).args(args);
    timeout.output().unwrap()
}

impl std::ops::Deref for Stopping {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl Drop for Stopping {
    fn drop(&mut self) {
        let stop = ["10", pbox_exe(), "stop", &self.0];
        let _ = tests_common::command("timeout").args(stop).output();
    }
}

/// The data directory's `run/`, where the records and API sockets are.
fn run_dir() -> std::path::PathBuf {
    tests_common::data().join("run")
}

/// The record of environment or snapshot `name` (read, not listed: a
/// list sweeps).
fn record(name: &str) -> serde_json::Value {
    let file = run_dir().join(format!("{name}.json"));
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

/// `path`, a journal to record, with what an earlier run of the tests
/// left there removed: pbox records onto no journal that exists.
fn fresh(path: &str) -> &str {
    let _ = std::fs::remove_file(path);
    path
}

/// A busybox environment recording to a `fresh` journal named after
/// `tag` in the tests' directory, and that journal's path.
fn recorded(tag: &str) -> (Stopping, String) {
    let dir = format!("{}/recorded-{tag}-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    std::fs::create_dir_all(&dir).unwrap();
    let journal = format!("{dir}/task.pbox");
    let env = Stopping::run(&["--journal", fresh(&journal), &reference("busybox")]);
    (env, journal)
}

/// `bytes` as a stdin all there before the run reads it (a file), so no
/// read finds it not there yet (`journals.md`).
fn ready_stdin(bytes: &[u8]) -> Stdio {
    let thread = std::thread::current().id();
    let path = format!("{}/stdin-{}-{thread:?}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    std::fs::write(&path, bytes).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    Stdio::from(file)
}

fn branch_path(journal: &str, name: &str) -> String {
    let path = std::path::Path::new(journal).with_file_name(format!("{name}.journal"));
    path.into_os_string().into_string().unwrap()
}

fn branches_of(journal: &str) -> Vec<std::ffi::OsString> {
    let path = std::path::Path::new(journal);
    let files = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name());
    let mut branches: Vec<_> =
        files.filter(|f| f.to_str().unwrap().ends_with(".journal")).collect();
    branches.sort();
    branches
}

/// The responses after a journal file's header: each one's result and
/// data.
fn events(file: &[u8]) -> Vec<(i64, Vec<u8>)> {
    let header = u32::from_le_bytes(file[..4].try_into().unwrap()) as usize;
    events_of(&file[4 + header..])
}

/// `events` of a journal's body; a POLL timeout counts as 0.
fn events_of(events: &[u8]) -> Vec<(i64, Vec<u8>)> {
    let result_and_data = |event: picobox_runtime::journal::Event<&[u8]>| match event {
        picobox_runtime::journal::Event::Response(head, data) => (head.result, data.to_vec()),
        picobox_runtime::journal::Event::Timeout(_) => (0, Vec::new()),
    };
    picobox_runtime::journal::events(events).map(result_and_data).collect()
}

/// The checkpoint at `file`, read as far as its index.
fn checkpoint(file: &str) -> picobox_runtime::checkpoint::Checkpoint {
    let file = std::fs::File::open(file).unwrap();
    picobox_runtime::checkpoint::Checkpoint::open(file).unwrap()
}

fn busybox(name: Option<&str>) -> picobox::Env {
    tests_common::start(picobox::EnvConfig {
        image: reference("busybox"),
        name: name.map(str::to_owned),
        ..Default::default()
    })
}

/// Held by the tests whose `pbox ps` sweeps run/.
fn sweeps_alone() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
