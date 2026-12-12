//! A live environment, as `pbox run -d`, `pbox exec`, and `pbox branch` make one,
//! served in-process by `picobox_host::env::serve`. Its own binary, and its tests
//! one at a time (`FORKING`): a branch forks the process, and no other
//! test's threads may be running then.

use picobox_host::Run;
use picobox_host::checkpoint;
use picobox_host::env::{Entry, Env, Server, Snapshot, read_entry};
use picobox_host::journal::{self, Header};
use picobox_host::oci::DEFAULT_PATH;
use picobox_host::record::Recorder;
use picobox_tests::{LISTEN_AT, free_port, image, reference, test_run};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::ops::Deref;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

/// Held by each test: a fork copies only its own thread.
static FORKING: Mutex<()> = Mutex::new(());

/// A line as the sh command server once ended a command's output with:
/// its nonce and the exit code.
const NONCE: &str = "5eb7c0de";

/// An exec's deadline ends a command that never stops writing (`yes`),
/// as it does one that writes nothing: every read finding output must
/// not hold the deadline off.
#[test]
fn a_deadline_ends_a_command_that_keeps_writing() {
    let served = Served::start("deadline-writing");
    let env = served.env.clone();
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let argv = ["yes".to_owned()];
        let deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        let (out, err) = (&mut io::sink(), &mut io::sink());
        let ran = env.exec("", "", &argv, &[], 0, deadline, None, out, err);
        let _ = done.send(ran.map(|_| ()).map_err(|e| e.kind()));
    });
    let ran = ended.recv_timeout(std::time::Duration::from_secs(30));
    assert_eq!(ran, Ok(Err(io::ErrorKind::TimedOut)), "not ended within 30 s of a 1 s deadline");
}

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
    env.exec("", "", &interleaved, &[], 0, None, None, &mut out_half, &mut err_half).unwrap();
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

/// A command ends as Docker's exec reports it: 127 for a program not
/// found, 126 for one that can't be executed (a file with no `#!` that is
/// no program too, found down PATH or not: no sh retry, as runc's),
/// 128+N killed by signal N; a missing directory is 2, unsaid, and a
/// relative one from the environment's. Its environment is the image's
/// and init's defaults alone (no PWD or OLDPWD, as Docker's; SHLVL, busybox
/// sh's own, aside), and its stdin the bytes sent, then the end. No
/// argument at all is 127.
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
    let path = format!("PATH={DEFAULT_PATH}");
    // HOME and HOSTNAME init's defaults (busybox's root home, uname's name).
    let all = ["HOME=/root", "HOSTNAME=picobox", path.as_str()];
    assert_eq!(vars(""), all);
    assert_eq!(vars("/tmp"), all);
    assert_eq!(streams(env, "", &["cat"], b"abc"), ("abc".into(), String::new(), 0));
    let twice = ["sh", "-c", "cat; echo end; cat"];
    assert_eq!(streams(env, "", &twice, b"ab"), ("abend\n".into(), String::new(), 0));
    assert_eq!(run(env, "", &["cat"]), out("", 0));
    served.stop();
}

