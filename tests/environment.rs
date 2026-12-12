//! A live environment, as `wl run -d`, `wl exec`, and `wl fork` make one,
//! served in-process by `host::env::serve`. Its own binary: a fork forks
//! the process, and no other test's threads may be running then.

use host::env::Env;
use host::journal::{self, Header, Record, Replay};
use host::store::{DEFAULT_PATH, EARLIEST};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::{process, thread};
use worldline_tests::{Captured, image, reference};
use worldline_vmm::{Net, RAM_SIZE, Run};

/// Commands run one at a time in one VM, each seeing what the last left,
/// with stderr merged into the output, the exit code, a directory, and
/// arguments holding backslashes and newlines. A fork makes a copy that
/// goes on apart, with its own journal, the original's up to the fork
/// (forking the copy, the copy's); stopping ends each.
#[test]
fn environment() {
    // Short: a socket's path has at most 107 bytes.
    let dir = PathBuf::from(format!("/tmp/wl-env-{}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("env.sock");
    let record = dir.join("journal").to_str().unwrap().to_owned();
    let nonce = "5eb7c0de";
    let header = Header {
        image: reference("busybox"),
        run: Run {
            // Its own command ends at once; the environment lives on.
            cmd: host::env::server(nonce, &["true".into()]),
            env: vec![format!("PATH={DEFAULT_PATH}")],
            cwd: "/".into(),
            stdin: true,
            time: EARLIEST,
            memory: RAM_SIZE,
        },
    };
    let listener = UnixListener::bind(&socket).unwrap();
    let pid = process::id();
    let serving = thread::spawn({
        let socket = socket.clone();
        let record = record.clone();
        move || {
            let env = Env::new(listener, socket, nonce, Net::default(), Box::new(io::sink()));
            let journal: Box<dyn Write> = Box::new(File::create(&record).unwrap());
            let host = Record::new(env, journal, &header).unwrap();
            let vm = host::boot(image(&header.image), &header.run, false).unwrap();
            host::env::serve(vm, host, Some(record)).unwrap();
            if process::id() != pid {
                unsafe { libc::_exit(0) }; // the copy: not back into the harness
            }
        }
    });
    let run = |socket: &Path, cwd: &str, argv: &[&str]| {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        let code = host::env::exec(socket, cwd, &argv, &mut out).unwrap();
        (String::from_utf8(out).unwrap(), code)
    };
    let out = |s: &str, code| (s.to_string(), code);
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    assert_eq!(run(&socket, "", &echo), out("out\nerr\n", 3));
    assert_eq!(run(&socket, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    assert_eq!(run(&socket, "/tmp", &["sh", "-c", "pwd; cat f"]), out("/tmp\nkept\n", 0));
    let printf = ["printf", "%s|", "a\\b", "two\nlines"];
    assert_eq!(run(&socket, "", &printf), out("a\\b|two\nlines|", 0));
    assert_eq!(run(&socket, "", &["nosuch"]).1, 127);

    let id = host::env::fork(&socket).unwrap();
    let copy = dir.join(format!("{id}.sock"));
    assert_eq!(run(&copy, "", &["sh", "-c", "echo copy > /tmp/f"]), out("", 0));
    assert_eq!(run(&socket, "", &["cat", "/tmp/f"]), out("kept\n", 0));
    assert_eq!(run(&copy, "", &["cat", "/tmp/f"]), out("copy\n", 0));
    let id2 = host::env::fork(&copy).unwrap();
    host::env::stop(&dir.join(format!("{id2}.sock"))).unwrap();
    host::env::stop(&copy).unwrap();
    host::env::stop(&socket).unwrap();
    serving.join().unwrap();

    // Each journal replays its own branch, from the start (a copy of the
    // copy, the copy's).
    let original = replay(&record);
    let copied = replay(&format!("{record}.{id}"));
    assert_eq!(replay(&format!("{record}.{id}.{id2}")), copied);
    let first = format!("out\nerr\n{nonce} 3\n");
    assert!(original.starts_with(&first), "{original}");
    assert!(original.ends_with(&format!("kept\n{nonce} 0\n")), "{original}");
    assert!(copied.starts_with(&first), "{copied}");
    assert!(copied.ends_with(&format!("copy\n{nonce} 0\n")), "{copied}");
    fs::remove_dir_all(&dir).unwrap();
}

/// What a replay of the journal `file` prints (the commands' output and
/// the server's markers).
fn replay(file: &str) -> String {
    let journal = fs::read(file).unwrap();
    let (header, records) = journal::parse(&journal).unwrap();
    let mut vm = host::boot(image(&header.image), &header.run, false).unwrap();
    let mut replay = Replay::new(Captured::default(), records);
    let exit = vm.run(&mut replay).unwrap();
    String::from_utf8(replay.finish(&exit).unwrap().output).unwrap()
}
