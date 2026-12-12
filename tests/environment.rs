//! A live environment, as `nook run -d`, `nook exec`, and `nook branch` make one,
//! served in-process by `host::env::serve`. Its own binary: a branch forks
//! the process, and no other test's threads may be running then.

use host::Run;
use host::env::{Env, Server};
use host::journal::{self, Header, Record, Replay};
use host::store::{DEFAULT_PATH, EARLIEST};
use kernook_tests::{Captured, image, reference};
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::{process, thread};

/// Commands run one at a time in one VM, each seeing what the last left,
/// with their output and errors apart (in the order written), the exit
/// code, a directory, stdin, and arguments holding backslashes and
/// newlines. A branch makes a copy that goes on apart, with its own
/// journal, the original's up to the branch (branching the copy, the
/// copy's), and its own kernel log; stopping ends
/// each. A restore takes an environment back to a snapshot, processes
/// included, even from a command that never ends; files go in and out
/// as commands, binary and all.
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
            let env = Server::new(listener, socket, nonce, Some(log));
            let journal: Box<dyn Write> = Box::new(File::create(&record).unwrap());
            let host = Record::new(env, journal, &header).unwrap();
            let vm = host::boot(image(&header.image), &header.run, true).unwrap();
            host::env::serve(vm, host, Some(record)).unwrap();
            if process::id() != pid {
                unsafe { libc::_exit(0) }; // the copy: not back into the harness
            }
        }
    });
    // A command's output and errors, apart, its stdin `stdin`.
    let streams = |env: &Env, cwd: &str, argv: &[&str], stdin: &[u8]| {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = env.exec(cwd, &argv, stdin, &mut out, &mut err).unwrap();
        (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), code)
    };
    let run = |env: &Env, cwd: &str, argv: &[&str]| {
        let (out, _, code) = streams(env, cwd, argv, b"");
        (out, code)
    };
    let out = |s: &str, code| (s.to_string(), code);
    let echo = ["sh", "-c", "echo out; echo err >&2; exit 3"];
    let env = Env { socket: socket.clone() };
    assert_eq!(streams(&env, "", &echo, b""), ("out\n".into(), "err\n".into(), 3));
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
    assert_eq!(streams(&env, "", &upper, b"hi\n"), ("HI\n".into(), String::new(), 0));
    assert_eq!(run_with(&env, "", &["true"], &vec![b'x'; 200_000]), 0);
    assert_eq!(run(&env, "", &["echo", "next"]), out("next\n", 0));
    assert_ne!(run_with(&env, "/nosuch", &["cat"], &vec![b'x'; 200_000]), 0);
    assert_eq!(run(&env, "", &["echo", "next"]), out("next\n", 0));
    // A builtin that ends the shell it runs in, with stdin it never read.
    assert_eq!(run_with(&env, "", &["exit", "3"], &vec![b'x'; 200_000]), 127);
    assert_eq!(run(&env, "", &["echo", "next"]), out("next\n", 0));
    // Blanks at an argument's ends are its own.
    assert_eq!(run(&env, "", &["printf", "[%s]", "  pad\t "]), out("[  pad\t ]", 0));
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

    // Restores, in a copy: a restore kills the environment's process,
    // here the test's own.
    let restored = env.branch().unwrap();
    let u = restored.id().to_owned();
    assert_eq!(run(&restored, "", &["sh", "-c", "echo one > /tmp/u"]), out("", 0));
    let one = restored.snapshot().unwrap();
    let start = "echo two > /tmp/u; sleep 1000 >/dev/null 2>&1 & echo $!";
    let (pid, code) = run(&restored, "", &["sh", "-c", start]);
    assert_eq!(code, 0);
    // (/proc has no processes: their pids are what kill finds.)
    let alive = format!("cat /tmp/u; kill -0 {} 2>/dev/null", pid.trim());
    let check = ["sh", "-c", &alive];
    assert_eq!(run(&restored, "", &check), out("two\n", 0));
    restored.restore(&one).unwrap(); // to before the sleep started
    assert_eq!(run(&restored, "", &check), out("one\n", 1));
    // A command that never ends, taken back.
    let busy = thread::spawn({
        let socket = restored.socket.clone();
        let forever = ["sh", "-c", "while :; do :; done"].map(String::from);
        move || Env { socket }.exec("", &forever, b"", &mut io::sink(), &mut io::sink())
    });
    thread::sleep(std::time::Duration::from_millis(300));
    restored.restore(&one).unwrap();
    assert!(busy.join().unwrap().is_err()); // its process gone
    assert_eq!(run(&restored, "", &["cat", "/tmp/u"]), out("one\n", 0));
    one.stop().unwrap();

    // Files in and out as commands, `cat` with stdin and stdout: every
    // byte value, and a missing path either way, said on stderr.
    let put = |path: &str, data: &[u8]| {
        run_with(&restored, "", &["sh", "-c", "cat > \"$1\"", "sh", path], data)
    };
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    assert_eq!(put("/tmp/bin", &bytes), 0);
    assert_eq!(output(&restored, &["cat", "/tmp/bin"]), bytes);
    let text = b"--- a %s, a \\n, and more\n";
    assert_eq!(put("/tmp/text", text), 0);
    assert_eq!(output(&restored, &["cat", "/tmp/text"]), text);
    assert_eq!(put("/tmp/empty", b""), 0);
    assert_eq!(output(&restored, &["cat", "/tmp/empty"]), b"");
    let (_, missing, code) = streams(&restored, "", &["cat", "/tmp/nosuch"], b"");
    assert!(code != 0 && missing.contains("No such file"), "{missing}");
    assert_ne!(put("/nosuch/f", b"x"), 0);
    restored.stop().unwrap();
    env.stop().unwrap();
    serving.join().unwrap();
    // A stopped snapshot's journal goes with it: what is left is the
    // environments' (a restore's: `journal.<u>.<snapshot>.<u>`).
    let names = || -> Vec<String> {
        let entries = fs::read_dir(&dir).unwrap();
        entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    };
    while names().iter().any(|n| n.ends_with(".snap")) {
        thread::sleep(std::time::Duration::from_millis(1));
    }
    for name in names() {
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
    let first = format!("out\n{nonce} 3\n"); // stdout: the errors went apart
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