/// What a command prints is its output alone: a line as the command
/// server once ended a command's output with (its nonce and a code), even
/// with the nonce read from pid 1's command line, sets no exit code; nor
/// can a command write init's EXITED message to CONTROL (no /proc/1/fd/0).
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
    let event = r"printf 'e\004\000\000\000\000\000\000\000' > /proc/1/fd/0 || exit 7; exit 8";
    assert_eq!(run(env, "", &["sh", "-c", event]).1, 7);
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// A command of more strings than an exec takes (each at least its NUL
/// and its pointer: ARG_MAX's room) fails alone, E2BIG's 126, as one
/// whose strings are too long does; the environment goes on.
#[test]
fn too_many_arguments_fail_alone() {
    let served = Served::start("manyargs");
    let env = &served.env;
    let many: Vec<&str> = ["true"].into_iter().chain(std::iter::repeat_n("", 240_000)).collect();
    assert_eq!(run(env, "", &many), out("", 126));
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// An EXEC message whose counts promise more strings than it carries, or
/// one shorter than its counts (a client's bytes, which the server passes
/// on unread), fails alone, 126; the environment goes on.
#[test]
fn a_malformed_exec_fails_alone() {
    let served = Served::start("malformed");
    // An EXEC (b'x') of no arguments, its strings the directory alone, its
    // arguments' count (past the head, 5, and the flags, 1) made five; and
    // an EXEC of three bytes, short of its flags and counts' nine.
    let mut counted = picobox_host::exec_message(0, "", "", &[], &[]);
    counted[6] = 5;
    let short = [b'x', 3, 0, 0, 0, 0, 0, 0].to_vec();
    for ask in [counted, short] {
        let socket = served.dir.join("env.sock");
        let mut s = std::os::unix::net::UnixStream::connect(socket).unwrap();
        s.write_all(&ask).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        s.read_to_end(&mut reply).unwrap();
        // Exited's type (b'x') and length, the code, then the journal's
        // index.
        let exited = [b'x', 12, 0, 0, 0, 126, 0, 0, 0];
        assert_eq!(reply.get(..9), Some(&exited[..]), "{ask:?}: {reply:?}");
        assert_eq!(run(&served.env, "", &["echo", "next"]), out("next\n", 0));
    }
    served.stop();
}

/// An exec with no input makes no thread: in a child that may make none
/// (RLIMIT_NPROC at 1, below this user's count), it runs and answers,
/// where a thread for its stdin would fail to start.
#[test]
fn an_exec_without_input_makes_no_thread() {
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
        unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &one) };
        let argv = ["true".to_string()];
        let ran = std::panic::catch_unwind(|| {
            served.env.exec("", "", &argv, &[], 0, None, None, &mut io::sink(), &mut io::sink())
        });
        let answered = matches!(ran, Ok(Ok((0, ..))));
        let _ = says.write_all(if answered { b"answered" } else { b"failed" });
        unsafe { libc::_exit(0) }
    }
    drop(says);
    let mut answer = String::new();
    said.read_to_string(&mut answer).unwrap();
    assert_eq!(answer, "answered", "an exec in a child that can make no thread");
    served.stop();
}

/// A client's stdin streams: each STDIN message reaches the command as it
/// comes, so a command can answer a line before the next is sent; a
/// client that shuts its writing without an empty STDIN ends the input as
/// one would; and a STDIN message past 64 KiB ends its command, the
/// environment going on.
#[test]
fn stdin_streams_as_it_comes() {
    let served = Served::start("streaming");
    let script = r#"read l; echo "got $l"; read m; echo "got $m"; cat; echo end"#;
    let argv = ["sh".to_owned(), "-c".to_owned(), script.to_owned()];
    let mut s = connected(&served);
    s.write_all(&picobox_host::exec_message(0, "", "", &argv, &[])).unwrap();
    s.write_all(&stdin(b"a\n")).unwrap();
    assert_eq!(next_reply(&mut s), (b'o', b"got a\n".to_vec()));
    s.write_all(&stdin(b"b\n")).unwrap();
    assert_eq!(next_reply(&mut s), (b'o', b"got b\n".to_vec()));
    s.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(next_reply(&mut s), (b'o', b"end\n".to_vec()));
    assert_eq!(next_reply(&mut s).0, b'x');
    let mut s = connected(&served);
    s.write_all(&picobox_host::exec_message(0, "", "", &["cat".to_owned()], &[])).unwrap();
    s.write_all(&head(b'i', (64 << 10) + 1)).unwrap();
    let mut rest = Vec::new();
    s.read_to_end(&mut rest).unwrap(); // the server lets the client go
    assert_eq!(rest, b"", "a reply to an ask past its bound");
    assert_eq!(run(&served.env, "", &["echo", "next"]), out("next\n", 0));
    served.stop();
}

/// A connection to `served`'s API socket.
fn connected(served: &Served) -> std::os::unix::net::UnixStream {
    std::os::unix::net::UnixStream::connect(served.dir.join("env.sock")).unwrap()
}

/// A STDIN message of `bytes`.
fn stdin(bytes: &[u8]) -> Vec<u8> {
    [head(b'i', bytes.len()), bytes.to_vec()].concat()
}

/// A message's head (picobox-init's): its type (b'i', STDIN), its
/// length.
fn head(kind: u8, len: usize) -> Vec<u8> {
    [&[kind][..], &(len as u32).to_le_bytes()].concat()
}

