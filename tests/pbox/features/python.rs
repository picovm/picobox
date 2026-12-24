//! The Python binding against live environments: each call, with
//! the cases that matter to a client (stdin, escaped arguments, a
//! directory, a user, both streams, a non-zero exit, 1.5 MB of output, E2BIG,
//! indexes rising, a replay at an index, a counted exec), and an environment's end
//! with the Python process that started it.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tests_common::{pids_with, reference};

/// A command printing what looks like an end with a code (pid 1's command
/// line and 0), then exiting 4: its code is still 4 (out of band).
const FORGED: &str = r#"echo "$(tr '\0' ' ' </proc/1/cmdline)0"; exit 4"#;

/// What the scripts that look at a server from outside the module start
/// with, as the module has no `ps`: `record`, the record
/// `pbox create` wrote (`pid`, `addr`); `up`, the environments and snapshots
/// whose API sockets are there; `pbox_stop`, `pbox stop` of one.
const RECORDS: &str = r#"
import json, os, subprocess, picobox
RUN = os.path.join(os.environ["XDG_DATA_HOME"], "picobox", "run")
def record(name):
    with open(os.path.join(RUN, name + ".json")) as f:
        return json.load(f)
def up():
    return {f.rsplit(".", 1)[0] for f in os.listdir(RUN) if f.endswith(".sock")}
def pbox_stop(name):
    pbox = os.path.join(os.path.dirname(picobox.__file__), "pbox")
    subprocess.run([pbox, "stop", name], check=True, capture_output=True)
"#;

#[test]
fn run_to_completion() {
    let script = r#"
import sys, picobox
image = sys.argv[1]
r = picobox.run(image, ["sh", "-c", "cat; echo err >&2; exit 7"], stdin=b"in\x00put")
assert isinstance(r, picobox.Result)
assert (r.exit_code, r.stdout, r.stderr, r.index) == (7, b"in\x00put", b"err\n", None), r
assert picobox.run(image).exit_code == 0
try:
    picobox.run(image, ["sh", "-c", "echo ready; while :; do :; done"], timeout=0.5)
    raise AssertionError("spin returned")
except picobox.Timeout as e:
    assert e.stdout == b"ready\n" and e.stderr == b"", e
assert not open("/proc/thread-self/children").read().strip()
"#;
    let ran = python().args(["-c", script, &reference("busybox")]).output().unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
}

