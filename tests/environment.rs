//! A live environment, as `nook run -d`, `nook exec`, and `nook branch` make one,
//! served in-process by `host::env::serve`. Its own binary: a branch forks
//! the process, and no other test's threads may be running then.

use host::Run;
use host::env::{Env, Server};
use host::journal::{self, Header, Record, Replay};
use host::store::{DEFAULT_PATH, EARLIEST};
use kernook_tests::{Captured, image, reference};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::{process, thread};

/// Commands run one at a time in one VM, each seeing what the last left,
/// with stderr merged into the output, the exit code, a directory, and
/// arguments holding backslashes and newlines. A fork makes a copy that
/// goes on apart, with its own journal, the original's up to the fork
/// (forking the copy, the copy's), and its own kernel log; stopping ends
/// each. Undo takes an environment back a step or more, processes
/// included, even from a command that never ends; files go in and out,
/// binary and all.
#[test]
fn environment() {
    // Short: a socket's path has at most 107 bytes.
    let dir = PathBuf::from(format!("/tmp/nook-env-{}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("env.sock");
    let record = dir.join("journal").to_str().unwrap().to_owned();
    let nonce = "5eb7c0de";
    let header = Header {
        image: reference("busybox"),
        run: Run {
            // Its own command ends at once; the environment lives on.
            cmd: host::env::command(nonce, &["true".into()]),
            env: vec![format!("PATH={DEFAULT_PATH}")],
            cwd: "/".into(),
            stdin: true,
            time: EARLIEST,
            memory: host::RAM_SIZE,
        },
    };
    let listener = UnixListener::bind(&socket).unwrap();
    let pid = process::id();
    let serving = thread::spawn({
        let socket = socket.clone();
        let record = record.clone();
        move || {
            let log = File::create(socket.with_extension("log")).unwrap();
            let env = Server::new(listener, socket, nonce, Some(log), 3);
            let journal: Box<dyn Write> = Box::new(File::create(&record).unwrap());
            let host = Record::new(env, journal, &header).unwrap();
            let vm = host::boot(image(&header.image), &header.run, true).unwrap();
            host::env::serve(vm, host, Some(record)).unwrap();
            if process::id() != pid {
                unsafe { libc::_exit(0) }; // the copy: not back into the harness
            }
        }
    });
    let run = |env: &Env, cwd: &str, argv: &[&str]| {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        let code = env.exec(cwd, &argv, &mut out).unwrap();
        (String::from_utf8(out).unwrap(), code)
    };
    let out = |s: &str, code| (s.to_string(), code);
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    let env = Env { socket: socket.clone() };
    assert_eq!(run(&env, "", &echo), out("out\nerr\n", 3));
    assert_eq!(run(&env, "", &["sh", "-c", "echo kept > /tmp/f"]), out("", 0));
    assert_eq!(run(&env, "/tmp", &["sh", "-c", "pwd; cat f"]), out("/tmp\nkept\n", 0));
    let printf = ["printf", "%s|", "a\\b", "two\nlines"];
    assert_eq!(run(&env, "", &printf), out("a\\b|two\nlines|", 0));
    assert_eq!(run(&env, "", &["nosuch"]).1, 127);
    // A program passing a bad pointer to a syscall gets EFAULT (its exit
    // code: -14), and the environment answers the next command.
    let octal: String = bad_pointer_elf().iter().map(|b| format!("\\{b:03o}")).collect();
    let write = format!("printf '{octal}' > /tmp/bad && chmod +x /tmp/bad");
    assert_eq!(run(&env, "", &["sh", "-c", &write]), out("", 0));
    assert_eq!(run(&env, "", &["/tmp/bad"]).1, 256 - 14);
    assert_eq!(run(&env, "", &["echo", "alive"]), out("alive\n", 0));

    let copy = env.branch().unwrap();
    let id = copy.id().to_owned();
    assert_eq!(run(&copy, "", &["sh", "-c", "echo copy > /tmp/f"]), out("", 0));
    assert_eq!(run(&env, "", &["cat", "/tmp/f"]), out("kept\n", 0));
    // The copy's kernel log is its own: a missing /proc path, logged.
    assert_eq!(run(&copy, "", &["cat", "/proc/in-the-copy"]).1, 1);
    assert_eq!(run(&copy, "", &["cat", "/tmp/f"]), out("copy\n", 0));
    let copy2 = copy.branch().unwrap();
    let id2 = copy2.id().to_owned();
    copy2.stop().unwrap();
    copy.stop().unwrap();

    // Undo, in a copy: a restore kills the environment's process, here
    // the test's own. Three steps kept: before each of the last three.
    let undone = env.branch().unwrap();
    let u = undone.id().to_owned();
    assert_eq!(run(&undone, "", &["sh", "-c", "echo one > /tmp/u"]), out("", 0));
    let start = "echo two > /tmp/u; sleep 1000 >/dev/null 2>&1 & echo $!";
    let (pid, code) = run(&undone, "", &["sh", "-c", start]);
    assert_eq!(code, 0);
    // (/proc has no processes: their pids are what kill finds.)
    let alive = format!("cat /tmp/u; kill -0 {} 2>/dev/null", pid.trim());
    let check = ["sh", "-c", &alive];
    assert_eq!(run(&undone, "", &check), out("two\n", 0));
    undone.undo(2).unwrap(); // to before the sleep started
    assert_eq!(run(&undone, "", &check), out("one\n", 1));
    let beyond = undone.undo(3).unwrap_err().to_string();
    assert!(beyond.contains("2 kept"), "{beyond}");
    // A command that never ends, taken back.
    let busy = thread::spawn({
        let socket = undone.socket.clone();
        let forever = ["sh", "-c", "while :; do :; done"].map(String::from);
        move || Env { socket }.exec("", &forever, &mut Vec::new())
    });
    let kept = undone.socket.with_extension("undo");
    while fs::read_to_string(&kept).unwrap().lines().count() < 3 {
        thread::sleep(std::time::Duration::from_millis(1));
    }
    undone.undo(3).unwrap(); // to before `echo one`
    assert!(busy.join().unwrap().is_err()); // its process gone
    assert_eq!(run(&undone, "", &["cat", "/tmp/u"]).1, 1);

    // Files in and out: every byte value, and a missing path either way.
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    undone.put("/tmp/bin", &bytes).unwrap();
    assert_eq!(undone.get("/tmp/bin").unwrap(), bytes);
    let text = b"--- a %s, a \\n, and more\n";
    undone.put("/tmp/text", text).unwrap();
    assert_eq!(run(&undone, "", &["cat", "/tmp/text"]).0.as_bytes(), text);
    undone.put("/tmp/empty", b"").unwrap();
    assert_eq!(undone.get("/tmp/empty").unwrap(), b"");
    let missing = undone.get("/tmp/nosuch").unwrap_err().to_string();
    assert!(missing.contains("No such file"), "{missing}");
    assert!(undone.put("/nosuch/f", b"x").is_err());
    // A put is a step to undo; a get, none.
    undone.put("/tmp/text", b"changed").unwrap();
    assert_eq!(undone.get("/tmp/text").unwrap(), b"changed");
    undone.undo(1).unwrap();
    assert_eq!(undone.get("/tmp/text").unwrap(), text);
    // A restore leaves what undo kept behind, with the branch it left.
    let snapshot = undone.snapshot().unwrap();
    assert_eq!(run(&undone, "", &["true"]), out("", 0));
    undone.restore(&snapshot).unwrap();
    let none = undone.undo(1).unwrap_err().to_string();
    assert!(none.contains("0 kept"), "{none}");
    snapshot.stop().unwrap();
    undone.stop().unwrap();
    env.stop().unwrap();
    serving.join().unwrap();
    // Each snapshot kept for undo ends with its environment (not waited
    // for), and its journal with it: what is left is the environments',
    // an undo's under the name the environment had (one restore's, at
    // most: `journal.<u>.<snapshot>.<u>`).
    let names = || -> Vec<String> {
        let entries = fs::read_dir(&dir).unwrap();
        entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    };
    while names().iter().any(|n| n.ends_with(".snap")) {
        thread::sleep(std::time::Duration::from_millis(1));
    }
    for name in names() {
        assert!(!name.ends_with(".undo"), "{name}");
        let env_journal = [&id, &id2, &u].iter().any(|i| name.ends_with(i.as_str()));
        assert!(!name.starts_with("journal.") || env_journal, "{name}");
        assert!(name.matches('.').count() <= 3, "{name}");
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
    let first = format!("out\nerr\n{nonce} 3\n");
    assert!(original.starts_with(&first), "{original}");
    assert!(original.ends_with(&format!("kept\n{nonce} 0\n")), "{original}");
    assert!(copied.starts_with(&first), "{copied}");
    assert!(copied.ends_with(&format!("copy\n{nonce} 0\n")), "{copied}");
    fs::remove_dir_all(&dir).unwrap();
}

/// A static x86-64 ELF program whose one syscall, clock_gettime, writes
/// to address 8, which nothing maps; then exit with its result.
fn bad_pointer_elf() -> Vec<u8> {
    const BASE: u64 = 0x40_0000;
    const CODE: u64 = 64 + 56; // after the ELF header and one program header
    #[rustfmt::skip]
    let code = [
        0xb8, 228, 0, 0, 0, // mov eax, __NR_clock_gettime
        0xbf, 1, 0, 0, 0,   // mov edi, CLOCK_MONOTONIC
        0xbe, 8, 0, 0, 0,   // mov esi, 8
        0x0f, 0x05,         // syscall
        0x89, 0xc7,         // mov edi, eax
        0xb8, 60, 0, 0, 0,  // mov eax, __NR_exit
        0x0f, 0x05,         // syscall
    ];
    let size = CODE + code.len() as u64;
    let mut elf = b"\x7fELF\x02\x01\x01".to_vec();
    elf.resize(16, 0);
    elf.extend(2u16.to_le_bytes()); // ET_EXEC
    elf.extend(0x3eu16.to_le_bytes()); // EM_X86_64
    elf.extend(1u32.to_le_bytes()); // EV_CURRENT
    for word in [BASE + CODE, 64, 0] {
        elf.extend(word.to_le_bytes()); // entry, program and section headers
    }
    elf.extend(0u32.to_le_bytes()); // flags
    for half in [64u16, 56, 1, 64, 0, 0] {
        elf.extend(half.to_le_bytes()); // sizes and counts
    }
    elf.extend(1u32.to_le_bytes()); // PT_LOAD
    elf.extend(5u32.to_le_bytes()); // PF_R | PF_X
    for word in [0, BASE, BASE, size, size, 0x1000] {
        elf.extend(word.to_le_bytes()); // offset, addresses, sizes, align
    }
    elf.extend(code);
    elf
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