/// The next reply message on `s`: its type and payload.
fn next_reply(s: &mut impl Read) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    s.read_exact(&mut head).unwrap();
    let mut payload = vec![0; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
    s.read_exact(&mut payload).unwrap();
    (head[0], payload)
}

/// A command's variables (`pbox exec -e`'s) are added to the
/// environment's, the image's Config Env that the entrypoint's EXEC
/// brought, and override one of the same name.
#[test]
fn exec_variables_add_to_the_images() {
    let served = Served::start("variables");
    let variables = |vars: &[&str]| {
        // By its path: PATH may be the command's.
        let argv = ["/bin/env".to_owned()];
        let vars: Vec<String> = vars.iter().map(|v| v.to_string()).collect();
        let mut out = Vec::new();
        served.env.exec("", "", &argv, &vars, 0, None, None, &mut out, &mut io::sink()).unwrap();
        let out = String::from_utf8(out).unwrap();
        let mut got: Vec<String> = out.lines().map(String::from).collect();
        got.retain(|v| !v.starts_with("SHLVL="));
        got.sort();
        got
    };
    let path = format!("PATH={DEFAULT_PATH}");
    let all = ["A=1", "HOME=/root", "HOSTNAME=picobox", path.as_str()];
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
    s.write_all(&head(b'x', (4 << 20) + 1)).unwrap();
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
    let argv = ["sh", "-c", "while :; do sleep 1; done"].map(String::from);
    s.write_all(&picobox_host::exec_message(0, "", "", &argv, &[])).unwrap();
    let mut to = s.try_clone().unwrap();
    // 8 MiB, more than any pipe and buffer between holds: the writes block.
    let sending = thread::spawn(move || {
        let chunk = stdin(&vec![b'x'; 64 << 10]);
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
    assert_eq!(run_with(env, "", &leave, b"first"), 0);
    let second = ["sh", "-c", "touch /tmp/go; sleep 0.5; cat"];
    assert_eq!(streams(env, "", &second, b"second"), ("second".into(), String::new(), 0));
    assert_eq!(run(env, "", &["cat", "/tmp/x"]), out("", 0));
    served.stop();
}

/// A command's stdin of many STDIN messages (9 MiB, 64 KiB a message)
/// streams through to it whole (Harbor uploads a task's files so), and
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
    let copy = branch(env);
    assert_eq!(run(&copy, "", &["echo", "copy"]), out("copy\n", 0));
    copy.stop().unwrap();
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    let busy = ["sh", "-c", "(while :; do echo; done) >/dev/null 2>&1 &"];
    assert_eq!(run(env, "", &busy), out("", 0));
    thread::sleep(std::time::Duration::from_millis(200));
    env.branch().unwrap().stop().unwrap();
    assert_eq!(run(env, "", &["echo", "next"]), out("next\n", 0));
    let record = served.record.clone();
    served.stop();
    let next = "= 0\nnext\n= 0\n"; // a job started, then echo
    let want = format!("= 0\n1\n2\n3\n= 0\n{next}{next}");
    assert_eq!(replay(&record), want);
}

/// A command is answered beside a main process that never blocks but
/// makes syscalls: the guest looks at CONTROL at each slice's end
/// (sched.rs's `SLICE`), so the wait is a slice's worth, not forever. One
/// making none still holds it, not yet fixed. The second command is timed,
/// the first having waited out the boot; each runs on a thread of its
/// own, so one never answered fails the test, not hangs it.
#[test]
fn a_command_runs_beside_a_busy_main_process() {
    let busy = ["sh", "-c", "while :; do echo; done >/dev/null"];
    let served = Served::start_on("busy-main", "busybox", &busy, false);
    let (answered, answer) = std::sync::mpsc::channel();
    let env = served.env.clone();
    thread::spawn(move || {
        for _ in 0..2 {
            answered.send(run(&env, "", &["true"])).unwrap();
        }
    });
    let boot = std::time::Duration::from_secs(5);
    assert_eq!(answer.recv_timeout(boot), Ok(out("", 0)), "the first true");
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
/// own kernel console; stopping ends each, and leaves no journal but theirs.
#[test]
fn branches() {
    let served = Served::start("branches");
    let env = &served.env;
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    assert_eq!(run(env, "", &echo), out("out\n", 3));
    assert_eq!(run(env, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    let copy = branch(env);
    let id = copy.name().to_owned();
    assert_eq!(run(&copy, "", &["sh", "-c", "echo copy > /tmp/f"]), out("", 0));
    assert_eq!(run(env, "", &["cat", "/tmp/f"]), out("kept\n", 0));
    // The copy's kernel console is its own: a missing /proc path, logged.
    assert_eq!(run(&copy, "", &["cat", "/proc/in-the-copy"]).1, 1);
    assert_eq!(run(&copy, "", &["cat", "/tmp/f"]), out("copy\n", 0));
    let copy2 = branch(&copy);
    let id2 = copy2.name().to_owned();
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
    let copy_console = fs::read_to_string(dir.join(format!("{id}.console"))).unwrap();
    assert!(copy_console.contains("missing /proc/in-the-copy"), "{copy_console}");
    let log = fs::read_to_string(dir.join("env.console")).unwrap();
    assert!(!log.contains("in-the-copy"), "{log}");

    // Each journal replays its own branch, from the start (a copy of the
    // copy, the copy's).
    let original = replay(&record);
    let copied = replay(&format!("{record}.{id}"));
    assert_eq!(replay(&format!("{record}.{id}.{id2}")), copied);
    let first = "out\n= 3\n"; // stdout: the errors went apart
    assert!(original.starts_with(first), "{original}");
    assert!(original.ends_with("kept\n= 0\n"), "{original}");
    assert!(copied.starts_with(first), "{copied}");
    assert!(copied.ends_with("copy\n= 0\n"), "{copied}");
    fs::remove_dir_all(&dir).unwrap();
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
    let copies: Vec<Branch> = env.branches(3).unwrap().into_iter().map(Branch).collect();
    let index_after_true = |env: &Env| {
        let argv = ["true".to_string()];
        env.exec("", "", &argv, &[], 0, None, None, &mut io::sink(), &mut io::sink()).unwrap().1
    };
    let at = index_after_true(env);
    for (i, copy) in copies.iter().enumerate() {
        assert_eq!(index_after_true(copy), at, "copy {i}");
        assert_eq!(run(copy, "", &["cat", "/tmp/f"]), out("kept\n", 0));
        let write = format!("echo {i} > /tmp/f; cat /tmp/f");
        assert_eq!(run(copy, "", &["sh", "-c", &write]), out(&format!("{i}\n"), 0));
    }
    assert_eq!(run(env, "", &["cat", "/tmp/f"]), out("kept\n", 0));
    let ids: Vec<String> = copies.iter().map(|copy| copy.name().to_owned()).collect();
    drop(copies);
    let (dir, record) = (served.dir.clone(), served.record.clone());
    served.stop();
    for (i, id) in ids.iter().enumerate() {
        let replayed = replay(&format!("{record}.{id}"));
        assert!(replayed.ends_with(&format!("kept\n= 0\n{i}\n= 0\n")), "{replayed}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// A restore keeps no host listener (the recorded VM's), nor does a branch
/// of it: a guest listener whose host side is gone is the guest's alone. A server
/// polling a blocking TCP listener and a Unix one (Xvfb with `-listen
/// tcp`, as Selenium's image starts it) answers a Unix client in the copy:
/// the lost listener was readable once a POLL found its channel gone, and
/// the server's accept on it waited for a guest connection that never came.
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
    copy.stop();
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// A thread in (or about to make) a blocking accept on that listener at
/// the checkpoint takes a guest client's connection in the copy, through
/// loopback: the host's ECONNRESET at its accept leaves it the guest's
/// queue.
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
    copy.stop();
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// A branch's copy listens at an address of its own, on its original's
/// listeners' ports and channels, before it resumes: one a server polls,
/// and one a thread waits on in a blocking accept at the branch. Each
/// answers there with the copy's own, the original's at the original's
/// address still; a branch of a snapshot answers at an address of its own
/// too.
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
    let copy = branch(env);
    assert_eq!(run(&copy, "", &["sh", "-c", "echo copy > /tmp/who"]), out("", 0));
    let address = |env: &Env| -> std::net::Ipv4Addr {
        let record = fs::read(served.dir.join(format!("{}.json", env.name()))).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
        record["addr"].as_str().expect("an address").parse().unwrap()
    };
    let at = address(&copy);
    assert_ne!(at, LISTEN_AT);
    for port in [polled, blocking] {
        assert_eq!(from_the_host(at, port), "copy\n", "port {port}");
        assert_eq!(from_the_host(LISTEN_AT, port), "original\n", "port {port}");
    }
    copy.stop().unwrap();
    let snapshot = env.snapshot().unwrap();
    let started = Branch(snapshot.branch().unwrap());
    let at = address(&started);
    assert_ne!(at, LISTEN_AT);
    for port in [polled, blocking] {
        assert_eq!(from_the_host(at, port), "original\n", "port {port}");
    }
    started.stop().unwrap();
    snapshot.stop().unwrap();
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// `served` restored from its checkpoint (its host's listeners none).
fn restored(served: &Served) -> Served {
    let file = served.env.checkpoint("copy").unwrap();
    Served::restore(&served.dir, "copy", &mut BufReader::new(File::open(&file).unwrap()))
}

/// What the guest's server on `port` sends a connection from the host at
/// `at`, once it listens there (refused till then; 30 s at most).
fn from_the_host(at: std::net::Ipv4Addr, port: u16) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut conn = loop {
        match std::net::TcpStream::connect((at, port)) {
            Ok(conn) => break conn,
            Err(e) if std::time::Instant::now() > deadline => panic!("{at}:{port}: {e}"),
            Err(_) => thread::sleep(std::time::Duration::from_millis(50)),
        }
    };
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

/// A checkpoint, of an environment with files written (one of the image's
/// in place) and a process running with memory, restored from its file:
/// its index is its journal's events up to its end, and
/// the restored environment goes on as the original does, given the same
/// commands. The kernel's pages it never wrote (its entry's, code) are not
/// in it: the restored VM maps the kernel's file as the original did.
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
    let file = env.checkpoint("kept").unwrap();
    assert_eq!(file, served.dir.join("journal.kept.checkpoint"), "beside its journal");
    let mut input = File::open(&file).unwrap();
    let (_, parent, at) = checkpoint::header(&mut input).unwrap();
    let journal = journal::read(&served.dir.join(&parent.name)).unwrap();
    let (_, events) = journal::parse(&journal[..parent.end as usize]).unwrap();
    assert_eq!(journal::events(events).count() as u64, at, "its index, its journal's");
    let entry = picobox_abi::KERNEL_SLOT.0 as usize;
    checkpoint::pages(&mut input, |at, _| assert_ne!(at, entry, "the kernel's entry page"))
        .unwrap();
    let steps = [
        "cat /tmp/f; tail -1 /etc/passwd",
        "echo a > /tmp/p; sleep 1; echo b > /tmp/p; sleep 1; cat /tmp/out",
        "echo c >> /tmp/f; cat /tmp/f",
    ];
    let go_on = |env: &Env| steps.map(|step| run(env, "", &["sh", "-c", step]));
    let original = go_on(env);
    assert_eq!(original[1], out("a 100000\nb 100000\n", 0));

    let from_file =
        Served::restore(&served.dir, "file", &mut BufReader::new(File::open(&file).unwrap()));
    assert_eq!(go_on(&from_file.env), original);

    from_file.stop();
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// A copy that fails before it serves (here its socket's path is too long
/// to bind: the original's `env.sock` fits, a copy's 12-hex name doesn't)
/// leaves no journal, and the original goes on.
#[test]
fn a_failed_branch_leaves_no_journal() {
    // `<dir>/env.sock` 100 bytes, so `<dir>/<name>.sock` is 109: past the 107
    // a socket's path may have.
    let prefix = format!("/tmp/pbox-env-{}-", process::id());
    let served = Served::start(&"x".repeat(100 - "/env.sock".len() - prefix.len()));
    let env = &served.env;
    assert_eq!(run(env, "", &["echo", "before"]), out("before\n", 0));
    let Err(err) = env.branch() else { panic!("the copy served") };
    assert!(err.to_string().contains("the branch failed"), "{err}");
    let Err(err) = env.branches(3) else { panic!("a batch's copies served") };
    assert!(err.to_string().contains("0 of 3 copies made"), "{err}");
    assert_eq!(run(env, "", &["echo", "after"]), out("after\n", 0));
    let entries = fs::read_dir(&served.dir).unwrap();
    let names: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(!names.iter().any(|n| n.starts_with("journal.")), "{names:?}");
    let dir = served.dir.clone();
    served.stop();
    fs::remove_dir_all(&dir).unwrap();
}

/// A checkpoint cut short (its writer failed, or was killed) fails, though
/// bytes reached its file, which its writer named (`Taken`): no `Written`
/// answered it; its file is removed. One no snapshot answers at all fails.
#[test]
fn a_checkpoint_cut_short_fails() {
    let dir = PathBuf::from(format!("/tmp/pbox-env-{}-cut", process::id()));
    fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("cut.snap");
    let listener = UnixListener::bind(&socket).unwrap();
    let file = dir.join("journal.cut.checkpoint");
    let named = file.clone();
    let writer = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let mut ask = Vec::new();
        client.read_to_end(&mut ask).unwrap();
        // The name, after the ask's type (a byte) and length (a u32).
        assert_eq!(&ask[1 + 4..], b"cut", "the name");
        fs::write(&named, b"the start of a checkpoint").unwrap();
        let path = named.as_os_str().as_bytes();
        let taken = [&b"t"[..], &(path.len() as u32).to_le_bytes(), path].concat();
        client.write_all(&taken).unwrap();
    });
    let snapshot = Snapshot { socket };
    let err = snapshot.checkpoint("cut").unwrap_err();
    assert!(err.to_string().contains("the checkpoint failed"), "{err}");
    assert!(!file.exists(), "a failed checkpoint left its file");
    writer.join().unwrap();
    // Its listener gone (the socket left, as a killed snapshot leaves it).
    assert!(snapshot.checkpoint("cut").is_err());
    fs::remove_dir_all(&dir).unwrap();
}

/// A branch of `env`, stopped when dropped.
/// A copy and its original run commands at once, each server watching its
/// own command's client alone: a copy makes its own epoll for them
/// (`Server`'s `command_wait`, made again in `own`), as a fork shares one,
/// so the copy's client sending its stdin wakes nothing in the original,
/// whose command (no stdin, so watched for its hangup alone) runs on to
/// its end.
#[test]
fn a_copy_and_its_original_run_commands_at_once() {
    let served = Served::start("at-once");
    let copy = branch(&served.env);
    let fed = thread::spawn({
        let copy = copy.0.clone();
        move || {
            let argv = ["cat".to_owned()];
            let stdin: Box<dyn Read + Send> = Box::new(Slowly(10));
            let mut out = Vec::new();
            copy.exec("", "", &argv, &[], 0, None, Some(stdin), &mut out, &mut io::sink()).unwrap();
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

fn branch(env: &Env) -> Branch {
    Branch(env.branch().unwrap())
}

/// A branch's copy, a process of its own holding this one's output open:
/// one a failed assertion left running would keep cargo waiting. Dropped,
/// it is stopped; after a test's own `stop` that stop fails, ignored.
struct Branch(Env);

impl Deref for Branch {
    type Target = Env;
    fn deref(&self) -> &Env {
        &self.0
    }
}

impl Drop for Branch {
    fn drop(&mut self) {
        let _ = self.0.stop();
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
        Served::start_on(name, "busybox", &["true"], false)
    }

    /// Of python, its listeners the host's too at `LISTEN_AT`, as `pbox
    /// run -d --publish`'s are at its address.
    fn listening(name: &str) -> Served {
        Served::start_on(name, "python", &["true"], true)
    }

    /// Of `image`, its own command `cmd` (`true` ends at once; the
    /// environment lives on).
    fn start_on(name: &str, image: &str, cmd: &[&str], listening: bool) -> Served {
        let one = FORKING.lock().unwrap_or_else(PoisonError::into_inner);
        // Short: a socket's path has at most 107 bytes.
        let dir = PathBuf::from(format!("/tmp/pbox-env-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let header = Header {
            image: reference(image),
            run: Run {
                cmd: cmd.iter().map(|a| a.to_string()).collect(),
                serve: true,
                ..test_run(&[], &[&format!("PATH={DEFAULT_PATH}")], "/")
            },
        };
        Served { _one: Some(one), ..Served::serve(&dir, "env", header, None, listening) }
    }

    /// An environment from the checkpoint `input`, `name` in `dir`, its
    /// pages mapped (`kept`), so the checkpoints of it here go through a
    /// mapped restore.
    fn restore(dir: &Path, name: &str, input: &mut BufReader<File>) -> Served {
        let (header, _, _) = checkpoint::header(input).unwrap();
        let snapshot = checkpoint::read(input, &header, image(&header.image), true).unwrap();
        Served::serve(dir, name, header, Some(snapshot), false)
    }

    /// Serve `name` in `dir`, a run of `header`: booted, or from `snapshot`;
    /// its listeners the host's too at `LISTEN_AT` if `listening`.
    fn serve(
        dir: &Path,
        name: &str,
        header: Header,
        snapshot: Option<picobox_host::Snapshot>,
        listening: bool,
    ) -> Served {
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
                let log = File::create(socket.with_extension("console")).unwrap();
                let digest = format!("sha256:{}", header.image);
                let mut env = picobox_host::Live::new(
                    Server::new(listener, socket, Some(log), None, digest).unwrap(),
                );
                if listening {
                    env.net.listen_at = Some(LISTEN_AT);
                }
                let journal: Box<dyn Write> = Box::new(File::create(&record).unwrap());
                let host = Recorder::new(env, journal, &header, Some(record)).unwrap();
                let vm = match snapshot {
                    Some(snapshot) => snapshot.resume().unwrap(),
                    None => picobox_host::boot(image(&header.image), &header.run, true).unwrap(),
                };
                picobox_host::env::serve(vm, host).unwrap();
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
/// prints: the commands' output, each ended by its code (`= <code>`).
fn replay(file: &str) -> String {
    let journal = picobox_host::journal::read(file.as_ref()).unwrap();
    picobox_tests::replay(image(&reference("busybox")), &journal, true).0.output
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
    let stdin: Option<Box<dyn Read + Send>> = Some(Box::new(io::Cursor::new(stdin.to_vec())));
    let (code, ..) = env.exec(cwd, "", &argv, &[], 0, None, stdin, &mut out, &mut err).unwrap();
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
    let stdin: Option<Box<dyn Read + Send>> = Some(Box::new(io::Cursor::new(stdin.to_vec())));
    env.exec(cwd, "", &argv, &[], 0, None, stdin, &mut io::sink(), &mut io::sink()).unwrap().0
}

/// A command's output, any bytes.
fn output(env: &Env, argv: &[&str]) -> Vec<u8> {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    env.exec("", "", &argv, &[], 0, None, None, &mut out, &mut io::sink()).unwrap();
    out
}

/// `/pbox-init dump <path>`, run as a command, writes the file stream of
/// the tree whole (`picobox_init::Head`): modes, owners and times, a hard
/// link to its first name, symlinks, a fifo, an empty directory, a file
/// past the dump's 64 KiB buffer, and a name, a link and a uid past
/// what a tar's header holds (100 bytes, 2,097,151), which the stream
/// carries whole.
#[test]
fn dump_writes_the_stream() {
    let served = Served::start("dump");
    let env = &served.env;
    let long = format!("d/sub/{}", "n".repeat(120));
    let make = format!(
        "mkdir -p /d/sub /d/empty && printf hi > /d/a && chmod 751 /d/a && ln /d/a /d/hard \
         && ln -s a /d/sym && mkfifo /d/fifo && echo long > /{long} && ln -s /{long} /d/longsym \
         && chown 3000000:7 /d/sub && touch -d @1000000000 /d/a && seq 30000 > /d/big"
    );
    assert_eq!(run(env, "", &["sh", "-c", &make]), out("", 0));
    let (stream, errors, code) = dumped(env, &["/d"]);
    assert_eq!((String::from_utf8(errors).unwrap(), code), (String::new(), 0));
    served.stop();

    // An entry a line: its kind, mode, owner, data's length and path, and
    // a link's target; a file's data and mtime kept apart.
    let mut stream = &stream[..];
    let (mut lines, mut data, mut mtimes) = (Vec::new(), BTreeMap::new(), BTreeMap::new());
    while let Some(Entry { head, path }) = read_entry(&mut stream).unwrap() {
        let bytes = picobox_host::env::bytes(&mut stream, head.len).unwrap();
        let path = path.display().to_string();
        let (kind, mode, len) = (head.kind as char, head.mode, head.len);
        let mut line = format!("{kind} {mode:o} {}/{} {len} {path}", head.uid, head.gid);
        match kind {
            'f' => drop(data.insert(path.clone(), bytes)),
            _ if len > 0 => line += &format!(" -> {}", String::from_utf8(bytes).unwrap()),
            _ => {}
        }
        mtimes.insert(path, head.mtime);
        lines.push(line);
    }
    assert!(stream.is_empty(), "bytes after the end");
    lines.sort();
    let want = [
        "d 755 0/0 0 d".into(),
        "d 755 0/0 0 d/empty".into(),
        "d 755 3000000/7 0 d/sub".into(),
        "f 644 0/0 168894 d/big".into(),
        "f 644 0/0 5 d/sub/".to_string() + &"n".repeat(120),
        "f 751 0/0 2 d/a".into(),
        "h 751 0/0 3 d/hard -> d/a".into(),
        "l 777 0/0 1 d/sym -> a".into(),
        format!("l 777 0/0 {} d/longsym -> /{long}", long.len() + 1),
        "o 644 0/0 0 d/fifo".into(),
    ];
    assert_eq!(lines, want);
    let big: String = (1..=30000).map(|n| format!("{n}\n")).collect();
    assert_eq!(data["d/big"], big.as_bytes());
    assert_eq!(data["d/a"], b"hi");
    assert_eq!(data[&long], b"long\n");
    assert_eq!(mtimes["d/a"], 1_000_000_000);
}

/// `dump --changed` writes only what the run made or changed (what lacks
/// NODUMP), each changed directory's names on stderr: the image's file
/// written, one made, one chmodded, and one deleted (in no listing), the
/// unchanged ones listed with NODUMP, each with its inode.
#[test]
fn dump_changed_writes_the_changes() {
    let served = Served::start("dump-changed");
    let env = &served.env;
    let change = "echo more >> /etc/passwd && echo made > /etc/made && chmod 600 /etc/group \
                  && rm /etc/shadow && ls -di /etc/passwd /etc/localtime";
    let (inodes, code) = run(env, "", &["sh", "-c", change]);
    assert_eq!(code, 0, "{inodes}");
    let inode = |name: &str| {
        let line = inodes.lines().find(|l| l.ends_with(&format!("/etc/{name}"))).unwrap();
        line.split_whitespace().next().unwrap().to_owned()
    };
    let (stream, listing, code) = dumped(env, &["--changed", "/"]);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&listing));
    served.stop();

    let mut stream = &stream[..];
    let mut names = Vec::new();
    while let Some(Entry { head, path }) = read_entry(&mut stream).unwrap() {
        picobox_host::env::bytes(&mut stream, head.len).unwrap();
        names.push(path.display().to_string());
    }
    names.sort();
    assert_eq!(names, ["etc", "etc/group", "etc/made", "etc/passwd"]);
    // The listing: a directory's path (from `/`), then its records.
    let listing = String::from_utf8(listing).unwrap();
    let mut dirs: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    let mut dir = "";
    for record in listing.strip_suffix('\0').unwrap().split('\0') {
        match record.starts_with('/') {
            true => dir = record,
            false => dirs.entry(dir).or_default().push(record),
        }
    }
    assert_eq!(dirs.keys().copied().collect::<Vec<_>>(), ["/etc"]);
    let etc = &dirs["/etc"];
    assert!(etc.contains(&format!("{} - passwd", inode("passwd")).as_str()), "{etc:?}");
    assert!(etc.contains(&format!("{} d localtime", inode("localtime")).as_str()), "{etc:?}");
    assert!(etc.iter().any(|r| r.ends_with(" - made")), "{etc:?}");
    assert!(etc.iter().any(|r| r.ends_with(" - group")), "{etc:?}");
    assert!(!etc.iter().any(|r| r.ends_with(" shadow")), "{etc:?}");
}

/// `/pbox-init dump` of `args`: its output, its errors, and its code.
fn dumped(env: &Env, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let mut argv = vec!["/pbox-init".to_owned(), "dump".to_owned()];
    argv.extend(args.iter().map(|a| a.to_string()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (code, ..) = env.exec("", "", &argv, &[], 0, None, None, &mut out, &mut err).unwrap();
    (out, err, code)
}