#[test]
fn each_call_on_a_live_environment() {
    let script = r#"
import os, sys, picobox
image, dir, forged, counter = sys.argv[1:]
journal = os.path.join(dir, "journal")
env = picobox.create(image, journal=journal)
assert picobox.__version__
assert record(env.name)["digest"] == image.split("@")[1]
open(os.path.join(dir, "uploaded"), "wb").close()
at = []
def ran(argv, **kw):
    r = env.exec(argv, **kw)
    at.append(r.index)
    return r
r = ran(["cat"], stdin=b"in\nput")
assert (r.stdout, r.stderr, r.exit_code) == (b"in\nput", b"", 0), r
assert r.instructions is None, r.instructions
for kw in [{}, {"timeout": 10}]:
    r = env.exec(["true"], stat=True, **kw)
    assert (r.instructions is None) == (counter == "none"), r.instructions
ran(["touch", "/made"])
assert ran(["pwd"], cwd="/bin").stdout == b"/bin\n"
r = ran(["printf", "[%s]", "a\\b", "c\nd", ""])
assert r.stdout == b"[a\\b][c\nd][]", r.stdout
r = ran(["sh", "-c", "echo 1; echo 2 >&2; echo 3; echo 4 >&2; exit 3"])
assert (r.stdout, r.stderr, r.exit_code) == (b"1\n3\n", b"2\n4\n", 3)
r = ran(["sh", "-c", "head -c 1500000 /dev/zero | tr '\\0' a; echo done >&2"])
assert (r.stdout, r.stderr) == (b"a" * 1500000, b"done\n")
assert ran(["sh", "-c", 'echo "$A $B"'], env={"A": "1", "B": "two"}).stdout == b"1 two\n"
r = ran(["sh", "-c", "id -u; id -g; echo $HOME"], user="1000:1000")
assert r.stdout == b"1000\n1000\n/\n", r
assert ran(["id", "-u"], user="1000", stdin=None).stdout == b"1000\n"
r = ran(["sh", "-c", "echo out; echo err >&2; exit 2"])
assert repr(r) == f"picobox.Result(exit_code=2, index={r.index}, stdout=b'out\\n', stderr=b'err\\n')", repr(r)
long = env.exec(["printf", "x" * 61])
assert "stdout=b'" + "x" * 60 + "'..." in repr(long), repr(long)
assert repr(env) == f"<picobox.Env {env.name}>", repr(env)
try:
    env.exec(["pwd"], "/bin")
    raise AssertionError("cwd taken by position")
except TypeError:
    pass
# The guest's execve refuses an argument of 128 KiB (E2BIG): exit code 126.
assert env.exec(["echo", "x" * (128 << 10)]).exit_code == 126
at.append(env.write("/written", b"w"))
at.append(env.upload(os.path.join(dir, "uploaded"), "/uploaded"))
assert at == sorted(set(at)), at

copy = env.branch()
assert copy.exec(["test", "-f", "/made"]).exit_code == 0
copy.stop()
copies = env.branches(2)
assert [c.exec(["test", "-f", "/made"]).exit_code for c in copies] == [0, 0]
for c in copies:
    c.stop()
snapshot = env.snapshot()
with snapshot.branch() as copy:
    assert copy.exec(["test", "-f", "/made"]).exit_code == 0
assert repr(snapshot) == f"<picobox.Snapshot {snapshot.name}>", repr(snapshot)
env.exec(["rm", "/made"])
started = snapshot.branches(2)
assert [s.exec(["test", "-f", "/made"]).exit_code for s in started] == [0, 0]
for s in started:
    s.stop()
snapshot.stop()
checkpoint = env.save("kept")
assert str(checkpoint) == journal + ".checkpoints/kept", checkpoint
try:
    env.save("kept")
    raise AssertionError("a checkpoint written over")
except picobox.Error as e:
    assert "exists" in str(e) and not isinstance(e, picobox.Ended), e
with picobox.branch(checkpoint) as direct:
    assert direct.exec(["test", "-f", "/made"]).exit_code == 1
    direct.exec(["touch", "/made"])
assert direct.name not in up()
restored = picobox.load(checkpoint)
with restored.branch() as branched:
    assert record(branched.name)["digest"] == record(env.name)["digest"]
    assert branched.exec(["test", "-f", "/made"]).exit_code == 1
again = restored.save("again")
restored.stop()
restored = picobox.load(again)
with restored.branch() as branched:
    assert branched.exec(["test", "-f", "/made"]).exit_code == 1
restored.stop()
r = env.exec(["sh", "-c", forged])
assert (r.stdout, r.exit_code) == (b"/pbox-init 0\n", 4), r
env.stop()

# Back to the end of `cat` (before /made) and of `touch`; to before and
# after the upload `write`'s index ends.
for index, made in [(at[0], 1), (at[1], 0)]:
    with picobox.branch(journal, at=index) as direct:
        assert direct.exec(["test", "-f", "/made"]).exit_code == made, index
    with picobox.load(journal, at=index) as snapshot, snapshot.branch() as back:
        assert back.exec(["test", "-f", "/made"]).exit_code == made, index
    assert snapshot.name not in up()
for index, uploaded in [(at[-2], 1), (at[-1], 0)]:
    with picobox.load(journal, at=index) as back:
        with back.branch() as copy:
            assert copy.exec(["test", "-f", "/written"]).exit_code == 0
            assert copy.exec(["test", "-f", "/uploaded"]).exit_code == uploaded, index
        back.stop()  # Context exit after an explicit stop.

with picobox.create(image) as env:
    try:
        env.exec(["sh", "-c", "echo out; echo err >&2; while :; do :; done"],
                 stdin=b"x" * (4 << 20), timeout=1)
        raise AssertionError("no timeout")
    except picobox.Timeout as e:
        assert (e.stdout, e.stderr) == (b"out\n", b"err\n"), (e.stdout, e.stderr)
    try:
        env.exec(["true"])
        raise AssertionError("ran after its timeout")
    except picobox.Ended as e:
        assert "no such environment" in str(e), e

# Each stop path releases the name before Python drops the handle.
with picobox.create(image, name=env.name) as old:
    del env
    assert old.exec(["true"]).exit_code == 0
new = picobox.create(image, name=old.name)
assert new.exec(["true"]).exit_code == 0
try:
    old.write("/stale", b"x")
    raise AssertionError("write through a stopped handle")
except picobox.Ended:
    pass
del old
new.stop()
with picobox.create(image, name=new.name) as replacement:
    del new
    assert replacement.exec(["true"]).exit_code == 0

# A handle never reaches a later environment of its name, however its own
# ended: stopped, or killed with its files left for the next start's sweep.
import signal
for kill in [False, True]:
    old = picobox.create(image)
    if kill:
        os.kill(record(old.name)["pid"], signal.SIGKILL)
        os.waitid(os.P_PID, record(old.name)["pid"], os.WEXITED | os.WNOWAIT)
    else:
        old.stop()
    with picobox.create(image, name=old.name) as new:
        for ask in [lambda: old.exec(["true"]),
                    old.branch, old.snapshot, lambda: old.write("/stale", b"x"), old.stop]:
            try:
                ask()
                raise AssertionError("a handle reached another environment")
            except picobox.Ended as e:
                assert "no such environment" in str(e), e
        del old, ask
        assert new.exec(["true"]).exit_code == 0

# Two threads leave one handle's block at once: the one whose stop comes
# second finds it gone, as a later one does.
import threading
with picobox.create(image) as source:
    for env in source.branches(8) + [picobox.create(image) for _ in range(4)]:
        raised = []
        def leave():
            both.wait()
            try:
                env.__exit__(None, None, None)
            except picobox.Error as e:
                raised.append(e)
        both = threading.Barrier(2)
        leaving = [threading.Thread(target=leave) for _ in range(2)]
        for thread in leaving:
            thread.start()
        for thread in leaving:
            thread.join()
        assert not raised, raised
    del env
    # Out of fds for its copies' handles, a branch leaves no copy running.
    import resource
    before, limits = up(), resource.getrlimit(resource.RLIMIT_NOFILE)
    most = max(map(int, os.listdir("/proc/self/fd"))) + 5
    resource.setrlimit(resource.RLIMIT_NOFILE, (most, limits[1]))
    try:
        source.branches(8)
        raise AssertionError("8 handles in fewer fds")
    except picobox.Error as e:
        assert "Too many open files" in str(e), e
    finally:
        resource.setrlimit(resource.RLIMIT_NOFILE, limits)
    assert up() == before, up() - before

# memory: bytes, or a size as `pbox run -m` takes it.
for memory in [256 << 20, "256m"]:
    with picobox.create(image, memory=memory) as env:
        assert env.exec(["true"]).exit_code == 0
try:
    picobox.create(image, memory="32m")
    raise AssertionError("ran below minimum RAM")
except picobox.Error as e:
    assert "64 MiB or more" in str(e), e
# publish: a free address by default, in the record; False for none (`--no-publish`).
with picobox.create(image) as free, picobox.create(image, publish=False) as none:
    listed = {n: record(n) for n in [free.name, none.name]}
    assert listed[free.name]["addr"].startswith("127."), listed[free.name]
    assert listed[none.name]["addr"] is None, listed[none.name]
try:
    picobox.create(image, memory="lots")
    raise AssertionError("ran with memory='lots'")
except picobox.Error as e:
    assert "not a size" in str(e), e

# An open handle and all its copies stay in their original store.
with picobox.create(image) as vm:
    home = os.environ["XDG_DATA_HOME"]
    os.environ["XDG_DATA_HOME"] = dir
    try:
        vm.write("/store", b"original")
        with vm.branch() as copy:
            assert copy.read("/store") == b"original"
            assert copy.exec(["true"]).exit_code == 0
    finally:
        os.environ["XDG_DATA_HOME"] = home

# stdin must progress while stdout fills, and end early when ignored.
with picobox.create(image) as vm:
    large = bytes(range(256)) * 4096
    assert vm.exec(["cat"], stdin=large, timeout=5).stdout == large
    assert vm.exec(["true"], stdin=large, timeout=5).exit_code == 0

# Started by a thread that ends (asyncio's pool's do): it runs on, as
# its starter, this process, does.
import threading
started = []
starter = threading.Thread(target=lambda: started.append(picobox.create(image)))
starter.start()
starter.join()
with started[0] as env:
    assert env.exec(["true"]).exit_code == 0

# Copies outlive what they were copied from: the step back (branch the
# snapshot, stop the old environment).
env = picobox.create(image)
copy, snapshot = env.branch(), env.snapshot()
env.stop()
assert copy.exec(["true"]).exit_code == 0
back = snapshot.branch()
snapshot.stop()
assert back.exec(["true"]).exit_code == 0
copy.stop()
back.stop()
print("ok")
"#;
    let dir = scratch("calls");
    let mut python = python();
    let script = [RECORDS, script].concat();
    python.args(["-c", &script]).arg(reference("busybox")).arg(&dir).arg(FORGED);
    // Where this process can open the counter, a counted exec's server can.
    let counter = picobox_runtime::counts::timed_counter();
    python.arg(if counter.is_ok() { "counter" } else { "none" });
    let ran = python.output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// Socket calls must still work when the launcher is unavailable.
#[test]
fn live_operations_use_the_shared_client() {
    let script = r#"
import os, subprocess, sys, picobox
image, root = sys.argv[1:]
local = os.path.join(root, "file")
with picobox.create(image, journal=os.path.join(root, "journal")) as vm:
    def unexpected(*args, **kwargs):
        raise AssertionError("spawned a helper for a live request")
    subprocess.Popen = unexpected
    vm.write("/a", b"hello")
    vm.download("/a", local)
    vm.upload(local, "/b")
    with vm.snapshot() as state, state.branch() as child:
        assert child.read("/b") == b"hello"
        assert child.exec(["cat", "/a"]).stdout == b"hello"
        assert os.path.isfile(child.save("test"))
    try:
        vm.exec(["true"], timeout=0)
        raise AssertionError("an expired command ran")
    except picobox.Timeout as e:
        assert e.stdout == e.stderr == b""
"#;
    let dir = scratch("socket");
    let ran = python().args(["-c", script, &reference("busybox")]).arg(&dir).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
}

/// Idle servers and those waiting for command input wake when their
/// owner dies, even if the command client is a different process.
#[test]
fn an_environment_ends_with_its_starter() {
    let script = r#"
import os, sys, time, picobox
threads = len(os.listdir("/proc/self/task"))
journal = os.path.join(sys.argv[3], "journal")
env = picobox.create(sys.argv[1], journal=journal)
names = [env.name]
if sys.argv[2] == "copies":
    copies = [env.branch(), env.snapshot()]
    env.stop()
    names = [copy.name for copy in copies]
if sys.argv[2] == "restored":
    index = env.exec(["true"]).index
    checkpoint = env.save("kept")
    env.stop()
    restored, replayed = picobox.load(checkpoint), picobox.load(journal, at=index)
    copies = [restored, restored.branch(), replayed, replayed.branch()]
    copies.extend([picobox.branch(checkpoint), picobox.branch(journal, at=index)])
    names = [copy.name for copy in copies]
assert len(os.listdir("/proc/self/task")) == threads
print(os.getpid(), *names, flush=True)
time.sleep(600)
"#;
    for copies in ["none", "busy", "copies", "restored"] {
        let dir = scratch(&format!("starter-{copies}"));
        let mut python = python();
        python.args(["-c", script, &reference("busybox"), copies]).arg(&dir);
        python.stdout(Stdio::piped());
        let mut starter = python.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(starter.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let [pid, names @ ..] = &line.split_whitespace().collect::<Vec<_>>()[..] else {
            panic!("{line}")
        };
        let expected = match copies {
            "copies" => 2,
            "restored" => 6,
            _ => 1,
        };
        assert_eq!(names.len(), expected, "{line}");
        let started = Killing(pids_with(&["--launch", *pid]));
        assert_eq!(started.0.len(), names.len(), "{:?}", started.0);
        // Keep stdin open in a separate client so its hangup cannot end the command.
        let client = matches!(copies, "busy" | "copies").then(|| {
            let mut exec = tests_common::command(tests_common::pbox());
            exec.args(["exec", "-i", names[0], "sh", "-c", "echo ready; cat"]);
            exec.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            let mut client = exec.spawn().unwrap();
            let mut ready = String::new();
            BufReader::new(client.stdout.take().unwrap()).read_line(&mut ready).unwrap();
            assert_eq!(ready, "ready\n");
            client
        });
        starter.kill().unwrap(); // SIGKILL
        starter.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(left) = started.0.iter().find(|&&server| is_running(server)) {
            assert!(Instant::now() < deadline, "{left} left running");
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(mut client) = client {
            client.wait().unwrap();
        }
        let run = tests_common::data().join("run");
        for name in names {
            let mut exec = tests_common::command(tests_common::pbox());
            let said = exec.args(["exec", name, "true"]).output().unwrap();
            let why = String::from_utf8_lossy(&said.stderr);
            assert!(why.contains("no such environment"), "{name}: {why}");
            for kind in ["sock", "json"] {
                assert!(!run.join(format!("{name}.{kind}")).exists(), "{name}.{kind} is left");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

/// A handle that made its environment or snapshot stops it once dropped
/// (a harness's exception drops what it held).
#[test]
fn a_dropped_handle_stops_what_it_made() {
    let script = r#"
import gc, os, sys, picobox
image, dir = sys.argv[1:]
journal = os.path.join(dir, "journal")
env = picobox.create(image, journal=journal)
at = env.exec(["true"]).index
made = [env, env.branch(), *env.branches(2), env.snapshot(), picobox.load(journal, at=at)]
made.append(made[-1].branch())
gone = [m.name for m in made]
del env, made
gc.collect()
assert not up() & set(gone), up() & set(gone)
print("ok")
"#;
    let dir = scratch("dropped");
    let script = [RECORDS, script].concat();
    let ran = python().args(["-c", &script, &reference("busybox")]).arg(&dir).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// A process forked from the one that made an environment or snapshot
/// (`os.fork`, a worker pool's) leaves them to it: its `with`, `stop`,
/// and drop of its copies stop nothing.
#[test]
fn a_forked_child_leaves_its_parent_s_environments() {
    let script = r#"
import os, sys, picobox
env = picobox.create(sys.argv[1])
snapshot = env.snapshot()
child = os.fork()
if child == 0:
    try:
        env.exec(["true"], timeout=5)
    except ValueError as e:
        assert "timeout" in str(e)
    else:
        os._exit(1)
    assert env.exec(["true"]).exit_code == 0
    with env, snapshot:
        pass
    env.stop()
    snapshot.stop()
    del env, snapshot
    os._exit(0)
assert os.waitpid(child, 0)[1] == 0
assert env.exec(["true"]).exit_code == 0
with snapshot.branch() as branched:
    assert branched.exec(["true"]).exit_code == 0
env.stop()
snapshot.stop()
print("ok")
"#;
    let ran = python().args(["-c", script, &reference("busybox")]).output().unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// A process forked from one that has started an environment starts its own.
#[test]
fn a_forked_child_starts_an_environment() {
    let script = r#"
import os, sys, picobox
env = picobox.create(sys.argv[1])
child = os.fork()
if child == 0:
    with picobox.create(sys.argv[1], timeout=60) as own:
        assert own.exec(["true"]).exit_code == 0
    os._exit(0)
assert os.waitpid(child, 0)[1] == 0
assert env.exec(["true"]).exit_code == 0
print("ok")
"#;
    let ran = python().args(["-c", script, &reference("busybox")]).output().unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// Python's main thread returning leaves an environment to the threads
/// still using it. The server follows the process through its pidfd.
#[test]
fn an_environment_outlives_the_main_thread() {
    let script = r#"
import sys, threading, time, picobox
env = picobox.create(sys.argv[1])
def work():
    threading.main_thread().join()
    time.sleep(0.2)
    print(env.exec(["echo", "ok"]).stdout.decode(), end="", flush=True)
threading.Thread(target=work).start()
"#;
    let ran = python().args(["-c", script, &reference("busybox")]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok", "{ran:?}");
}

/// A signal handler's exception, whenever it comes in a start, a branch or
/// a snapshot, leaves no server of it running: none has a handle.
#[test]
fn an_interrupted_start_leaves_no_server() {
    let script = r#"
import os, signal, sys, threading, time, picobox
image, dir = sys.argv[1:]
journal = os.path.join(dir, "journal")
env = picobox.create(image, journal=journal)
at = env.exec(["true"]).index
checkpoint = env.save("kept")
# A replay past the loop runs it, far longer than a start waits between
# its checks for signals.
env.exec(["sh", "-c", "i=0; while [ $i -lt 400000 ]; do i=$((i+1)); done"])
slow = env.exec(["true"]).index
def servers():
    owner, found = b"--launch\0%d\0" % os.getpid(), 0
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                found += owner in f.read()
        except (FileNotFoundError, ProcessLookupError):
            pass
    return found
def only_env_is_left(what):
    deadline = time.monotonic() + 10
    while (left := servers()) > 1:
        assert time.monotonic() < deadline, f"{what}: {left - 1} left"
        time.sleep(0.01)
class Stop(Exception): pass
def stop(*_): raise Stop
signal.signal(signal.SIGALRM, stop)
starts = {
    "create": lambda: picobox.create(image),
    "branch": env.branch,
    "branches": lambda: env.branches(3),
    "snapshot": env.snapshot,
    "restore": lambda: picobox.load(checkpoint),
    "replay": lambda: picobox.load(journal, at=at),
}
for what, start in starts.items():
    interrupted = 0
    for i in range(20):
        made = None
        try:
            signal.setitimer(signal.ITIMER_REAL, 0.0001 * (i + 1))
            made = start()
            signal.setitimer(signal.ITIMER_REAL, 0)
        except Stop:
            interrupted += 1
    made = None
    assert interrupted, what
    only_env_is_left(what)
signal.setitimer(signal.ITIMER_REAL, 0.05)
try:
    picobox.branch(journal, at=slow)
    raise AssertionError("the replay took under 100 ms")
except Stop:
    assert servers() == 1, "the interrupted replay is still running"
    assert os.waitpid(-1, os.WNOHANG) == (0, 0), "an unreaped child"
# A start waits for a FIFO's reader. Ctrl-C reaches the pbox too.
fifo = os.path.join(dir, "fifo")
os.mkfifo(fifo)
try:
    picobox.create(image, journal=fifo, timeout=0.2)
    raise AssertionError("no timeout")
except picobox.Timeout:
    only_env_is_left("a start past its timeout")
signal.setitimer(signal.ITIMER_REAL, 0.05)
try:
    picobox.create(image, journal=fifo)
except Stop:
    only_env_is_left("an interrupted run")
os.setpgid(0, 0)
threading.Timer(0.05, os.killpg, (0, signal.SIGINT)).start()
try:
    picobox.create(image, journal=fifo)
except KeyboardInterrupt:
    only_env_is_left("a run interrupted from the terminal")
assert env.exec(["true"]).exit_code == 0
print("ok")
"#;
    let dir = scratch("interrupted");
    let ran = python().args(["-c", script, &reference("busybox")]).arg(&dir).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// A process that has its children reaped by the kernel starts and stops
/// servers; a start with no pbox to run is an `Error`, not `Ended`.
#[test]
fn a_start_needs_no_child_to_reap() {
    let script = r#"
import os, signal, sys, time, picobox
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
image, dir = sys.argv[1:]
try:
    picobox.run(image, ["false"])
    raise AssertionError("exit status unavailable")
except picobox.Error as e:
    assert "SIGCHLD" in str(e), e
with picobox.create(image, journal=os.path.join(dir, "journal")) as env:
    checkpoint = env.save("kept")
with picobox.branch(checkpoint) as env:
    assert env.exec(["true"]).exit_code == 0
try:
    picobox.create("not an image")
    raise AssertionError("started")
except picobox.Error as e:
    assert "not an image" in str(e), e
# A diagnostic larger than the stderr pipe must reach the caller.
try:
    picobox.create(image, name="/" + "x" * 1_000_000, timeout=3)
    raise AssertionError("started")
except picobox.Error as e:
    assert type(e) is picobox.Error and "x" * 1_000_000 in str(e), type(e)
# A pull can print progress before stalling.
launcher = os.path.join(dir, "pbox")
with open(launcher, "w") as f:
    f.write('#!/bin/sh\nread request\necho pulling >&2\nexec sleep 2\n')
os.chmod(launcher, 0o700)
picobox._pbox = lambda: launcher
started = time.monotonic()
try:
    picobox.create(image, timeout=0.2)
    raise AssertionError("started")
except picobox.Timeout:
    assert time.monotonic() - started < 1.5
# Interrupt after the first progress line, while stderr is still open.
with open(launcher, "w") as f:
    f.write('#!/bin/sh\nread request\necho pulling >&2\nsleep 0.1\nkill -INT "$PPID"\nexec sleep 2\n')
started = time.monotonic()
try:
    picobox.create(image)
    raise AssertionError("started")
except KeyboardInterrupt:
    assert time.monotonic() - started < 1.5
picobox._pbox = lambda: "/nowhere/pbox"
try:
    picobox.create(image)
    raise AssertionError("started")
except picobox.Error as e:
    assert type(e) is picobox.Error and "No such file" in str(e), repr(e)
print("ok")
"#;
    let dir = scratch("unreaped");
    let ran = python().args(["-c", script, &reference("busybox")]).arg(&dir).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// Ctrl-C (SIGINT, here from a timer) during an `exec` raises
/// KeyboardInterrupt at once, with a timeout or none, and the hang-up
/// kills the command, the environment left running; a timeout still
/// ends a command that never stops writing.
#[test]
fn a_signal_ends_a_command() {
    let script = r#"
import os, signal, sys, threading, time, picobox
with picobox.create(sys.argv[1]) as env:
    for kw in [{}, {"timeout": 60, "stdin": b"x" * (4 << 20)}]:
        threading.Timer(0.5, os.kill, (os.getpid(), signal.SIGINT)).start()
        start = time.monotonic()
        try:
            env.exec(["sleep", "60"], **kw)
            raise AssertionError("not interrupted")
        except KeyboardInterrupt:
            pass
        assert time.monotonic() - start < 10, time.monotonic() - start
        deadline = time.monotonic() + 10
        while env.exec(["pidof", "sleep"]).exit_code == 0:
            assert time.monotonic() < deadline, "sleep left running"
            time.sleep(0.05)
    try:
        env.exec(["yes"], timeout=0.5)
        raise AssertionError("no timeout")
    except picobox.Timeout as e:
        assert e.stdout.startswith(b"y\n"), e.stdout[:10]
print("ok")
"#;
    let ran = python().args(["-c", script, &reference("busybox")]).output().unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// Idle init needs no shell and ignores the image command. Only run
/// interprets ENTRYPOINT and CMD.
#[test]
fn no_command_runs_nothing() {
    let script = r#"
import os, subprocess, sys, picobox
image, dir = sys.argv[1:]
made = f"localhost/py-idle-{os.getpid()}"
context = os.path.join(dir, "context")
os.mkdir(context)
with open(os.path.join(context, "Dockerfile"), "w") as dockerfile:
    dockerfile.write(f"FROM {image} AS bb\nFROM scratch\nCOPY --from=bb /bin/busybox /busybox\n")
pbox = os.path.join(os.path.dirname(picobox.__file__), "pbox")
subprocess.run([pbox, "build", "-t", made, context], check=True, stdout=subprocess.DEVNULL)
with picobox.create(made) as env:
    assert env.exec(["/busybox", "echo", "ok"]).stdout == b"ok\n"
with open(os.path.join(context, "Dockerfile"), "w") as dockerfile:
    dockerfile.write(f'FROM {image}\nENTRYPOINT ["/bin/echo", "default"]\n')
subprocess.run([pbox, "build", "-t", made, context], check=True, stdout=subprocess.DEVNULL)
assert picobox.run(made).stdout == b"default\n"
assert picobox.run(made, ["foreground"]).stdout == b"default foreground\n"
with picobox.create(made) as env:
    # A background command, even one that had already exited, would take pid 2.
    assert env.exec(["sh", "-c", "echo $$"]).stdout == b"2\n"
print("ok")
"#;
    let dir = scratch("idle");
    let busybox = reference("busybox");
    let store = store_of("idle", &busybox);
    let mut python = python();
    python
        .env("XDG_DATA_HOME", store.parent().unwrap())
        .args(["-c", script])
        .arg(&busybox)
        .arg(&dir);
    let ran = python.output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(store.parent().unwrap());
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// Files in and out with init's own binary, in an environment with no sh,
/// cat or tar: a tree uploaded (modes, mtimes, symlinks, root-owned as
/// docker cp makes them, a fifo skipped and named in the error), a file
/// uploaded, and the tree downloaded whole; bytes written and read back
/// (`write`, `read`, a symlink followed, /proc's whole); an errno in the
/// guest or on the host raises as its OSError, the rest `picobox.Error`.
#[test]
fn files_in_and_out_without_the_image_s_tools() {
    let script = r#"
import os, sys, picobox
image, dir = sys.argv[1:]
src = os.path.join(dir, "src")
os.makedirs(os.path.join(src, "sub"))
def made(path, data, mode):
    with open(path, "w") as f:
        f.write(data)
    os.chmod(path, mode)
made(os.path.join(src, "a"), "a", 0o640)
made(os.path.join(src, "sub", "x"), "x", 0o755)
os.utime(os.path.join(src, "sub", "x"), (1000000000, 1000000000))
os.chmod(os.path.join(src, "sub"), 0o750)
os.utime(os.path.join(src, "sub"), (1100000000, 1100000000))
os.symlink("a", os.path.join(src, "link"))
os.symlink("sub/x", os.path.join(src, "deep"))
os.mkfifo(os.path.join(src, "fifo"))
one = os.path.join(dir, "one")
made(one, "one", 0o600)
with picobox.create(image) as env:
    assert env.exec(["rm", "/bin/sh", "/bin/cat", "/bin/tar"]).exit_code == 0
    assert env.exec(["sh", "-c", "true"]).exit_code == 127
    for _ in range(2):  # the second into the directories the first made
        try:
            env.upload(src, "/up")
            raise AssertionError("a fifo uploaded")
        except picobox.Error as e:
            assert "fifo" in str(e), e
    try:
        env.upload(one, "/up")
        raise AssertionError("uploaded into a directory")
    except IsADirectoryError:
        pass
    env.upload(one, "/up/one")
    env.upload(one, "/up/one")  # a file there replaced
    try:
        env.upload(os.path.join(src, "fifo"), "/skipped")
        raise AssertionError("uploaded a fifo")
    except picobox.Error as e:
        assert "fifo" in str(e), e
    assert env.exec(["test", "!", "-e", "/skipped"]).exit_code == 0
    try:
        env.upload(one, "/up/a/x")
        raise AssertionError("a file in a file")
    except NotADirectoryError as e:
        assert e.filename == "/up/a" and e.errno == 20, e
    data = bytes(range(256)) * 3
    try:
        env.write("/w/bytes", data)
        raise AssertionError("created a missing parent")
    except FileNotFoundError:
        pass
    assert env.exec(["mkdir", "/w"]).exit_code == 0
    env.write("/w/bytes", b"longer than what replaces it")
    env.write("/w/bytes", data)
    for path in ("/w", "/w/"):
        try:
            env.write(path, b"wrong")
            raise AssertionError("wrote inside a directory")
        except IsADirectoryError:
            pass
    # Both the unread body and the diagnostic exceed a socket buffer.
    path = "/" + "x" * (1 << 20)
    try:
        env.write(path, b"x" * (4 << 20))
        raise AssertionError("long path accepted")
    except OSError as e:
        assert e.errno == 36 and e.filename == path
    env.write("/w/empty", b"")
    assert env.read("/w/empty") == b""
    try:
        env.upload(os.path.join(src, "sub"), "/w/bytes")
        raise AssertionError("directory replaced a file")
    except NotADirectoryError:
        pass
    assert env.read("/w/bytes") == data
    assert env.read("/up/deep") == b"x"  # a symlink followed
    big = os.urandom(200 << 10)  # past init's 64 KiB a write
    env.write("/w/big", big)
    assert env.read("/w/big") == big
    errors = [
        ("/up", IsADirectoryError, None),
        ("/no: errno 2\nsuch", FileNotFoundError, None),
        ("/proc/meminfo", picobox.Error, "the kernel's"),
    ]
    for path, kind, why in errors:
        try:
            env.read(path)
            raise AssertionError(f"read {path}")
        except kind as e:
            if why is None:
                assert e.filename == path, e
            else:
                assert why in str(e), e
    try:
        env.upload(os.path.join(dir, "nosuch"), "/x")
        raise AssertionError("uploaded a host file not there")
    except FileNotFoundError:
        pass
    paths = ["/up/a", "/up/sub", "/up/sub/x", "/up/one", "/w/bytes"]
    stat = env.exec(["stat", "-c", "%n %a %u %g", *paths]).stdout.decode()
    times = env.exec(["stat", "-c", "%Y", "/up/sub/x", "/up/sub"]).stdout.split()
    link = env.exec(["readlink", "/up/link"]).stdout
    try:
        env.download("/nosuch", os.path.join(dir, "missing"))
        raise AssertionError("downloaded a missing file")
    except FileNotFoundError:
        pass
    down = os.path.join(dir, "down")
    copy = os.path.join(down, "nested", "copy")
    first = env.download("/up/one", copy)
    assert 0 < first < env.download("/up", down)
want = "/up/a 640 0 0\n/up/sub 750 0 0\n/up/sub/x 755 0 0\n/up/one 600 0 0\n/w/bytes 644 0 0\n"
assert stat == want, stat
assert times == [b"1000000000", b"1100000000"], times
assert link == b"a\n", link
assert sorted(os.listdir(down)) == ["a", "deep", "link", "nested", "one", "sub"], os.listdir(down)
assert open(os.path.join(down, "sub", "x")).read() == "x"
assert os.readlink(os.path.join(down, "link")) == "a"
assert os.stat(os.path.join(down, "sub", "x")).st_mode & 0o7777 == 0o755
assert os.stat(os.path.join(down, "sub", "x")).st_mtime == 1000000000
assert os.stat(os.path.join(down, "sub")).st_mode & 0o7777 == 0o750
assert open(copy).read() == "one"
print("ok")
"#;
    let dir = scratch("files");
    let mut python = python();
    let ran = python.args(["-c", script]).arg(reference("busybox")).arg(&dir).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// A job left by an earlier command still has both output channels.
/// The sparse artifact takes more than one scheduler slice to copy, so
/// the job wakes during each transfer without any host timing assumption.
#[test]
fn background_logs_stay_out_of_file_transfers() {
    let script = r#"
import picobox, sys, tempfile, pathlib
with tempfile.TemporaryDirectory() as d, picobox.create(sys.argv[1]) as env:
    assert env.exec(["truncate", "-s", "40M", "/artifact"]).exit_code == 0
    log = "(while sleep 0.001; do echo log; echo noise >&2; done) &"
    assert env.exec(["sh", "-c", log]).exit_code == 0
    size = 40 << 20
    def check(data):
        assert len(data) == size and data.count(0) == size
    check(env.read("/artifact"))
    dest = pathlib.Path(d) / "copy"
    env.download("/artifact", dest)
    check(dest.read_bytes())
    try:
        env.read("/absent")
        raise AssertionError("read a missing file")
    except FileNotFoundError as e:
        assert "noise" not in str(e), e
"#;
    let ran = python().args(["-c", script, &reference("busybox")]).output().unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
}

/// A child still running or left as a zombie has a /proc entry.
fn assert_reaped(script: &str) {
    let check = r#"
assert not os.path.exists(f"/proc/{pid}"), f"server {pid} was not reaped"
print("gone")
"#;
    let script = [RECORDS, "import signal, sys\n", script, check].concat();
    let ran = python().args(["-c", &script, &reference("busybox")]).output().unwrap();
    assert!(ran.status.success(), "{:?} {}", ran.status, String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "gone");
}

/// An environment stopped from outside (`pbox stop`), then by
/// the Env that started it: that stop raises, as the environment is gone,
/// and its server, this process's child, is still reaped, not left a
/// zombie.
#[test]
fn a_failed_stop_reaps_its_server() {
    let script = r#"
env = picobox.create(sys.argv[1])
pid = record(env.name)["pid"]
pbox_stop(env.name)
try:
    env.stop()
    raise AssertionError("a stopped environment's stop succeeded")
except picobox.Ended:
    pass
"#;
    assert_reaped(script);
}

/// A command past its timeout whose environment can't be asked to stop
/// (its socket gone, its server up) raises, the server killed and reaped,
/// not waited for with nothing to end it.
#[test]
fn a_timeout_whose_stop_fails_kills_its_server() {
    let script = r#"
import threading
signal.alarm(60)  # a wait for the server never ends
env = picobox.create(sys.argv[1])
pid = record(env.name)["pid"]
threading.Timer(0.5, os.unlink, [os.path.join(RUN, env.name + ".sock")]).start()
try:
    env.exec(["sleep", "1000"], timeout=2)
    raise AssertionError("no timeout")
except picobox.Timeout:
    pass
"#;
    assert_reaped(script);
}

/// A `with` whose stop fails otherwise than by the environment being gone
/// (a server stopped, which doesn't take the stop in its 10 s and is
/// killed) raises, and still reaps its server.
#[test]
fn a_failed_stop_at_a_with_s_end_reaps_its_server() {
    let script = r#"
try:
    with picobox.create(sys.argv[1]) as env:
        pid = record(env.name)["pid"]
        os.kill(pid, signal.SIGSTOP)
    raise AssertionError("a stop not taken succeeded")
except picobox.Error:
    pass
"#;
    assert_reaped(script);
}

/// Servers the test started, killed if still running when it ends (by a
/// failure: a server that outlived its starter).
struct Killing(Vec<u32>);

impl Drop for Killing {
    fn drop(&mut self) {
        for &pid in self.0.iter().filter(|&&pid| is_running(pid)) {
            // SAFETY: a signal, no memory involved.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }
}

/// Whether process `pid` runs (exists, and isn't a zombie: one has closed
/// its files).
fn is_running(pid: u32) -> bool {
    tests_common::stat_fields(pid).is_some_and(|fields| fields[0] != "Z")
}

/// Import the Python client beside this build's binaries as in the wheel.
fn python() -> Command {
    static MODULE: OnceLock<PathBuf> = OnceLock::new();
    let module = MODULE.get_or_init(|| {
        let dir = scratch("module");
        let module = dir.join("picobox");
        fs::create_dir(&module).unwrap();
        let client = "../../picobox-py/python/picobox/__init__.py";
        fs::copy(client, module.join("__init__.py")).unwrap();
        let extension = env!("CARGO_CDYLIB_FILE_PICOBOX_PY_picobox_py");
        fs::copy(extension, module.join("_client.so")).unwrap();
        let pbox = tests_common::pbox();
        for name in ["pbox", "pbox-oci"] {
            fs::hard_link(pbox.with_file_name(name), module.join(name)).unwrap();
        }
        dir
    });
    let mut python = tests_common::command("python3");
    python.env("PYTHONPATH", module);
    python
}

/// An empty directory for `name`, this run's.
fn scratch(name: &str) -> PathBuf {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.join(format!("picobox-py-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A private store for a single image. Hard-link its manifest, config and
/// converted layers. Startup supplies the metadata and kernel.
fn store_of(name: &str, reference: &str) -> PathBuf {
    use picobox_runtime::{image, store};
    tests_common::image(reference); // pulled, if the tests' store lacks it
    let shared = tests_common::data();
    let hex = image::resolve(shared, reference).unwrap().unwrap();
    // The test process's data directory links the store's directories.
    let shared = fs::canonicalize(shared.join("oci")).unwrap().parent().unwrap().to_owned();
    let home = shared.with_extension(format!("py-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let store = home.join("picobox");
    let link = |source: PathBuf| {
        let dest = store.join(source.strip_prefix(&shared).unwrap());
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::hard_link(source, dest).unwrap();
    };
    let manifest = image::read_json(&shared, &hex).unwrap();
    let hexes = image::hexes(&manifest).unwrap();
    let (config, layers) = hexes.split_last().unwrap();
    link(image::blob(&shared, &hex));
    link(image::blob(&shared, config));
    for layer in layers {
        let blocks = store::layer_path(&shared, layer);
        link(store::changeset(&blocks));
        link(blocks);
    }
    fs::write(store.join("oci/names"), format!("{reference} {hex}\n")).unwrap();
    store
}
