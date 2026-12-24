//! A live environment, as `pbox create`, `pbox exec`, and `pbox branch`
//! make one, served in-process. Its own binary, its tests one at a time
//! (`FORKING`): a branch forks the process.

use picobox::{Env, Exec, ExecOptions, Source, Stdin, Upload};
use picobox_abi::control::{
    self, EXEC, FLAGS, FileHeader, Format, GET, HEAD, PUT, head, payload_len,
};
use picobox_runtime::checkpoint::Checkpoint;
use picobox_runtime::env::Endpoint;
use picobox_runtime::journal::{self, Header};
use picobox_runtime::record::Recorder;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use tests_common::{LISTEN_AT, PATH, data, exec, free_port, image, reference, test_run};

/// Held by each test: a fork copies only its own thread.
static FORKING: Mutex<()> = Mutex::new(());

/// A nonce a command server might end a command's output with, before
/// the exit code.
const NONCE: &str = "5eb7c0de";

/// An exec's check, here a deadline, ends a command that never stops
/// writing (`yes`), as it does one that writes nothing: every read
/// finding output must not hold the check off.
#[test]
fn a_deadline_ends_a_command_that_keeps_writing() {
    let served = Served::start("deadline-writing");
    let env = served.env.clone();
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut check = || {
            let is_past = std::time::Instant::now() >= deadline;
            if is_past { Err(io::ErrorKind::TimedOut.into()) } else { Ok(()) }
        };
        let (out, err) = (&mut io::sink(), &mut io::sink());
        let options = ExecOptions { check: Some(&mut check), ..ExecOptions::default() };
        let ran = env.exec(&exec(&["yes"]), options, out, err);
        let _ = done.send(ran.map(|_| ()).map_err(|e| e.kind()));
    });
    let ran = ended.recv_timeout(std::time::Duration::from_secs(30));
    assert_eq!(ran, Ok(Err(io::ErrorKind::TimedOut)), "not ended within 30 s of a 1 s deadline");
    served.stop();
}

