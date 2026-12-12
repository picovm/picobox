//! The Python binding against live environments: each call, with
//! the cases pbox.py's old cross-client test had (stdin, escaped arguments, a
//! directory, a user, both streams, a non-zero exit, 1.5 MB of output, E2BIG,
//! indexes rising, a replay at an index, a counted exec), and an environment's end
//! with the Python process that started it.

use picobox_tests::reference;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A command printing what looks like an end with a code (pid 1's command
/// line and 0), then exiting 4: its code is still 4 (out of band).
const FORGED: &str = r#"echo "$(tr '\0' ' ' </proc/1/cmdline)0"; exit 4"#;

#[test]
fn each_call_on_a_live_environment() {
    let script = r#"
import errno, os, sys, time, picobox
image, dir, forged, counter = sys.argv[1:]
journal = os.path.join(dir, "journal")
env = picobox.run(image, journal=journal)
at = []
def ran(argv, **kw):
    r = env.exec(argv, **kw)
    at.append(r.index)
    return r
r = ran(["cat"], stdin=b"in\nput")
assert (r.stdout, r.stderr, r.exit_code) == (b"in\nput", b"", 0), r
assert r.instructions is None, r.instructions
for kw in [{}, {"timeout": 10}]:  # the second on a thread (`exec_within`)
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
try:
    env.exec(["echo", "x" * (128 << 10)])
    raise AssertionError("an argument of 128 KiB ran")
except OSError as e:
    assert e.errno == errno.E2BIG, e
assert at == sorted(set(at)), at

copy = env.branch()
assert copy.exec(["test", "-f", "/made"]).exit_code == 0
copy.stop()
copies = env.branches(2)
assert [c.exec(["test", "-f", "/made"]).exit_code for c in copies] == [0, 0]
for c in copies:
    c.stop()
snapshot = env.snapshot()
env.exec(["rm", "/made"])
started = snapshot.start()
assert started.exec(["test", "-f", "/made"]).exit_code == 0
started.stop()
snapshot.drop()
checkpoint = env.checkpoint("kept")
assert str(checkpoint) == journal + ".kept.checkpoint", checkpoint
try:
    env.checkpoint("kept")
    raise AssertionError("a checkpoint written over")
except picobox.Error as e:
    assert "exists" in str(e), e
restored = picobox.restore(checkpoint)
with restored.start() as branched:
    assert branched.exec(["test", "-f", "/made"]).exit_code == 1
again = restored.checkpoint("again")
restored.drop()
restored = picobox.restore(again)
with restored.start() as branched:
    assert branched.exec(["test", "-f", "/made"]).exit_code == 1
restored.drop()
r = env.exec(["sh", "-c", forged])
assert (r.stdout, r.exit_code) == (b"/pbox-init 0\n", 4), r
env.stop()

# Back to the end of `cat` (before /made) and of `touch`.
for index, made in [(at[0], 1), (at[1], 0)]:
    snapshot = picobox.replay(journal, at=index)
    with snapshot.start() as back:
        assert back.exec(["test", "-f", "/made"]).exit_code == made, index
    snapshot.drop()

with picobox.run(image) as env:
    try:
        env.exec(["sh", "-c", "echo out; echo err >&2; while :; do :; done"], timeout=1)
        raise AssertionError("no timeout")
    except picobox.Timeout as e:
        assert (e.stdout, e.stderr) == (b"out\n", b"err\n"), (e.stdout, e.stderr)
    try:
        env.exec(["true"])
        raise AssertionError("ran after its timeout")
    except picobox.Error as e:
        assert "no such environment" in str(e), e

# memory: bytes, or a size as `pbox run -m` takes it.
for memory in [256 << 20, "256m"]:
    with picobox.run(image, memory=memory) as env:
        assert env.exec(["true"]).exit_code == 0
# publish: a free address by default, in the record; False for none (`--no-publish`).
with picobox.run(image) as free, picobox.run(image, publish=False) as none:
    listed = {r["name"]: r for r in picobox.list()}
    assert listed[free.name]["addr"].startswith("127."), listed[free.name]
    assert listed[none.name]["addr"] is None, listed[none.name]
try:
    picobox.run(image, memory="lots")
    raise AssertionError("ran with memory='lots'")
except picobox.Error as e:
    assert "not a size" in str(e), e
try:
    picobox.run(image, detach=True, timeout=1)  # a kill would miss its forked server
    raise AssertionError("a detached start with a timeout")
except ValueError:
    pass

# Not ending with this process: `with` stops it, a failed assert too.
with picobox.run(image, detach=True) as detached:
    same = picobox.Env.open(detached.name)
    assert same.exec(["true"]).exit_code == 0
    same.stop()

# Started by a thread that ends (asyncio's pool's do): it runs on, as
# its starter, this process, does.
import threading
started = []
starter = threading.Thread(target=lambda: started.append(picobox.run(image)))
starter.start()
starter.join()
with started[0] as env:
    assert env.exec(["true"]).exit_code == 0

# Copies outlive what they were copied from: the step back (branch the
# snapshot, stop the old environment) with no `detach`.
env = picobox.run(image)
copy, snapshot = env.branch(), env.snapshot()
listed = {status["name"]: status for status in picobox.list()}
ours = listed[env.name]
assert ours["parent"] is None and ours["memory"] > 0, ours
assert 0 <= time.time() - ours["started"] < 600, ours
for status in [listed[copy.name], listed[snapshot.name]]:
    assert status["parent"]["name"] == env.name and status["parent"]["index"] > 0, status
    assert status["image"] == image and status["pid"] != ours["pid"], status
env.stop()
assert copy.exec(["true"]).exit_code == 0
back = snapshot.start()
snapshot.drop()
assert back.exec(["true"]).exit_code == 0
copy.stop()
back.stop()
print("ok")
"#;
    let dir = scratch("calls");
    let mut python = python();
    python.args(["-c", script]).arg(reference("busybox")).arg(&dir).arg(FORGED);
    // Where this process can open the counter, a counted exec's server can.
    let counter = picobox_host::profile::timed_counter(picobox_host::profile::INSTRUCTIONS);
    python.arg(if counter.is_ok() { "counter" } else { "none" });
    let ran = python.output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// A Python process that started an environment and is killed leaves no
/// `pbox` running: its server ends with it (PR_SET_PDEATHSIG), mid-command
/// too (a loop with no syscalls, which no wait between requests sees; a
/// `sleep` would end at once, the guest's time jumping), and so do
/// copies of it, here a branch and a snapshot whose environment was
/// stopped first (each watching its owner), and snapshots it restored or
/// replayed, and their branches. A socket and record the killed
/// server couldn't remove go at the next request (`pbox exec`'s "no such
/// environment").
#[test]
fn an_environment_ends_with_its_starter() {
    let script = r#"
import os, sys, time, picobox
journal = os.path.join(sys.argv[3], "journal")
env = picobox.run(sys.argv[1], journal=journal)
names = [env.name]
if sys.argv[2] == "copies":
    copies = [env.branch(), env.snapshot()]
    env.stop()
    names = [copy.name for copy in copies]
if sys.argv[2] == "restored":
    index = env.exec(["true"]).index
    checkpoint = env.checkpoint("kept")
    env.stop()
    restored, replayed = picobox.restore(checkpoint), picobox.replay(journal, at=index)
    copies = [restored, restored.start(), replayed, replayed.start()]
    names = [copy.name for copy in copies]
print(os.getpid(), *names, flush=True)
if sys.argv[2] == "busy":
    env.exec(["sh", "-c", "while :; do :; done"])  # killed mid-command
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
            "restored" => 4,
            _ => 1,
        };
        assert_eq!(names.len(), expected, "{line}");
        let started = Killing(servers(&["--end-with", pid]));
        assert_eq!(started.0.len(), names.len(), "{:?}", started.0);
        starter.kill().unwrap(); // SIGKILL
        starter.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(left) = started.0.iter().find(|server| running(server)) {
            assert!(Instant::now() < deadline, "{left} left running");
            std::thread::sleep(Duration::from_millis(20));
        }
        let run = picobox_host::store::data_dir().join("run");
        for name in names {
            let mut exec = Command::new(picobox_tests::pbox());
            let said = exec.args(["exec", name, "true"]).output().unwrap();
            let why = String::from_utf8_lossy(&said.stderr);
            assert!(why.contains("no such environment"), "{name}: {why}");
            for kind in ["sock", "snap", "json"] {
                assert!(!run.join(format!("{name}.{kind}")).exists(), "{name}.{kind} is left");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

/// What a harness asked the CLI for: the commit (`pbox --version`'s), a
/// file and a tree copied out (`download`, as `pbox cp`), a path not there an Error,
/// and an image's name forgotten and its files removed (`pbox gc`): one
/// built here (`pbox build`), in a store of the
/// test's own (`store_of`), so its gc can take no other test's files.
#[test]
fn commit_download_and_gc() {
    let script = r#"
import os, subprocess, sys, picobox
image, dir, commit = sys.argv[1:]
assert picobox.commit() == commit, picobox.commit()
made = f"localhost/py-gc-{os.getpid()}"
with picobox.run(image) as env:
    env.exec(["sh", "-c", "mkdir -p /out/d && echo one > /out/a && echo two > /out/d/b"])
    env.download("/out/a", os.path.join(dir, "a"))
    env.download("/out", os.path.join(dir, "out"))
    try:
        env.download("/nosuch", os.path.join(dir, "x"))
        raise AssertionError("copied a path not there")
    except picobox.Error:
        pass
context = os.path.join(dir, "context")
os.mkdir(context)
with open(os.path.join(context, "Dockerfile"), "w") as dockerfile:
    dockerfile.write(f"FROM {image}\nRUN echo made > /made\n")
pbox = os.environ["PICOBOX_PBOX"]
subprocess.run([pbox, "build", "-t", made, context], check=True, stdout=subprocess.DEVNULL)
assert open(os.path.join(dir, "a")).read() == "one\n"
assert open(os.path.join(dir, "out", "d", "b")).read() == "two\n"
assert picobox.digest(made) is not None
assert picobox.gc(made) > 0, "nothing removed"
assert picobox.digest(made) is None, "its name is left"
assert picobox.digest(image) is not None, "the image it was made from forgotten"
print("ok")
"#;
    let dir = scratch("cp");
    let busybox = reference("busybox");
    let store = store_of(&busybox);
    let mut python = python();
    python.env("PBOX_DATA", &store).args(["-c", script]).arg(&busybox).arg(&dir);
    let ran = python.arg(picobox_host::COMMIT).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&store);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// Files in and out with init's own binary, in an environment with no
/// sh, cat or tar: a tree uploaded (its modes and mtimes, a symlink as a
/// link, root's as docker cp makes them, a fifo skipped and named in the
/// error), a file uploaded and one written, read back, a user's own, and
/// the tree downloaded whole; a file and a symlink there replaced (the
/// symlink not followed), a directory there kept, a mode past the umask,
/// and load's own error a `picobox.Error`.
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
os.mkfifo(os.path.join(src, "fifo"))
one = os.path.join(dir, "one")
made(one, "one", 0o600)
with picobox.run(image) as env:
    assert env.exec(["rm", "/bin/sh", "/bin/cat", "/bin/tar"]).exit_code == 0
    assert env.exec(["sh", "-c", "true"]).exit_code == 127
    for _ in range(2):  # the second into the directories the first made
        try:
            env.upload(src, "/up")
            raise AssertionError("a fifo uploaded")
        except picobox.Error as e:
            assert "fifo" in str(e), e
    env.upload(one, "/up/one")
    env.upload(one, "/up/one")  # a file there replaced
    env.write("/up/w", b"written", mode=0o600)
    assert env.read("/up/w") == b"written"
    env.write("/up/open", b"", mode=0o777)  # past the umask
    env.exec(["ln", "-s", "a", "/up/over"])
    env.write("/up/over", b"over")  # a symlink there replaced, not followed
    assert env.read("/up/a") == b"a" and env.read("/up/over") == b"over"
    try:
        env.write("/up/a/x", b"")
        raise AssertionError("a file in a file")
    except picobox.Error as e:
        assert "/pbox-init: /up/a: errno 20" in str(e), e
    env.write("/tmp/mine", b"mine", user="1000:1000")
    env.upload(one, "/tmp/mine-too", user="1000:1000")
    paths = ["/up/a", "/up/sub", "/up/sub/x", "/up/one", "/up/w", "/up/open", "/up/over"]
    paths += ["/tmp/mine", "/tmp/mine-too"]
    stat = env.exec(["stat", "-c", "%n %a %u %g", *paths]).stdout.decode()
    times = env.exec(["stat", "-c", "%Y", "/up/sub/x", "/up/sub"]).stdout.split()
    link = env.exec(["readlink", "/up/link"]).stdout
    env.download("/up", os.path.join(dir, "down"))
    env.download("/up/w", os.path.join(dir, "w"))
    try:
        env.read("/up")
        raise AssertionError("a directory read")
    except picobox.Error:
        pass
want = ("/up/a 640 0 0\n/up/sub 750 0 0\n/up/sub/x 755 0 0\n/up/one 600 0 0\n"
        "/up/w 600 0 0\n/up/open 777 0 0\n/up/over 644 0 0\n/tmp/mine 644 1000 1000\n"
        "/tmp/mine-too 600 1000 1000\n")
assert stat == want, stat
assert times == [b"1000000000", b"1100000000"], times
assert link == b"a\n", link
down = os.path.join(dir, "down")
assert sorted(os.listdir(down)) == ["a", "link", "one", "open", "over", "sub", "w"], os.listdir(down)
assert open(os.path.join(down, "sub", "x")).read() == "x"
assert os.readlink(os.path.join(down, "link")) == "a"
assert os.stat(os.path.join(down, "sub", "x")).st_mode & 0o7777 == 0o755
assert os.stat(os.path.join(down, "sub", "x")).st_mtime == 1000000000
assert os.stat(os.path.join(down, "sub")).st_mode & 0o7777 == 0o750
assert open(os.path.join(dir, "w")).read() == "written"
print("ok")
"#;
    let dir = scratch("files");
    let mut python = python();
    let ran = python.args(["-c", script]).arg(reference("busybox")).arg(&dir).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "ok");
}

/// An environment stopped through another handle (`Env.open`), then by
/// the Env that started it: that stop raises, as the environment is gone,
/// and its server, this process's child, is reaped all the same, not left
/// a zombie (it was, to the process's end: a harness met one).
#[test]
fn a_failed_stop_reaps_its_server() {
    let script = r#"
import sys, time, picobox
env = picobox.run(sys.argv[1])
pid = next(s["pid"] for s in picobox.list() if s["name"] == env.name)
picobox.Env.open(env.name).stop()
try:
    env.stop()
    raise AssertionError("a stopped environment's stop succeeded")
except picobox.Error:
    pass
def state():
    try:
        with open(f"/proc/{pid}/stat") as stat:
            return stat.read().rsplit(") ", 1)[1][0]
    except FileNotFoundError:
        return "gone"
# Its exit may come after the stop's answer: a zombie then, unless reaped.
deadline = time.monotonic() + 10
while state() not in ["Z", "gone"] and time.monotonic() < deadline:
    time.sleep(0.01)
print(state())
"#;
    let ran = python().args(["-c", script, &reference("busybox")]).output().unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "gone", "the server's state");
}

/// Servers the test started, killed if still running when it ends (by a
/// failure: a server that outlived its starter).
struct Killing(Vec<String>);

impl Drop for Killing {
    fn drop(&mut self) {
        for pid in self.0.iter().filter(|pid| running(pid)) {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
    }
}

/// The processes whose command lines hold `args` in a row (a started
/// server's, which its copies, forks of it, keep).
fn servers(args: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for proc in fs::read_dir("/proc").unwrap().flatten() {
        let Ok(cmdline) = fs::read(proc.path().join("cmdline")) else { continue };
        let argv: Vec<String> =
            cmdline.split(|&b| b == 0).map(|a| String::from_utf8_lossy(a).into()).collect();
        if argv.windows(args.len()).any(|w| w == args) {
            found.push(proc.file_name().to_string_lossy().into_owned());
        }
    }
    found
}

/// Whether process `pid` runs (exists, and isn't a zombie: one has closed
/// its files).
fn running(pid: &str) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    let state = stat.rsplit_once(") ").map(|(_, rest)| &rest[..1]);
    state != Some("Z")
}

/// Host Python (uv's 3.12, the oldest the tests run; the module is abi3,
/// from 3.9) with the built module importable and this tree's `pbox`.
fn python() -> Command {
    let found = Command::new("uv").args(["python", "find", "3.12"]).output().unwrap();
    assert!(found.status.success(), "no Python 3.12 (uv python install 3.12)");
    let interpreter = String::from_utf8(found.stdout).unwrap().trim().to_owned();
    // Built as libpicobox_py.so; Python imports it as picobox.so (copied
    // once: the tests run at once).
    static MODULE: OnceLock<PathBuf> = OnceLock::new();
    let module = MODULE.get_or_init(|| {
        let module = scratch("module");
        fs::copy(env!("CARGO_CDYLIB_FILE_PICOBOX_PY_picobox_py"), module.join("picobox.so"))
            .unwrap();
        module
    });
    let mut python = Command::new(interpreter);
    python.env("PYTHONPATH", module).env("PICOBOX_PBOX", picobox_tests::pbox());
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

/// A store of its own holding the image `reference` alone: its name, its
/// manifest, config and converted layers, and the kernel, hard-linked
/// from the tests' store (beside it, on its file system, a short path
/// for the sockets), its metadata made as it starts.
fn store_of(reference: &str) -> PathBuf {
    let shared = picobox_host::store::data_dir();
    let hex = picobox_host::oci::resolve(&shared, reference).unwrap().unwrap();
    // The test binary's data directory links the store's directories.
    let shared = fs::canonicalize(shared.join("oci")).unwrap().parent().unwrap().to_owned();
    let store = shared.with_extension(format!("py-gc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&store);
    let link = |rel: PathBuf| {
        fs::create_dir_all(store.join(&rel).parent().unwrap()).unwrap();
        fs::hard_link(shared.join(&rel), store.join(&rel)).unwrap();
    };
    let blob = |hex: &str| PathBuf::from(format!("oci/blobs/sha256/{hex}"));
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(shared.join(blob(&hex))).unwrap()).unwrap();
    link(blob(&hex));
    link(blob(&manifest["config"]["digest"].as_str().unwrap()["sha256:".len()..]));
    for layer in manifest["layers"].as_array().unwrap() {
        let layer = &layer["digest"].as_str().unwrap()["sha256:".len()..];
        for version in fs::read_dir(shared.join("layers")).unwrap() {
            let version = Path::new("layers").join(version.unwrap().file_name());
            for name in [layer.to_owned(), format!("{layer}.json")] {
                if shared.join(version.join(&name)).exists() {
                    link(version.join(name));
                }
            }
        }
    }
    for kernel in fs::read_dir(shared.join("kernel")).unwrap() {
        link(Path::new("kernel").join(kernel.unwrap().file_name()));
    }
    fs::write(store.join("oci/names"), format!("{reference} {hex}\n")).unwrap();
    store
}
