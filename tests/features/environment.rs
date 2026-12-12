//! A live environment, as `nook run -d`, `nook exec`, and `nook branch` make one,
//! served in-process by `host::env::serve`. Its own binary, and its tests
//! one at a time (`FORKING`): a branch forks the process, and no other
//! test's threads may be running then.

use host::Run;
use host::checkpoint;
use host::env::{Env, Server};
use host::journal::{Header, Record};
use host::store::DEFAULT_PATH;
use kernook_tests::{image, reference, test_run};
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

/// Held by each test: a fork copies only its own thread.
static FORKING: Mutex<()> = Mutex::new(());

/// What the server marks each command's end with in its output.
const NONCE: &str = "5eb7c0de";

/// Commands run one at a time in one VM, each seeing what the last left,
/// with their output and errors apart (in the order written), the exit
/// code, a directory, stdin, and arguments holding backslashes and
/// newlines.
#[test]
fn commands() {
    let served = Served::start("commands");
    let env = &served.env;
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    assert_eq!(streams(env, "", &echo, b""), ("out\n".into(), "err\n".into(), 3));
    // The two in one writer come in the order the command wrote them.
    let both = RefCell::new(Vec::new());
    let mut out_half = Both(&both);
    let mut err_half = Both(&both);
    let interleaved = ["sh", "-c", "echo 1; echo 2 >&2; echo 3; echo 4 >&2"].map(String::from);
    env.exec("", &interleaved, b"", &mut out_half, &mut err_half).unwrap();
    assert_eq!(both.into_inner(), b"1\n2\n3\n4\n");
    // Stdin, read or not (the next command still starts where it should),
    // and in a directory that isn't there.
    let upper = ["sh", "-c", "tr a-z A-Z"];
    assert_eq!(streams(env, "", &upper, b"hi\n"), ("HI\n".into(), String::new(), 0));
    assert_eq!(run_with(env, "", &["true"], &vec![b'x'; 200_000]), 0);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    assert_ne!(run_with(env, "/nosuch", &["cat"], &vec![b'x'; 200_000]), 0);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    // A builtin that ends the shell it runs in, with stdin it never read.
    assert_eq!(run_with(env, "", &["exit", "3"], &vec![b'x'; 200_000]), 127);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    // Blanks at an argument's ends are its own.
    assert_eq!(run(env, "", &["printf", "[%s]", "  pad\t "]), out("[  pad\t ]", 0));
    assert_eq!(run(env, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    assert_eq!(run(env, "/tmp", &["sh", "-c", "pwd; cat f"]), out("/tmp\nkept\n", 0));
    let printf = ["printf", "%s|", "a\\b", "two\nlines"];
    assert_eq!(run(env, "", &printf), out("a\\b|two\nlines|", 0));
    assert_eq!(run(env, "", &["nosuch"]).1, 127);
    // Programs left running, on a timer (a daemon's heartbeat) or busy,
    // don't keep the next command out: the heartbeat's sleeps wait beside
    // the wait for it, and the busy one's slices look for it.
    let heartbeat = ["sh", "-c", "(while :; do sleep 1; done) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &heartbeat), out("", 0));
    let busy = ["sh", "-c", "(while :; do echo; done) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &busy), out("", 0));
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// The guest runs between commands: a job left in the background ticks
/// in real time while no command runs (its sleeps waiting beside the wait
/// for the next command), busy ones beside it (a loop, a pipeline) keep
/// neither a command nor a branch out, and the journal replays it exactly.
#[test]
fn the_background_runs_between_commands() {
    let served = Served::start("background");
    let env = &served.env;
    let ticks = "(for i in 1 2 3; do sleep 0.2; echo $i >> /tmp/ticks; done) >/dev/null 2>&1 &";
    assert_eq!(run(env, "", &["sh", "-c", ticks]), out("", 0));
    thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(run(env, "", &["cat", "/tmp/ticks"]), out("1\n2\n3\n", 0));
    // Busy jobs, which never let the CPU idle, keep neither the next
    // command nor a branch out: the outside is looked at every slice's
    // worth of syscalls. A pipeline, whose ends hand the CPU to each other
    // and so never end a slice, first, alone (a loop beside it would end
    // slices for it).
    let pipeline = ["sh", "-c", "(yes | cat) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &pipeline), out("", 0));
    thread::sleep(std::time::Duration::from_millis(200));
    let copy = branch_soon(env);
    assert_eq!(run(&copy, "", &["echo", "copy"]), out("copy\n", 0));
    copy.stop().unwrap();
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    let busy = ["sh", "-c", "(while :; do echo; done) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &busy), out("", 0));
    thread::sleep(std::time::Duration::from_millis(200));
    branch_soon(env).stop().unwrap();
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    let record = served.record.clone();
    served.stop();
    let next = format!("{NONCE} 0\nnext\n{NONCE} 0\n"); // a job started, then echo
    let want = format!("{NONCE} 0\n1\n2\n3\n{NONCE} 0\n{next}{next}");
    assert_eq!(replay(&record), want);
}

/// A branch of `env`, failing once kept out 10 s, not hanging the binary
/// to test.sh's timeout.
fn branch_soon(env: &Env) -> Env {
    let env = Env { socket: env.socket.clone() };
    let (branched, soon) = mpsc::channel();
    thread::spawn(move || branched.send(env.branch().unwrap()));
    soon.recv_timeout(std::time::Duration::from_secs(10)).expect("the branch was kept out")
}

/// Files in and out as commands, `cat` with stdin and stdout: every byte
/// value, and a missing path either way, said on stderr.
#[test]
fn files_in_and_out() {
    let served = Served::start("files");
    let env = &served.env;
    let put = |path: &str, data: &[u8]| {
        run_with(env, "", &["sh", "-c", "cat > \"$1\"", "sh", path], data)
    };
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    assert_eq!(put("/tmp/bin", &bytes), 0);
    assert_eq!(output(env, &["cat", "/tmp/bin"]), bytes);
    let text = b"--- a %s, a \\n, and more\n";
    assert_eq!(put("/tmp/text", text), 0);
    assert_eq!(output(env, &["cat", "/tmp/text"]), text);
    assert_eq!(put("/tmp/empty", b""), 0);
    assert_eq!(output(env, &["cat", "/tmp/empty"]), b"");
    let (_, missing, code) = streams(env, "", &["cat", "/tmp/nosuch"], b"");
    assert!(code != 0 && missing.contains("No such file"), "{missing}");
    assert_ne!(put("/nosuch/f", b"x"), 0);
    served.stop();
}

/// A branch makes a copy that goes on apart, with its own journal, the
/// original's up to the branch (branching the copy, the copy's), and its
/// own kernel log; stopping ends each, and leaves no journal but theirs.
#[test]
fn branches() {
    let served = Served::start("branches");
    let env = &served.env;
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    assert_eq!(run(env, "", &echo), out("out\n", 3));
    assert_eq!(run(env, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    let copy = env.branch().unwrap();
    let id = copy.id().to_owned();
    assert_eq!(run(&copy, "", &["sh", "-c", "echo copy > /tmp/f"]), out("", 0));
    assert_eq!(run(env, "", &["cat", "/tmp/f"]), out("kept\n", 0));
    // The copy's kernel log is its own: a missing /proc path, logged.
    assert_eq!(run(&copy, "", &["cat", "/proc/in-the-copy"]).1, 1);
    assert_eq!(run(&copy, "", &["cat", "/tmp/f"]), out("copy\n", 0));
    let copy2 = copy.branch().unwrap();
    let id2 = copy2.id().to_owned();
    copy2.stop().unwrap();
    copy.stop().unwrap();
    let (dir, record) = (served.dir.clone(), served.record.clone());
    served.stop();

    let entries = fs::read_dir(&dir).unwrap();
    for name in entries.map(|e| e.unwrap().file_name().into_string().unwrap()) {
        let env_journal = [&id, &id2].iter().any(|i| name.ends_with(i.as_str()));
        assert!(!name.starts_with("journal.") || env_journal, "{name}");
        assert!(name.matches('.').count() <= 2, "{name}");
    }
    let copy_log = fs::read_to_string(dir.join(format!("{id}.log"))).unwrap();
    assert!(copy_log.contains("missing /proc/in-the-copy"), "{copy_log}");
    let log = fs::read_to_string(dir.join("env.log")).unwrap();
    assert!(!log.contains("in-the-copy"), "{log}");

    // Each journal replays its own branch, from the start (a copy of the
    // copy, the copy's).
    let original = replay(&record);
    let copied = replay(&format!("{record}.{id}"));
    assert_eq!(replay(&format!("{record}.{id}.{id2}")), copied);
    let first = format!("out\n{NONCE} 3\n"); // stdout: the errors went apart
    assert!(original.starts_with(&first), "{original}");
    assert!(original.ends_with(&format!("kept\n{NONCE} 0\n")), "{original}");
    assert!(copied.starts_with(&first), "{copied}");
    assert!(copied.ends_with(&format!("copy\n{NONCE} 0\n")), "{copied}");
    fs::remove_dir_all(&dir).unwrap();
}

/// A checkpoint, of an environment with files written (one of the image's
/// in place) and a process running with memory, restored from a file and,
/// a snapshot's, from a pipe: each restored environment goes on as the
/// original does, given the same commands.
#[test]
fn checkpoints() {
    let served = Served::start("checkpoints");
    let env = &served.env;
    // A shell holding 100,000 lines, which counts them for each line it
    // reads from a named pipe, into a file.
    let setup = "echo kept > /tmp/f; echo more >> /etc/passwd; mkfifo /tmp/p; \
        (s=$(seq 100000); while read x < /tmp/p; do echo \"$x $(echo \"$s\" | wc -l)\"; done) \
        </dev/null >/tmp/out 2>&1 &";
    assert_eq!(run(env, "", &["sh", "-c", setup]), out("", 0));
    let file = served.dir.join("checkpoint");
    env.checkpoint(&mut File::create(&file).unwrap()).unwrap();
    let snapshot = env.snapshot().unwrap();
    let steps = [
        "cat /tmp/f; tail -1 /etc/passwd",
        "echo a > /tmp/p; sleep 1; echo b > /tmp/p; sleep 1; cat /tmp/out",
        "echo c >> /tmp/f; cat /tmp/f",
    ];
    let go_on = |env: &Env| steps.map(|step| run(env, "", &["sh", "-c", step]));
    let original = go_on(env);
    assert_eq!(original[1], out("a 100000\nb 100000\n", 0));

    let from_file = Served::restore(&served.dir, "file", &mut File::open(&file).unwrap());
    assert_eq!(go_on(&from_file.env), original);
    let (mut input, mut output) = UnixStream::pair().unwrap();
    let writer = thread::spawn(move || {
        snapshot.checkpoint(&mut output).unwrap();
        snapshot.stop().unwrap();
    });
    let from_pipe = Served::restore(&served.dir, "pipe", &mut input);
    writer.join().unwrap();
    assert_eq!(go_on(&from_pipe.env), original);

    from_file.stop();
    from_pipe.stop();
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// A copy that fails before it serves (here its socket's path is too long
/// to bind: the original's `env.sock` fits, a copy's 12-hex id doesn't)
/// leaves no journal, and the original goes on.
#[test]
fn a_failed_branch_leaves_no_journal() {
    // `<dir>/env.sock` 100 bytes, so `<dir>/<id>.sock` is 109: past the 107
    // a socket's path may have.
    let prefix = format!("/tmp/nook-env-{}-", process::id());
    let served = Served::start(&"x".repeat(100 - "/env.sock".len() - prefix.len()));
    let env = &served.env;
    assert_eq!(run(env, "", &["echo", "before"]), out("before\n", 0));
    let Err(err) = env.branch() else { panic!("the copy served") };
    assert!(err.to_string().contains("the branch failed"), "{err}");
    assert_eq!(run(env, "", &["echo", "after"]), out("after\n", 0));
    let entries = fs::read_dir(&served.dir).unwrap();
    let names: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(!names.iter().any(|n| n.starts_with("journal.")), "{names:?}");
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// A branch, a snapshot, or a checkpoint that fails before the fork
/// (here the journal it starts from is gone) fails to its caller alone:
/// the environment goes on.
#[test]
fn a_request_that_fails_leaves_the_environment() {
    let served = Served::start("gone");
    let env = &served.env;
    assert_eq!(run(env, "", &["echo", "before"]), out("before\n", 0));
    fs::remove_file(&served.record).unwrap();
    let Err(err) = env.branch() else { panic!("branched without its journal") };
    assert!(err.to_string().contains("the branch failed"), "{err}");
    assert!(env.snapshot().is_err());
    assert!(env.checkpoint(&mut Vec::new()).is_err());
    assert_eq!(run(env, "", &["echo", "after"]), out("after\n", 0));
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// A checkpoint cut short (its writer failed, or was killed) fails, though
/// bytes came: it lacks the stream's end.
#[test]
fn a_checkpoint_cut_short_fails() {
    let dir = PathBuf::from(format!("/tmp/nook-env-{}-cut", process::id()));
    fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("cut.snap");
    let listener = UnixListener::bind(&socket).unwrap();
    let writer = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client.read_to_end(&mut Vec::new()).unwrap();
        client.write_all(&checkpoint::END[..8]).unwrap(); // all but the end's last half
    });
    let err = Env { socket }.checkpoint(&mut Vec::new()).unwrap_err();
    assert!(err.to_string().contains("the checkpoint failed"), "{err}");
    writer.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

/// An environment of busybox served in this process, recorded, its
/// socket, journal, and logs in a directory of its own.
struct Served {
    env: Env,
    dir: PathBuf,
    record: String,
    serving: JoinHandle<()>,
    _one: Option<MutexGuard<'static, ()>>,
}

impl Served {
    fn start(name: &str) -> Served {
        let one = FORKING.lock().unwrap_or_else(PoisonError::into_inner);
        // Short: a socket's path has at most 107 bytes.
        let dir = PathBuf::from(format!("/tmp/nook-env-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let header = Header {
            image: reference("busybox"),
            run: Run {
                // Its own command ends at once; the environment lives on.
                cmd: host::env::command(NONCE, &["true".into()]),
                ..test_run(&[], &[&format!("PATH={DEFAULT_PATH}")], "/")
            },
        };
        Served { _one: Some(one), ..Served::serve(&dir, "env", header, None) }
    }

    /// An environment from the checkpoint `input`, `name` in `dir`.
    fn restore(dir: &Path, name: &str, input: &mut dyn Read) -> Served {
        let (header, len) = checkpoint::header(input).unwrap();
        checkpoint::journal(input, len).unwrap();
        let snapshot = checkpoint::read(input, &header, image(&header.image)).unwrap();
        Served::serve(dir, name, header, Some(snapshot))
    }

    /// Serve `name` in `dir`, a run of `header`: booted, or from `snapshot`.
    fn serve(dir: &Path, name: &str, header: Header, snapshot: Option<host::State>) -> Served {
        let socket = dir.join(format!("{name}.sock"));
        let record =
            dir.join(if name == "env" { "journal".into() } else { format!("{name}.journal") });
        let record = record.to_str().unwrap().to_owned();
        let listener = UnixListener::bind(&socket).unwrap();
        let pid = process::id();
        let serving = thread::spawn({
            let socket = socket.clone();
            let record = record.clone();
            move || {
                let log = File::create(socket.with_extension("log")).unwrap();
                let env = host::Live::new(Server::new(listener, socket, NONCE, Some(log)));
                let journal: Box<dyn Write> = Box::new(File::create(&record).unwrap());
                let host = Record::new(env, journal, &header).unwrap();
                let vm = match snapshot {
                    Some(snapshot) => snapshot.resume().unwrap(),
                    None => host::boot(image(&header.image), &header.run, true).unwrap(),
                };
                host::env::serve(vm, host, Some(record)).unwrap();
                if process::id() != pid {
                    unsafe { libc::_exit(0) }; // a copy: not back into the harness
                }
            }
        });
        Served { env: Env { socket }, dir: dir.to_owned(), record, serving, _one: None }
    }

    fn stop(self) {
        self.env.stop().unwrap();
        self.serving.join().unwrap();
    }
}

/// What a replay of the journal `file` (of busybox, as `Served::start`'s)
/// prints: the commands' output and the server's markers.
fn replay(file: &str) -> String {
    kernook_tests::replay(image(&reference("busybox")), &fs::read(file).unwrap(), true).0.output
}

/// A writer for both of a command's streams, into one buffer.
struct Both<'a>(&'a RefCell<Vec<u8>>);

impl Write for Both<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A command's output and errors, apart, and its exit code; its stdin
/// `stdin`.
fn streams(env: &Env, cwd: &str, argv: &[&str], stdin: &[u8]) -> (String, String, i32) {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = env.exec(cwd, &argv, stdin, &mut out, &mut err).unwrap();
    (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), code)
}

/// A command's output and exit code.
fn run(env: &Env, cwd: &str, argv: &[&str]) -> (String, i32) {
    let (out, _, code) = streams(env, cwd, argv, b"");
    (out, code)
}

fn out(s: &str, code: i32) -> (String, i32) {
    (s.to_string(), code)
}

/// A command's exit code, its stdin `stdin`, its output dropped.
fn run_with(env: &Env, cwd: &str, argv: &[&str], stdin: &[u8]) -> i32 {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    env.exec(cwd, &argv, stdin, &mut io::sink(), &mut io::sink()).unwrap()
}

/// A command's output, any bytes.
fn output(env: &Env, argv: &[&str]) -> Vec<u8> {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    env.exec("", &argv, b"", &mut out, &mut io::sink()).unwrap();
    out
}