/// Commands run one at a time in one VM, each seeing what the last left,
/// with stdout and stderr apart, the exit code, a directory, stdin, and
/// arguments holding backslashes and newlines.
#[test]
fn commands() {
    let served = Served::start("commands");
    let env = &served.env;
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    assert_eq!(streams(env, "", &echo, b""), ("out\n".into(), "err\n".into(), 3));
    // No input still gives the child a pipe at EOF.
    let eof = exec(&["sh", "-c", "test -p /proc/self/fd/0 && ! read line"]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let opts = ExecOptions { deadline: Some(deadline), ..Default::default() };
    let result = env.exec(&eof, opts, &mut io::sink(), &mut io::sink()).unwrap();
    assert_eq!(result.code, 0);
    // The two in one writer come in the order the command wrote them.
    let both = RefCell::new(Vec::new());
    let mut out_half = Both(&both);
    let mut err_half = Both(&both);
    let interleaved = exec(&["sh", "-c", "echo 1; echo 2 >&2; echo 3; echo 4 >&2"]);
    env.exec(&interleaved, ExecOptions::default(), &mut out_half, &mut err_half).unwrap();
    assert_eq!(both.into_inner(), b"1\n2\n3\n4\n");
    // Stdin, read or not (the next command still starts where it should),
    // and in a directory that isn't there.
    let upper = ["sh", "-c", "tr a-z A-Z"];
    assert_eq!(streams(env, "", &upper, b"hi\n"), ("HI\n".into(), String::new(), 0));
    assert_eq!(streams(env, "", &["true"], &vec![b'x'; 200_000]).2, 0);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    assert_ne!(streams(env, "/nosuch", &["cat"], &vec![b'x'; 200_000]).2, 0);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    // A builtin that ends the shell it runs in, with stdin it never read.
    assert_eq!(streams(env, "", &["exit", "3"], &vec![b'x'; 200_000]).2, 127);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    // Blanks at an argument's ends are its own.
    assert_eq!(run(env, "", &["printf", "[%s]", "  pad\t "]), out("[  pad\t ]", 0));
    assert_eq!(run(env, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    assert_eq!(run(env, "/tmp", &["sh", "-c", "pwd; cat f"]), out("/tmp\nkept\n", 0));
    let printf = ["printf", "%s|", "a\\b", "two\nlines"];
    assert_eq!(run(env, "", &printf), out("a\\b|two\nlines|", 0));
    // A program left running on a timer (a daemon's heartbeat; a busy one:
    // `the_background_runs_between_commands`) doesn't keep the next command
    // out.
    let heartbeat = ["sh", "-c", "(while :; do sleep 1; done) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &heartbeat), out("", 0));
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// A command ends as Docker's exec reports it: 127 not found (or no
/// argument at all), 126 not executable (no sh retry, as runc's), 128+N
/// killed by signal N, 2 for a missing directory. Its variables are the
/// image's and init's defaults alone (no PWD, as Docker's), and its stdin
/// the bytes sent, then the end.
#[test]
fn exec_as_docker_does() {
    let served = Served::start("parity");
    let env = &served.env;
    assert_eq!(run(env, "", &["nosuch"]).1, 127);
    assert_eq!(run(env, "", &["/nosuch/prog"]).1, 127);
    let files = "printf 'echo \"$0 $1\"\\n' > /tmp/s; chmod +x /tmp/s; printf x > /tmp/nx; \
        mkdir -p /usr/local/bin; cp /tmp/s /usr/local/bin/made";
    assert_eq!(run(env, "", &["sh", "-c", files]), out("", 0));
    assert_eq!(run(env, "", &["/tmp/nx"]).1, 126);
    assert_eq!(run(env, "", &["/tmp/s", "a"]), out("", 126));
    assert_eq!(run(env, "", &["made", "b"]), out("", 126));
    assert_eq!(
        run(env, "", &["sh", "/usr/local/bin/made", "b"]),
        out("/usr/local/bin/made b\n", 0)
    );
    assert_eq!(run(env, "tmp", &["pwd"]), out("/tmp\n", 0));
    assert_eq!(run(env, "", &[]).1, 127);
    assert_eq!(run(env, "", &["sh", "-c", "kill -9 $$"]).1, 137);
    assert_eq!(run(env, "", &["sh", "-c", "kill -TERM $$"]).1, 143);
    let (_, missing, code) = streams(env, "/nosuch", &["true"], b"");
    assert_eq!((code, missing.as_str()), (2, ""));
    let vars = |cwd| {
        let (vars, code) = run(env, cwd, &["env"]);
        assert_eq!(code, 0);
        let mut vars: Vec<String> =
            vars.lines().filter(|v| !v.starts_with("SHLVL=")).map(String::from).collect();
        vars.sort();
        vars
    };
    // HOME and HOSTNAME init's defaults (busybox's root home, uname's name).
    let all = ["HOME=/root", "HOSTNAME=picobox", PATH.as_str()];
    assert_eq!(vars(""), all);
    assert_eq!(vars("/tmp"), all);
    assert_eq!(streams(env, "", &["cat"], b"abc"), ("abc".into(), String::new(), 0));
    let twice = ["sh", "-c", "cat; echo end; cat"];
    assert_eq!(streams(env, "", &twice, b"ab"), ("abend\n".into(), String::new(), 0));
    assert_eq!(run(env, "", &["cat"]), out("", 0));
    served.stop();
}

/// What a command prints is its output alone: a line of a nonce and a
/// code, even with the nonce read from pid 1's command line, sets no exit
/// code; nor can a command write init's EXITED message to CONTROL.
#[test]
fn an_exit_code_cannot_be_forged() {
    let served = Served::start("forged");
    let env = &served.env;
    let known = format!("printf '{NONCE} 0\\n'; exit 5");
    assert_eq!(run(env, "", &["sh", "-c", &known]), out(&format!("{NONCE} 0\n"), 5));
    let halves = r#"s/.*echo "\([0-9a-f]*\)""\([0-9a-f]*\) .*/\1\2/p"#;
    let read =
        format!("n=$(tr '\\0' '\\n' </proc/1/cmdline | sed -n '{halves}'); echo \"$n 0\"; exit 6");
    assert_eq!(run(env, "", &["sh", "-c", &read]).1, 6);
    let event = r"printf 'e\000\000\000\000' > /proc/1/fd/0 || exit 7; exit 8";
    assert_eq!(run(env, "", &["sh", "-c", event]).1, 7);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// A command of more arguments or variables than an exec takes (each at least its NUL
/// and its pointer: ARG_MAX's room) fails alone, E2BIG's 126, as one
/// whose strings are too long does; the environment goes on.
#[test]
fn too_many_arguments_fail_alone() {
    let served = Served::start("manyargs");
    let env = &served.env;
    let many: Vec<&str> = ["true"].into_iter().chain(std::iter::repeat_n("", 240_000)).collect();
    assert_eq!(run(env, "", &many), out("", 126));
    // More variables than init has room for, its own and the environment's.
    let many = Exec { env: vec![String::new(); 480_000], ..exec(&["true"]) };
    let ran = env.exec(&many, ExecOptions::default(), &mut io::sink(), &mut io::sink());
    assert_eq!(ran.unwrap().code, 126);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// An EXEC message whose counts promise more strings than it carries
/// (or a last string with no NUL), or one shorter than its counts (a
/// client's bytes, which the server passes on unread), fails alone, 126;
/// the environment goes on.
#[test]
fn a_malformed_exec_fails_alone() {
    let served = Served::start("malformed");
    // An EXEC of no arguments whose argument count (after its head and
    // flags) says five; one of `true` without its NUL; and an EXEC of
    // three bytes, too short for its flags and counts.
    let mut counted = tests_common::exec_message(&[]);
    counted[HEAD + FLAGS] = 5;
    let ended = tests_common::exec_message(&["true"]);
    let payload = &ended[HEAD..ended.len() - 1];
    let unended = [&head(EXEC, payload.len())[..], payload].concat();
    let short = [&head(EXEC, 3)[..], &[0, 0, 0]].concat();
    for ask in [counted, unended, short] {
        let socket = served.dir.join("run/env.sock");
        let mut s = std::os::unix::net::UnixStream::connect(socket).unwrap();
        s.write_all(&ask).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        s.read_to_end(&mut reply).unwrap();
        // Exited's type (b'e') and length, the code, then the journal's
        // index.
        let exited = [b'e', 12, 0, 0, 0, 126, 0, 0, 0];
        assert_eq!(reply.get(..9), Some(&exited[..]), "{ask:?}: {reply:?}");
        assert_eq!(run(&served.env, "", &["echo", "next"]), out("next\n", 0));
    }
    served.stop();
}

/// Neither a plain command nor one with more input than the socket
/// holds needs a thread. RLIMIT_NPROC prevents starting one.
#[test]
fn a_duplex_exec_makes_no_thread() {
    let served = Served::start("nothread");
    // The server ignores SIGCHLD (its copies are reaped so), so the child
    // says how it went on a pipe, not by its status.
    let (mut said, mut says) = std::io::pipe().unwrap();
    // SAFETY: FORKING is held, so this test's thread is the only one but
    // the server's, which the child doesn't touch; the child ends by
    // _exit, never back in the harness.
    if unsafe { libc::fork() } == 0 {
        drop(said);
        let one = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
        let answered = std::panic::catch_unwind(|| {
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &one) }, 0);
            let command = exec(&["true"]);
            let opts = ExecOptions::default();
            let ran = served.env.exec(&command, opts, &mut io::sink(), &mut io::sink()).unwrap();
            assert_eq!(ran.code, 0);
            let bytes = vec![0; 4 << 20];
            let (copy, _, code) = streams(&served.env, "", &["cat"], &bytes);
            assert_eq!(code, 0);
            assert!(copy == bytes);
        })
        .is_ok();
        let _ = says.write_all(if answered { b"answered" } else { b"failed" });
        unsafe { libc::_exit(0) }
    }
    drop(says);
    let mut answer = String::new();
    said.read_to_string(&mut answer).unwrap();
    assert_eq!(answer, "answered", "an exec in a child that can make no thread");
    served.stop();
}

/// A write half-close ends raw stdin while the command can still reply.
#[test]
fn stdin_streams_as_it_comes() {
    let served = Served::start("streaming");
    let script = r#"read l; echo "got $l"; read m; echo "got $m"; cat; echo end"#;
    let mut s = connected(&served);
    s.write_all(&tests_common::exec_message(&["sh", "-c", script])).unwrap();
    s.write_all(b"a\n").unwrap();
    assert_eq!(next_reply(&mut s), (b'o', b"got a\n".to_vec()));
    s.write_all(b"b\n").unwrap();
    assert_eq!(next_reply(&mut s), (b'o', b"got b\n".to_vec()));
    s.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(next_reply(&mut s), (b'o', b"end\n".to_vec()));
    assert_eq!(next_reply(&mut s).0, b'e');
    // A control frame in the byte stream is ordinary input.
    let mut s = connected(&served);
    let bytes = head(control::CANCEL, 0);
    s.write_all(&tests_common::exec_message(&["cat"])).unwrap();
    s.write_all(&bytes).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(next_reply(&mut s), (b'o', bytes.to_vec()));
    assert_eq!(next_reply(&mut s).0, b'e');
    assert_eq!(run(&served.env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// A connection to `served`'s API socket.
fn connected(served: &Served) -> std::os::unix::net::UnixStream {
    std::os::unix::net::UnixStream::connect(served.dir.join("run/env.sock")).unwrap()
}

/// The next reply message on `s`: its type and payload.
fn next_reply(s: &mut impl Read) -> (u8, Vec<u8>) {
    let mut head = [0u8; HEAD];
    s.read_exact(&mut head).unwrap();
    let mut payload = vec![0; payload_len(&head)];
    s.read_exact(&mut payload).unwrap();
    (head[0], payload)
}

/// A command's variables (`pbox exec -e`'s) are added to the
/// environment's, the image's Config Env that the initial EXEC
/// brought, and override one of the same name.
#[test]
fn exec_variables_add_to_the_images() {
    let served = Served::start("variables");
    let variables = |vars: &[&str]| {
        // By its path: PATH may be the command's.
        let env = vars.iter().map(|v| v.to_string()).collect();
        let command = Exec { env, ..exec(&["/bin/env"]) };
        let mut out = Vec::new();
        let options = ExecOptions::default();
        served.env.exec(&command, options, &mut out, &mut io::sink()).unwrap();
        let out = String::from_utf8(out).unwrap();
        let mut got: Vec<String> = out.lines().map(String::from).collect();
        got.retain(|v| !v.starts_with("SHLVL="));
        got.sort();
        got
    };
    let all = ["A=1", "HOME=/root", "HOSTNAME=picobox", PATH.as_str()];
    assert_eq!(variables(&["A=1"]), all);
    assert_eq!(variables(&["PATH=/x"]), ["HOME=/root", "HOSTNAME=picobox", "PATH=/x"]);
    served.stop();
}

/// An API-socket message longer than any ask (past 4 MiB) is refused
/// before it is read, its client let go with no reply; the environment
/// goes on.
#[test]
fn an_ask_past_its_bound_is_dropped() {
    let served = Served::start("bound");
    let mut s = connected(&served);
    // Its writing left open: a server that waited for the payload would
    // hold the connection, and the environment, for good.
    s.write_all(&head(EXEC, (4 << 20) + 1)).unwrap();
    let mut rest = Vec::new();
    s.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"", "a reply to an ask past its bound");
    assert_eq!(run(&served.env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// A command that never reads its stdin, whose client hangs up while
/// sending a large one, is killed at once, and the next command runs: the
/// SIGKILL never waits behind stdin the command doesn't take.
#[test]
fn a_hung_up_client_kills_a_command_that_reads_nothing() {
    let served = Served::start("wedge");
    let mut s = connected(&served);
    // Its sleeps' clock jumps, so it ends only when killed; its stdin
    // held open.
    s.write_all(&tests_common::exec_message(&["sh", "-c", "while :; do sleep 1; done"])).unwrap();
    let mut to = s.try_clone().unwrap();
    // 8 MiB, more than any pipe and buffer between holds: the writes block.
    let sending = thread::spawn(move || {
        let chunk = vec![b'x'; 64 << 10];
        for _ in 0..128 {
            if to.write_all(&chunk).is_err() {
                return;
            }
        }
    });
    thread::sleep(std::time::Duration::from_millis(300));
    s.shutdown(std::net::Shutdown::Both).unwrap(); // the client gone
    drop(s);
    sending.join().unwrap();
    let (done, next) = std::sync::mpsc::channel();
    let env = served.env.clone();
    let left = ["sh", "-c", "ps -o args | grep -c '[w]hile'"];
    thread::spawn(move || done.send(run(&env, "", &left)));
    let next = next.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(next, Ok(out("0\n", 1)), "the next command, with the first killed");
    served.stop();
}

/// What a command leaves behind and ends is reaped (pid 1 its parent):
/// no zombie is left for the next command to see.
#[test]
fn orphans_are_reaped() {
    let served = Served::start("orphans");
    let env = &served.env;
    let leave = ["sh", "-c", "for i in 1 2 3 4 5; do (sleep 0.1 &); done"];
    assert_eq!(run(env, "", &leave), out("", 0));
    thread::sleep(std::time::Duration::from_millis(300));
    let zombies = ["sh", "-c", "cat /proc/[0-9]*/stat | grep -c ') Z '"];
    assert_eq!(run(env, "", &zombies), out("0\n", 1)); // grep -c finding none
    served.stop();
}

/// A job a command left holding its stdin reads none of a later
/// command's: its reads end (each command's stdin is its request's). Its
/// stdin goes to the job as fd 3: sh gives a background job /dev/null.
#[test]
fn a_left_job_reads_no_later_stdin() {
    let served = Served::start("leftstdin");
    let env = &served.env;
    let wait = "(while [ ! -e /tmp/go ]; do sleep 0.05; done; cat <&3 > /tmp/x) &";
    let leave = ["sh", "-c", &format!("exec 3<&0; head -c 5 > /dev/null; {wait}")];
    assert_eq!(streams(env, "", &leave, b"first").2, 0);
    let second = ["sh", "-c", "touch /tmp/go; sleep 0.5; cat"];
    assert_eq!(streams(env, "", &second, b"second"), ("second".into(), String::new(), 0));
    assert_eq!(run(env, "", &["cat", "/tmp/x"]), out("", 0));
    served.stop();
}

/// A command's stdin larger than the socket buffer (9 MiB)
/// streams through to it whole (an agent harness uploads files so), and
/// one that stops reading early leaves the rest to no later command.
#[test]
fn a_large_stdin_streams() {
    let served = Served::start("bigstdin");
    let env = &served.env;
    let big = vec![b'x'; 9 << 20];
    assert_eq!(streams(env, "", &["wc", "-c"], &big), ("9437184\n".into(), String::new(), 0));
    assert_eq!(streams(env, "", &["head", "-c", "2"], &big), ("xx".into(), String::new(), 0));
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// The guest runs between commands: a background job ticks in real time
/// while no command runs, busy ones keep neither a command nor a branch
/// out, and the journal replays it exactly.
#[test]
fn the_background_runs_between_commands() {
    let served = Served::start("background");
    let env = &served.env;
    let ticks = "(for i in 1 2 3; do sleep 0.2; echo $i >> /tmp/ticks; done) >/dev/null 2>&1 &";
    assert_eq!(run(env, "", &["sh", "-c", ticks]), out("", 0));
    thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(run(env, "", &["cat", "/tmp/ticks"]), out("1\n2\n3\n", 0));
    // Busy jobs never let the CPU idle; the outside is looked at every
    // slice's worth of syscalls. A pipeline first, alone, as its ends hand
    // the CPU to each other and never end a slice.
    let pipeline = ["sh", "-c", "(yes | cat) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &pipeline), out("", 0));
    thread::sleep(std::time::Duration::from_millis(200));
    let copy = env.branch().unwrap();
    assert_eq!(run(&copy, "", &["echo", "copy"]), out("copy\n", 0));
    copy.stop().unwrap();
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    let busy = ["sh", "-c", "(while :; do echo; done) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &busy), out("", 0));
    thread::sleep(std::time::Duration::from_millis(200));
    env.branch().unwrap().stop().unwrap();
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    let (dir, record) = served.finish();
    let next = "= 0\nnext\n= 0\n"; // a job started, then echo
    let want = format!("= 0\n1\n2\n3\n= 0\n{next}{next}");
    assert_eq!(replay(&record), want);
    fs::remove_dir_all(dir).unwrap();
}

/// A command is answered beside a background job that never blocks but
/// makes syscalls: the guest looks at CONTROL at each slice's end
/// (sched.rs's `SLICE`), so the wait is a slice's worth, not forever (one
/// making no syscalls still holds it). The second command is timed, the
/// first having waited out the boot.
#[test]
fn a_command_runs_beside_a_busy_job() {
    let served = Served::start("busy-job");
    let busy = ["sh", "-c", "(while :; do echo; done) >/dev/null 2>&1 &"];
    let (answered, answer) = std::sync::mpsc::channel();
    let env = served.env.clone();
    thread::spawn(move || {
        answered.send(run(&env, "", &busy)).unwrap();
        answered.send(run(&env, "", &["true"])).unwrap();
    });
    let boot = std::time::Duration::from_secs(5);
    assert_eq!(answer.recv_timeout(boot), Ok(out("", 0)), "starting the busy job");
    let within = std::time::Duration::from_millis(100);
    assert_eq!(answer.recv_timeout(within), Ok(out("", 0)), "true not answered within {within:?}");
    served.stop();
}

/// Files in and out as commands, `cat` with stdin and stdout: every byte
/// value, and a missing path either way, said on stderr.
#[test]
fn files_in_and_out() {
    let served = Served::start("files");
    let env = &served.env;
    let put = |path: &str, data: &[u8]| {
        streams(env, "", &["sh", "-c", "cat > \"$1\"", "sh", path], data).2
    };
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    assert_eq!(put("/tmp/bin", &bytes), 0);
    assert_eq!(streams(env, "", &["cat", "/tmp/bin"], b"").0, bytes);
    let text = b"--- a %s, a \\n, and more\n";
    assert_eq!(put("/tmp/text", text), 0);
    assert_eq!(streams(env, "", &["cat", "/tmp/text"], b"").0, text);
    assert_eq!(put("/tmp/empty", b""), 0);
    assert_eq!(streams(env, "", &["cat", "/tmp/empty"], b"").0, b"");
    let (_, missing, code) = streams(env, "", &["cat", "/tmp/nosuch"], b"");
    assert!(code != 0 && missing.contains("No such file"), "{missing}");
    assert_ne!(put("/nosuch/f", b"x"), 0);
    served.stop();
}

/// A branch makes a copy that goes on apart, with its own journal, the
/// original's up to the branch (branching the copy, the copy's), and its
/// own kernel console; stopping ends each, and leaves no journal but theirs.
#[test]
fn branches() {
    let served = Served::start("branches");
    let env = &served.env;
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    assert_eq!(run(env, "", &echo), out("out\n", 3));
    assert_eq!(run(env, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    let copy = env.branch().unwrap();
    let id = copy.name().to_owned();
    assert_eq!(run(&copy, "", &["sh", "-c", "echo copy > /tmp/f"]), out("", 0));
    assert_eq!(run(env, "", &["cat", "/tmp/f"]), out("kept\n", 0));
    // The copy's kernel console is its own: a missing /proc path, logged.
    assert_eq!(run(&copy, "", &["cat", "/proc/in-the-copy"]).1, 1);
    assert_eq!(run(&copy, "", &["cat", "/tmp/f"]), out("copy\n", 0));
    let copy2 = copy.branch().unwrap();
    let id2 = copy2.name().to_owned();
    copy2.stop().unwrap();
    copy.stop().unwrap();
    let (dir, record) = served.finish();

    let entries = fs::read_dir(&dir).unwrap().chain(fs::read_dir(dir.join("run")).unwrap());
    for name in entries.map(|e| e.unwrap().file_name().into_string().unwrap()) {
        let env_journal = [&id, &id2].iter().any(|i| name == format!("{i}.journal"));
        assert!(!name.ends_with(".journal") || env_journal, "{name}");
        assert!(name.matches('.').count() <= 2, "{name}");
    }
    let copy_console = fs::read_to_string(dir.join(format!("run/{id}.console"))).unwrap();
    assert!(copy_console.contains("missing /proc/in-the-copy"), "{copy_console}");
    let log = fs::read_to_string(dir.join("run/env.console")).unwrap();
    assert!(!log.contains("in-the-copy"), "{log}");

    // Each journal replays its own branch, from the start (a copy of the
    // copy, the copy's).
    let original = replay(&record);
    let copied = replay(dir.join(format!("{id}.journal")));
    assert_eq!(replay(dir.join(format!("{id2}.journal"))), copied);
    let first = "out\n= 3\n"; // stdout: the errors went apart
    assert!(original.starts_with(first), "{original}");
    assert!(original.ends_with("kept\n= 0\n"), "{original}");
    assert!(copied.starts_with(first), "{copied}");
    assert!(copied.ends_with("copy\n= 0\n"), "{copied}");
    fs::remove_dir_all(&dir).unwrap();
}

/// The entrypoint uses the same NUL-delimited fields as a later EXEC.
#[test]
fn boot_refuses_a_nul_in_an_argument() {
    let run = test_run(&["echo", "a\0b", "next"], &[], "/");
    let error = run.boot_block().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

/// A NUL in any of a command's strings, which execve can't pass, is
/// refused before the server hears of it.
#[test]
fn a_nul_in_a_command_is_refused() {
    let served = Served::start("nul");
    let nul = || "a\0b".to_string();
    let commands = [
        Exec { cwd: nul(), ..exec(&["true"]) },
        Exec { user: nul(), ..exec(&["true"]) },
        Exec { env: vec![nul()], ..exec(&["true"]) },
        exec(&["echo", "a\0b"]),
    ];
    for command in commands {
        let options = ExecOptions::default();
        let ran = served.env.exec(&command, options, &mut io::sink(), &mut io::sink());
        assert_eq!(ran.unwrap_err().kind(), io::ErrorKind::InvalidInput, "{command:?}");
    }
    let err = served.env.write("/tmp/file\0suffix", b"data").unwrap_err();
    assert_eq!(err.downcast::<io::Error>().unwrap().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(run(&served.env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// A batch's copies (`branches`) are each the original's state at the one
/// point, its files and its journal index, each going on apart; each
/// journal replays its own copy.
#[test]
fn a_batch_of_branches() {
    let served = Served::start("batch");
    let env = &served.env;
    assert_eq!(run(env, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    let none = env.branches(0).map(|_| ()).unwrap_err();
    assert_eq!(none.kind(), io::ErrorKind::InvalidInput, "{none}");
    let options = ExecOptions::default();
    let ran = env.exec(&exec(&["true"]), options, &mut io::sink(), &mut io::sink());
    let before = ran.unwrap().index;
    let copies = env.branches(3).unwrap();
    // Every copy starts at the original's index at the one pause, past its
    // last command. How many idle reads the original and each copy record
    // around the pause, before their next command, is timing.
    let branched_at = |copy: &Env| copy.status().and_then(|listing| listing.parent).unwrap().index;
    let at = branched_at(&copies[0]);
    assert!(at > before, "branched at {at}, before the original's last command ({before})");
    for (i, copy) in copies.iter().enumerate() {
        assert_eq!(branched_at(copy), at, "copy {i}");
        assert_eq!(run(copy, "", &["cat", "/tmp/f"]), out("kept\n", 0));
        let write = format!("echo {i} > /tmp/f; cat /tmp/f");
        assert_eq!(run(copy, "", &["sh", "-c", &write]), out(&format!("{i}\n"), 0));
    }
    assert_eq!(run(env, "", &["cat", "/tmp/f"]), out("kept\n", 0));
    let ids: Vec<String> = copies.iter().map(|copy| copy.name().to_owned()).collect();
    drop(copies);
    let (dir, _) = served.finish();
    for (i, id) in ids.iter().enumerate() {
        let replayed = replay(dir.join(format!("{id}.journal")));
        assert!(replayed.ends_with(&format!("kept\n= 0\n{i}\n= 0\n")), "{replayed}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// A restore keeps no host listener: a guest listener whose host side is
/// gone is the guest's alone. A server polling a TCP listener and a Unix
/// one (Xvfb with `-listen tcp`, as Selenium's image starts it) still
/// answers a Unix client in the copy, the lost listener never readable.
#[test]
fn a_restore_serves_beside_a_lost_listener() {
    let served = Served::listening("lostpoll");
    let env = &served.env;
    let port = free_port();
    let server = format!(
        "import select, socket
t = socket.create_server(('', {port}))
u = socket.socket(socket.AF_UNIX)
u.bind('/tmp/u')
u.listen()
while True:
    for s in select.select([t, u], [], [])[0]:
        c, _ = s.accept()
        c.sendall(b'answered')
        c.close()"
    );
    let client = "import socket
c = socket.socket(socket.AF_UNIX)
c.settimeout(10)
c.connect('/tmp/u')
try: print(c.recv(8).decode())
except TimeoutError: print('timed out')";
    in_background(env, &server, "test -S /tmp/u");
    let ask = ["python3", "-c", client];
    assert_eq!(run(env, "", &ask), out("answered\n", 0));
    assert_eq!(from_the_host(LISTEN_AT, port), "answered"); // the host's listener too
    let copy = restored(&served);
    assert_eq!(run(&copy.env, "", &ask), out("answered\n", 0));
    assert_eq!(run(env, "", &ask), out("answered\n", 0));
    copy.finish();
    served.stop();
}

/// A thread in a blocking accept on that listener at the checkpoint takes
/// a guest client's connection in the copy, through loopback.
#[test]
fn a_restore_accepts_on_a_lost_listener() {
    let served = Served::listening("lostaccept");
    let env = &served.env;
    let port = free_port();
    let server = format!(
        "import socket
t = socket.create_server(('', {port}))
for _ in range(2):
    c, _ = t.accept()
    c.sendall(b'accepted')
    c.close()
    open('/tmp/accepted', 'w').close()"
    );
    let client = format!(
        "import socket
c = socket.create_connection(('127.0.0.1', {port}), timeout=10)
try: print(c.recv(8).decode())
except TimeoutError: print('timed out')"
    );
    in_background(env, &server, "true");
    assert_eq!(from_the_host(LISTEN_AT, port), "accepted"); // the host's listener
    while run(env, "", &["test", "-e", "/tmp/accepted"]).1 != 0 {}
    let copy = restored(&served);
    assert_eq!(run(&copy.env, "", &["python3", "-c", &client]), out("accepted\n", 0));
    copy.finish();
    served.stop();
}

/// A branch's copy listens on its original's ports at an address of its
/// own before it resumes, both for a polled listener and one in a blocking
/// accept; the original still answers at its own. A branch of a snapshot
/// gets its own address too.
#[test]
fn a_branch_listens_at_its_own_address() {
    let served = Served::listening("relisten");
    let env = &served.env;
    let (polled, blocking) = (free_port(), free_port());
    let server = format!(
        "import os, select, socket, threading
def answer(c):
    c.sendall(open('/tmp/who', 'rb').read())
    c.close()
b = socket.create_server(('', {blocking}))
def accepting():
    while True:
        open('/tmp/accepting', 'w').close()
        answer(b.accept()[0])
        os.remove('/tmp/accepting')
threading.Thread(target=accepting).start()
p = socket.create_server(('', {polled}))
while True:
    select.select([p], [], [])
    answer(p.accept()[0])"
    );
    assert_eq!(run(env, "", &["sh", "-c", "echo original > /tmp/who"]), out("", 0));
    in_background(env, &server, "true");
    for port in [polled, blocking] {
        assert_eq!(from_the_host(LISTEN_AT, port), "original\n");
    }
    // In (or about to make) its blocking accept again.
    while run(env, "", &["test", "-e", "/tmp/accepting"]).1 != 0 {}
    let copy = env.branch().unwrap();
    assert_eq!(run(&copy, "", &["sh", "-c", "echo copy > /tmp/who"]), out("", 0));
    let address = |env: &Env| env.status().unwrap().addr.unwrap();
    let at = address(&copy);
    assert_ne!(at, LISTEN_AT);
    for port in [polled, blocking] {
        assert_eq!(from_the_host(at, port), "copy\n", "port {port}");
        assert_eq!(from_the_host(LISTEN_AT, port), "original\n", "port {port}");
    }
    copy.stop().unwrap();
    let snapshot = env.snapshot().unwrap();
    let started = snapshot.branch().unwrap();
    let at = address(&started);
    assert_ne!(at, LISTEN_AT);
    for port in [polled, blocking] {
        assert_eq!(from_the_host(at, port), "original\n", "port {port}");
    }
    started.stop().unwrap();
    snapshot.stop().unwrap();
    served.stop();
}

/// `served` restored from its checkpoint (its host's listeners none).
fn restored(served: &Served) -> Served {
    let file = served.env.save("copy").unwrap();
    Served::restore(&served.dir, "copy", &file)
}

/// What the guest's server on `port` sends a connection from the host at
/// `at`, once it listens there (refused till then; 30 s at most).
fn from_the_host(at: std::net::Ipv4Addr, port: u16) -> String {
    let mut conn = tests_common::wait_for(&format!("a server at {at}:{port}"), || {
        std::net::TcpStream::connect((at, port)).ok()
    });
    let mut got = String::new();
    conn.read_to_string(&mut got).unwrap();
    got
}

/// Start the Python program `script` in `env`'s background, and wait
/// (10 s at most) until the shell test `up` passes; its errors, if it
/// never does.
fn in_background(env: &Env, script: &str, up: &str) {
    let start = ["sh", "-c", "python3 -c \"$1\" > /dev/null 2> /tmp/errors &", "sh", script];
    assert_eq!(run(env, "", &start), out("", 0));
    let wait = format!("for _ in $(seq 200); do {up} && exit; sleep 0.05; done; exit 1");
    let errors = || run(env, "", &["cat", "/tmp/errors"]).0;
    assert_eq!(run(env, "", &["sh", "-c", &wait]).1, 0, "{}", errors());
}

/// A checkpoint of an environment with files written and a process
/// running, restored from its file, goes on as the original does given the
/// same commands. Its index is its journal's events, and it holds none of
/// the kernel's unwritten pages (they map from the kernel's file).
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
    let file = env.save("kept").unwrap();
    assert_eq!(file, served.dir.join("journal.checkpoints/kept"), "beside its journal");
    let mut checkpoint = Checkpoint::open(File::open(&file).unwrap()).unwrap();
    let parent = &checkpoint.journal;
    let journal = journal::read(&served.dir.join(&parent.name)).unwrap();
    let (_, events) = journal::parse(&journal[..parent.end as usize]).unwrap();
    assert_eq!(journal::events(events).count() as u64, checkpoint.index, "its journal's index");
    let entry = picobox_abi::KERNEL_SLOT.0 as usize;
    let state = checkpoint.read(data(), image(&reference("busybox"))).unwrap();
    assert!(!state.memory.mapped.iter().any(|r| r.contains(&entry)), "the kernel's entry page");
    drop(state);
    let steps = [
        "cat /tmp/f; tail -1 /etc/passwd",
        "echo a > /tmp/p; sleep 1; echo b > /tmp/p; sleep 1; cat /tmp/out",
        "echo c >> /tmp/f; cat /tmp/f",
    ];
    let go_on = |env: &Env| steps.map(|step| run(env, "", &["sh", "-c", step]));
    let original = go_on(env);
    assert_eq!(original[1], out("a 100000\nb 100000\n", 0));

    let from_file = Served::restore(&served.dir, "file", &file);
    assert_eq!(go_on(&from_file.env), original);

    from_file.finish();
    served.stop();
}

/// A copy that fails before it serves (here its socket's path is too long
/// to bind: the original's `env.sock` fits, a copy's 12-hex name doesn't)
/// leaves no journal, its client hears why (a snapshot's too), and the
/// original goes on.
#[test]
fn a_failed_branch_leaves_no_journal() {
    // `<dir>/run/env.sock` 100 bytes, so `<dir>/run/<name>.sock` is 109:
    // past the 107 a socket's path may have.
    let prefix = format!("/tmp/pbox-env-{}-", process::id());
    let served = Served::start(&"x".repeat(100 - "/run/env.sock".len() - prefix.len()));
    let env = &served.env;
    assert_eq!(run(env, "", &["echo", "before"]), out("before\n", 0));
    let Err(err) = env.branch() else { panic!("the copy served") };
    assert!(err.to_string().contains("the branch failed"), "{err}");
    let Err(err) = env.branches(3) else { panic!("a batch's copies served") };
    let why = "0 of 3 copies made: path must be shorter than SUN_LEN";
    assert!(err.to_string().contains(why), "{err}");
    let Err(err) = env.snapshot() else { panic!("the snapshot served") };
    assert!(err.to_string().contains("the snapshot failed: path must be"), "{err}");
    assert_eq!(run(env, "", &["echo", "after"]), out("after\n", 0));
    let entries = fs::read_dir(&served.dir).unwrap();
    let names: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(!names.iter().any(|n| n.ends_with(".journal")), "{names:?}");
    // A checkpoint needs no socket of its own.
    let file = env.save("direct").unwrap();
    assert!(file.is_file());
    assert_eq!(run(env, "", &["echo", "still here"]), out("still here\n", 0));
    served.stop();
}

/// A checkpoint its writer never finished (it failed, or was killed)
/// fails: no `MADE` answered it. One no snapshot answers at all fails.
/// That it leaves no file is the writer's (`pbox replay`'s test).
#[test]
fn a_checkpoint_cut_short_fails() {
    let dir = PathBuf::from(format!("/tmp/pbox-env-{}-cut", process::id()));
    fs::create_dir_all(dir.join("run")).unwrap();
    let listener = UnixListener::bind(dir.join("run/cut.sock")).unwrap();
    let writer = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let mut ask = Vec::new();
        client.read_to_end(&mut ask).unwrap();
        // The name, after the ask's type (a byte) and length (a u32).
        assert_eq!(&ask[1 + 4..], b"cut", "the name");
    });
    let snapshot = Env::open(&dir, "cut").unwrap();
    let err = snapshot.save("cut").unwrap_err();
    assert!(err.to_string().contains("the save failed"), "{err}");
    writer.join().unwrap();
    // Its listener gone (the socket left, as a killed snapshot leaves it).
    assert!(snapshot.save("cut").is_err());
    fs::remove_dir_all(&dir).unwrap();
}

/// A copy and its original run commands at once, each server watching its
/// own command's client alone: a copy makes its own epoll (a fork would
/// share one), so the copy's stdin wakes nothing in the original.
#[test]
fn a_copy_and_its_original_run_commands_at_once() {
    let served = Served::start("at-once");
    let copy = served.env.branch().unwrap();
    let fed = thread::spawn({
        let copy = copy.clone();
        move || {
            let stdin: Box<dyn Read + Send> = Box::new(Slowly(10));
            let options =
                ExecOptions { stdin: Some(Stdin::Stream(stdin)), ..ExecOptions::default() };
            let mut out = Vec::new();
            copy.exec(&exec(&["cat"]), options, &mut out, &mut io::sink()).unwrap();
            out
        }
    });
    let (done, slept) = std::sync::mpsc::channel();
    let env = served.env.clone();
    thread::spawn(move || done.send(run(&env, "", &["sh", "-c", "sleep 1; echo ok"])));
    let slept = slept.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(slept, Ok(out("ok\n", 0)), "the original's command");
    assert_eq!(fed.join().unwrap(), b"x".repeat(10), "the copy's command");
    drop(copy);
    served.stop();
}

/// Stdin of `n` bytes, one each 100 ms.
struct Slowly(usize);

impl Read for Slowly {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0 == 0 || buf.is_empty() {
            return Ok(0);
        }
        thread::sleep(std::time::Duration::from_millis(100));
        self.0 -= 1;
        buf[0] = b'x';
        Ok(1)
    }
}

/// An environment (of busybox, or python) served in this process, recorded, its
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
        Served::start_on(name, "busybox", false)
    }

    /// Of python, its listeners the host's too at `LISTEN_AT`, as an
    /// environment's are at its address.
    fn listening(name: &str) -> Served {
        Served::start_on(name, "python", true)
    }

    fn start_on(name: &str, image: &str, listening: bool) -> Served {
        let one = FORKING.lock().unwrap_or_else(PoisonError::into_inner);
        // Short: a socket's path has at most 107 bytes.
        let dir = PathBuf::from(format!("/tmp/pbox-env-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("run")).unwrap();
        let header = Header {
            publish: listening,
            image: reference(image),
            boot: test_run(&[], &[&PATH], "/").boot_block().unwrap(),
        };
        Served { _one: Some(one), ..Served::serve(&dir, "env", header, None, listening) }
    }

    /// An environment from the checkpoint `file`, `name` in `dir`.
    fn restore(dir: &Path, name: &str, file: &Path) -> Served {
        let mut checkpoint = Checkpoint::open(File::open(file).unwrap()).unwrap();
        let image = image(&checkpoint.header.image);
        let snapshot = checkpoint.read(data(), image).unwrap();
        Served::serve(dir, name, checkpoint.header, Some(snapshot), false)
    }

    /// Serve `name` in `dir`, a run of `header`: booted, or from `snapshot`;
    /// its listeners the host's too at `LISTEN_AT` if `listening`.
    fn serve(
        dir: &Path,
        name: &str,
        header: Header,
        snapshot: Option<picobox_vmm::VmState>,
        listening: bool,
    ) -> Served {
        let socket = dir.join(format!("run/{name}.sock"));
        let record =
            dir.join(if name == "env" { "journal".into() } else { format!("{name}.journal") });
        let record = record.to_str().unwrap().to_owned();
        let listener = UnixListener::bind(&socket).unwrap();
        let serving = thread::spawn({
            let socket = socket.clone();
            let record = record.clone();
            move || {
                let digest = format!("sha256:{}", header.image);
                let mut env = picobox_runtime::live::Live::new(
                    Endpoint::new(listener, socket, None, digest).live(true).unwrap(),
                );
                if listening {
                    env.net.listen_at = Some(LISTEN_AT);
                }
                let journal = File::create(&record).unwrap();
                let host = Recorder::new(env, journal, header.clone(), Some(record)).unwrap();
                let vm = match snapshot {
                    Some(snapshot) => snapshot.resume().unwrap(),
                    None => picobox_runtime::boot(data(), image(&header.image), &header.boot, true)
                        .unwrap(),
                };
                picobox_runtime::env::serve(vm, host).unwrap();
            }
        });
        Served {
            env: Env::open(dir, name).unwrap(),
            dir: dir.to_owned(),
            record,
            serving,
            _one: None,
        }
    }

    fn stop(self) {
        let (dir, _) = self.finish();
        fs::remove_dir_all(dir).unwrap();
    }

    /// Keep files for replay or for a server sharing the same directory.
    fn finish(self) -> (PathBuf, String) {
        self.env.stop().unwrap();
        self.serving.join().unwrap();
        (self.dir, self.record)
    }
}

/// What a replay of the journal `file` (of busybox, as `Served::start`'s)
/// prints: the commands' output, each ended by its code (`= <code>`).
fn replay(file: impl AsRef<std::path::Path>) -> String {
    let journal = picobox_runtime::journal::read(file.as_ref()).unwrap();
    tests_common::replay(image(&reference("busybox")), &journal, true).0.output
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

/// A command's output (any bytes) and errors, apart, and its exit code;
/// its stdin `stdin`.
fn streams(env: &Env, cwd: &str, argv: &[&str], stdin: &[u8]) -> (Vec<u8>, String, i32) {
    let command = Exec { cwd: cwd.into(), ..exec(argv) };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let stdin = Some(Stdin::Bytes(stdin));
    let options = ExecOptions { stdin, ..ExecOptions::default() };
    let ran = env.exec(&command, options, &mut out, &mut err).unwrap();
    (out, String::from_utf8(err).unwrap(), ran.code)
}

/// A command's output and exit code.
fn run(env: &Env, cwd: &str, argv: &[&str]) -> (String, i32) {
    let (out, _, code) = streams(env, cwd, argv, b"");
    (String::from_utf8(out).unwrap(), code)
}

fn out(s: &str, code: i32) -> (String, i32) {
    (s.to_string(), code)
}

/// GET in copy format writes the tree whole as
/// a tar (picobox-init's tar.rs), the directory `.` and what is in it by
/// its names under it, each directory again after what is in it: modes, owners,
/// times, hard links, symlinks, a fifo, an empty directory, a file past
/// the dump's buffer, and a name, link and uid past what a tar header's
/// fields hold.
#[test]
fn get_writes_a_directory_tar() {
    let served = Served::start("dump");
    let env = &served.env;
    let long = format!("d/sub/{}", "n".repeat(120));
    let make = format!(
        "mkdir -p /d/sub /d/empty && printf hi > /d/a && chmod 751 /d/a && ln /d/a /d/hard \
         && ln -s a /d/sym && mkfifo /d/fifo && echo long > /{long} && ln -s /{long} /d/longsym \
         && chown 3000000:7 /d/sub && touch -d @1000000000 /d/a && seq 30000 > /d/big"
    );
    assert_eq!(run(env, "", &["sh", "-c", &make]), out("", 0));
    let (tar, errors, code) = transfer(&served, GET | Format::Copy as u8, "/d", &[]);
    assert_eq!((String::from_utf8(errors).unwrap(), code), (String::new(), 0));
    served.stop();

    // An entry a line: its kind, mode, owner, size and name, and a link's
    // target; a file's data and mtime kept apart.
    let (mut lines, mut data, mut mtimes) = (Vec::new(), BTreeMap::new(), BTreeMap::new());
    for (name, header, link, bytes) in entries(&tar[FileHeader::LEN..]) {
        let (mode, size) = (header.mode().unwrap(), header.size().unwrap());
        let (uid, gid) = (header.uid().unwrap(), header.gid().unwrap());
        let mut line = format!("{} {mode:o} {uid}/{gid} {size} {name}", kind(&header));
        if let Some(link) = link {
            line += &format!(" -> {link}");
        }
        if header.entry_type() == tar::EntryType::Regular {
            data.insert(name.clone(), bytes);
        }
        mtimes.insert(name, header.mtime().unwrap());
        lines.push(line);
    }
    lines.sort();
    let sub = format!("sub/{}", "n".repeat(120));
    let want = [
        "d 755 0/0 0 .".into(),
        "d 755 0/0 0 .".into(),
        "d 755 0/0 0 empty".into(),
        "d 755 0/0 0 empty".into(),
        "d 755 3000000/7 0 sub".into(),
        "d 755 3000000/7 0 sub".into(),
        "f 644 0/0 168894 big".into(),
        format!("f 644 0/0 5 {sub}"),
        "f 751 0/0 2 a".into(),
        "h 751 0/0 0 hard -> a".into(),
        format!("l 777 0/0 0 longsym -> /{long}"),
        "l 777 0/0 0 sym -> a".into(),
        "p 644 0/0 0 fifo".into(),
    ];
    assert_eq!(lines, want);
    let big: String = (1..=30000).map(|n| format!("{n}\n")).collect();
    assert_eq!(data["big"], big.as_bytes());
    assert_eq!(data["a"], b"hi");
    assert_eq!(data[&sub], b"long\n");
    assert_eq!(mtimes["a"], 1_000_000_000);
}

/// A host's tree goes in (`Env::upload`, the host's tar, a name and
/// a link past a header's fields in entries of their own) and comes back
/// out (`Env::download`, init's), the same: names, a symlink's target,
/// data and modes; and one file of it reads back (`Env::read`).
#[test]
fn a_tree_goes_in_and_out_the_same() {
    let served = Served::start("in-out");
    let env = &served.env;
    let long = "n".repeat(150);
    let (from, back) = (served.dir.join("from"), served.dir.join("back"));
    fs::create_dir_all(from.join("sub")).unwrap();
    fs::write(from.join("sub").join(&long), "long\n").unwrap();
    fs::set_permissions(from.join("sub"), fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(format!("sub/{long}"), from.join("to-long")).unwrap();
    env.upload(Upload::from_path(&from).unwrap(), "/up").unwrap();
    env.download("/up", &back).unwrap();
    let read = env.read("/up/to-long").unwrap();
    // Reject the directory before sending any of its contents.
    let (out, errors, code) = transfer(&served, GET, "/up", &[]);
    assert!(out.is_empty());
    assert_eq!(code, 1);
    assert_eq!(errors, diagnostic(libc::EISDIR, b"/up"));
    // A layer export would return the first changed file instead.
    env.write("/!first", b"other").unwrap();
    env.write("--changed", b"literal").unwrap();
    assert_eq!(env.read("--changed").unwrap(), b"literal");

    assert_eq!(read, b"long\n");
    assert_eq!(fs::read_to_string(back.join("sub").join(&long)).unwrap(), "long\n");
    let target = fs::read_link(back.join("to-long")).unwrap();
    assert_eq!(target, Path::new(&format!("sub/{long}")));
    let mode = fs::metadata(back.join("sub")).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o700);
    served.stop();
}

/// A large upload preserves metadata and the destination's errors.
/// The environment can accept a second upload after a failure.
#[test]
fn a_large_upload() {
    let served = Served::start("large-up");
    let env = &served.env;
    let from = served.dir.join("from");
    let data: Vec<u8> = (0..1_000_000u32).flat_map(u32::to_le_bytes).collect();
    fs::write(&from, &data).unwrap();
    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    fs::File::options().write(true).open(&from).unwrap().set_modified(mtime).unwrap();
    env.write("/a", b"a file").unwrap();
    let why = env.upload(Upload::from_path(&from).unwrap(), "/a/x").unwrap_err().to_string();
    assert!(why.contains("/a: errno 20"), "{why}");
    env.upload(Upload::from_path(&from).unwrap(), "/large").unwrap();
    assert!(env.read("/large").unwrap() == data);
    let back = served.dir.join("back");
    env.download("/large", &back).unwrap();
    assert_eq!(fs::metadata(&back).unwrap().modified().unwrap(), mtime);
    // The host basename never needs to be a guest path.
    let unnamed = served.dir.join(OsStr::from_bytes(&[0xff; 120]));
    fs::write(&unnamed, "x").unwrap();
    env.upload(Upload::from_path(&unnamed).unwrap(), "/nested/file").unwrap();
    assert_eq!(env.read("/nested/file").unwrap(), b"x");
    served.stop();
}

/// A tar's entries: each one's name, header, link, and data.
fn entries(tar: &[u8]) -> Vec<(String, tar::Header, Option<String>, Vec<u8>)> {
    let mut archive = tar::Archive::new(tar);
    let entries = archive.entries().unwrap().map(|entry| {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().display().to_string();
        let link = entry.link_name().unwrap().map(|link| link.display().to_string());
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        (name, entry.header().clone(), link, data)
    });
    entries.collect()
}

/// A header's kind as a letter, as `ls -l` gives it, `h` a hard link.
fn kind(header: &tar::Header) -> char {
    match header.entry_type() {
        tar::EntryType::Directory => 'd',
        tar::EntryType::Regular => 'f',
        tar::EntryType::Link => 'h',
        tar::EntryType::Symlink => 'l',
        tar::EntryType::Fifo => 'p',
        other => panic!("{other:?}"),
    }
}

/// The uploader yields between chunks. A job logging in those
/// gaps must not contribute to the PUT diagnostic or to the layer tar.
#[test]
fn background_logs_stay_out_of_put_and_layer_export() {
    let served = Served::start("private");
    let env = &served.env;
    let log = "(while sleep 0.001; do echo log; echo noise >&2; done) &";
    assert_eq!(run(env, "", &["sh", "-c", log]).1, 0);
    let size = 8u64 << 20;
    let mut input = (size + 1).to_le_bytes().to_vec();
    input.resize(8 + size as usize, 0);
    let (out, err, code) = transfer(&served, PUT, "/artifact", &input);
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert_eq!(err, diagnostic(libc::EIO, b"stdin"));
    let layer = served.dir.join("layer");
    env.export_layer(&mut File::create(&layer).unwrap()).unwrap();
    let tar = fs::read(layer).unwrap();
    assert_eq!(entries(&tar)[0].3, input[8..]);
    served.stop();
}

/// PUT fails a tar cut short (EIO) rather than ending as if
/// it were whole, and a name past a path's 4,096 bytes, its NUL too
/// (ENAMETOOLONG).
/// A GET whose client left runs to its end with its output dropped; the
/// CANCEL left behind is dropped too, and the next request is served.
#[test]
fn an_abandoned_get_leaves_the_server_usable() {
    let served = Served::start("get-gone");
    served.env.write("/big", &vec![b'x'; 8 << 20]).unwrap();
    let mut s = std::os::unix::net::UnixStream::connect(served.dir.join("run/env.sock")).unwrap();
    s.write_all(&exec(&["/big"]).message(GET).unwrap()).unwrap();
    let mut head = [0; HEAD];
    s.read_exact(&mut head).unwrap();
    drop(s);
    served.env.write("/next", b"ok").unwrap();
    assert_eq!(served.env.read("/next").unwrap(), b"ok");
    served.stop();
}

#[test]
fn put_fails_a_stream_cut_short() {
    let served = Served::start("put-cut");
    // Reopening the private reply channel would send unframed bytes to init's host.
    assert!(served.env.write("/proc/self/fd/0", b"lost").is_err());
    assert!(served.env.write("/proc/self/fd/2", b"").is_err());
    assert!(served.env.write("/dev/stdout", b"lost").is_err());
    let put = PUT | Format::Copy as u8;
    let cut = (Vec::new(), diagnostic(libc::EIO, b"stdin"), 1);
    assert_eq!(transfer(&served, PUT, "/file", &1u64.to_le_bytes()), cut);
    assert_eq!(transfer(&served, put, "/up", &[b'f'; 10]), cut);
    let file = FileHeader { mode: libc::S_IFREG, size: 2, ..FileHeader::default() };
    let mut input = file.encode().to_vec();
    input.push(b'x');
    assert_eq!(transfer(&served, put, "/up", &input), cut);
    let mut long = tar::Header::new_gnu();
    long.set_entry_type(tar::EntryType::GNULongName);
    long.set_size(4097);
    long.set_cksum();
    let tree = FileHeader { mode: libc::S_IFDIR, ..FileHeader::default() };
    let mut input = tree.encode().to_vec();
    input.extend(long.as_bytes());
    input.extend([b'n'; 4097]);
    input.resize(input.len().next_multiple_of(512), 0);
    let too_long = (Vec::new(), diagnostic(libc::ENAMETOOLONG, b"stdin"), 1);
    assert_eq!(transfer(&served, put, "/tree", &input), too_long);
    // The rejected entry's bytes must not become the next command.
    served.env.write("/next", b"ok").unwrap();
    assert_eq!(served.env.read("/next").unwrap(), b"ok");
    served.stop();
}

/// `export_layer` writes what the run changed (the kernel's
/// /proc/diff), as a layer's tar: a file written, chmodded, made or
/// renamed, a whiteout (`.wh.<name>`) for a name gone, a new directory
/// with what is in it (and again after it), and every
/// name of a hard-linked image file it touched, each once (a link to the
/// first one written): /bin/sh's, which the image links under /bin, given
/// a name in a new directory and one in /etc, the kernel's name for it
/// (its `C` and `A` the same entry). A directory gone and made again is a
/// whiteout before its entry; a renamed image tree is its entry and all
/// under it once, though a name after it (`/nw-b`) sorts between them
/// byte by byte. Nothing under /dev.
#[test]
fn changes_writes_the_layer() {
    let served = Served::start("dump-changed");
    let env = &served.env;
    let change = "echo more >> /etc/passwd && echo made > /etc/made && rm /etc/shadow \
                  && mv /etc/group /etc/group2 && chmod 600 /etc/group2 && mkdir /aa \
                  && ln /bin/sh /aa/h && ln /bin/sh /etc/sh2 && touch -d @1000000000 /bin/sh \
                  && echo s > /dev/shm/x && mv /etc/network /nw && echo h > /nw/if-up.d/h \
                  && mkdir /nw-b /etc/network && stat -c %h /bin/sh";
    let (nlink, code) = run(env, "", &["sh", "-c", change]);
    assert_eq!(code, 0, "{nlink}");
    let nlink: usize = nlink.trim().parse().unwrap();
    let layer = served.dir.join("layer");
    env.export_layer(&mut File::create(&layer).unwrap()).unwrap();
    let tar = fs::read(layer).unwrap();
    // /dev is the kernel's, left out of the changes, but `get <path>`
    // still writes a regular file there without tar framing.
    let (shm, _, _) = transfer(&served, GET | Format::Copy as u8, "/dev/shm/x", &[]);
    let head = FileHeader::decode(shm[..FileHeader::LEN].try_into().unwrap());
    assert_eq!(head.size, 2);
    assert_eq!(&shm[FileHeader::LEN..], b"s\n");
    served.stop();

    // An entry its kind and path (`D` a whiteout's), and a link's first
    // name: /bin's names apart.
    let (mut lines, mut bin, mut nw) = (Vec::new(), Vec::new(), Vec::new());
    for (path, header, link, _) in entries(&tar) {
        let gone = path.rsplit_once(".wh.").map(|(dir, name)| format!("D {dir}{name}"));
        let line = match (gone, link) {
            (Some(gone), _) => gone,
            (None, Some(link)) => format!("{} {path} -> {link}", kind(&header)),
            (None, None) => format!("{} {path}", kind(&header)),
        };
        match path.split('/').next() {
            Some("bin") if path != "bin" => bin.push(line),
            Some("nw") if path != "nw" => nw.push(line),
            _ => lines.push(line),
        }
    }
    let want = [
        "d aa",
        "f aa/h",
        "d aa",
        "d etc",
        "D etc/group",
        "f etc/group2",
        "f etc/made",
        "D etc/network",
        "d etc/network",
        "d etc/network",
        "f etc/passwd",
        "h etc/sh2 -> aa/h",
        "D etc/shadow",
        "d nw",
        "d nw",
        "d nw-b",
        "d nw-b",
    ];
    assert_eq!(lines, want);
    // A renamed image tree whole, each entry once, a directory's twice
    // (in its listing's order).
    nw.sort();
    let dirs = ["d nw/if-down.d", "d nw/if-post-down.d", "d nw/if-pre-up.d", "d nw/if-up.d"];
    let want: Vec<&str> = dirs.iter().flat_map(|dir| [*dir, *dir]).collect();
    assert_eq!(nw, [&want[..], &["f nw/if-up.d/h"]].concat());
    // Each of /bin's names of the file once, a link to its first.
    assert_eq!(bin.len(), nlink - 2, "{bin:?}");
    let distinct: std::collections::BTreeSet<&String> = bin.iter().collect();
    assert_eq!(distinct.len(), bin.len(), "{bin:?}");
    assert!(bin.iter().all(|e| e.starts_with("h bin/") && e.ends_with(" -> aa/h")), "{bin:?}");
    assert!(bin.contains(&"h bin/sh -> aa/h".to_string()), "{bin:?}");
}

fn diagnostic(errno: i32, path: &[u8]) -> Vec<u8> {
    [&errno.to_le_bytes()[..], path].concat()
}

/// Exercise the wire stream directly, including deliberately short PUTs.
fn transfer(served: &Served, flags: u8, path: &str, data: &[u8]) -> (Vec<u8>, Vec<u8>, i32) {
    let mut s = std::os::unix::net::UnixStream::connect(served.dir.join("run/env.sock")).unwrap();
    let mut msg = exec(&[path]).message(flags).unwrap();
    msg.extend(data);
    s.write_all(&msg).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    loop {
        let mut head = [0; HEAD];
        s.read_exact(&mut head).unwrap();
        let mut bytes = vec![0; payload_len(&head)];
        s.read_exact(&mut bytes).unwrap();
        match head[0] {
            control::STDOUT => out.extend(bytes),
            control::STDERR => err.extend(bytes),
            control::EXITED => {
                return (out, err, i32::from_le_bytes(bytes[..4].try_into().unwrap()));
            }
            other => panic!("unexpected reply {other}"),
        }
    }
}
