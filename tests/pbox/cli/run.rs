//! `pbox run`: its options, the run's directory, environment and stdin,
//! and what ends it (a misuse, too little RAM, memory running out).

use super::*;
use std::io::Read;

/// `pbox run -i`'s guest waits for stdin in POLL, not in a RECV on
/// CONTROL: while a reader waits, another process still runs and writes.
#[test]
fn an_interactive_run_waits_for_stdin_in_poll() {
    let script = "(sleep 1; printf slept) & read line; echo \" got $line\"; wait";
    let mut command = pbox_command();
    command.args(["run", "-i", &reference("busybox"), "sh", "-c", script]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().map(Owned::new).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (chunks, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0; 64];
        while let Ok(n @ 1..) = io::Read::read(&mut stdout, &mut buf) {
            let _ = chunks.send(buf[..n].to_vec());
        }
    });
    // stdout so far once it is `want`, or what came in 30 s.
    let mut out = Vec::new();
    let mut until = |want: &[u8]| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while out != want {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(chunk) = read.recv_timeout(left) else { break };
            out.extend(chunk);
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    assert_eq!(until(b"slept"), "slept");
    stdin.write_all(b"hi\n").unwrap();
    assert_eq!(until(b"slept got hi\n"), "slept got hi\n");
    drop(stdin);
    assert!(child.wait_with_output().unwrap().status.success());
}

/// A run's directory is the image's (golang's WORKDIR), or `-w`'s.
#[test]
fn working_directory() {
    assert_eq!(pbox(&["run", &reference("golang"), "pwd"]), "/go\n");
    assert_eq!(pbox(&["run", "-w", "/tmp", &reference("busybox"), "pwd"]), "/tmp\n");
}

/// `-e K=V` overrides the image's variable K (golang's GOPATH) or adds
/// one, as `docker run -e` does, the last of a K's winning; the image's
/// others stay.
#[test]
fn run_environment() {
    let golang = reference("golang");
    let run = ["run", "-e", "GOPATH=/x", "-e", "GOPATH=/elsewhere", "-e", "NEW=a=b", &golang];
    let shown = pbox(&[&run[..], &["sh", "-c", "echo $GOPATH $NEW $GOLANG_VERSION"]].concat());
    let words: Vec<&str> = shown.split_whitespace().collect();
    assert_eq!(words[..2], ["/elsewhere", "a=b"], "{shown}");
    assert_eq!(words.len(), 3, "{shown}");
}

/// A working directory that is missing is made, its parents too, as
/// Docker's WORKDIR.
#[test]
fn a_missing_working_directory_is_made() {
    let run = ["run", "-w", "/made/on/start", &reference("busybox"), "pwd"];
    assert_eq!(pbox(&run), "/made/on/start\n");
}

/// A working directory through a file, or at one, ends the run as
/// Docker's does (125), saying why, not with a kernel panic.
#[test]
fn a_working_directory_through_a_file() {
    for path in ["/etc/passwd/x", "/etc/passwd"] {
        let run = ["run", "--console", "-w", path, &reference("busybox"), "true"];
        let ran = pbox_command().args(run).output().unwrap();
        let why = String::from_utf8(ran.stderr).unwrap();
        assert_eq!(ran.status.code(), Some(125), "{why}");
        assert!(why.contains(&format!("working directory {path}: not a directory")), "{why}");
        assert!(!why.contains("panic"), "{why}");
    }
}

/// uname's node name is the project's (a container's is its id).
#[test]
fn hostname() {
    assert_eq!(pbox(&["run", &reference("busybox"), "uname", "-n"]), "picobox\n");
}

/// `pbox replay --console` shows the kernel's console, as `pbox run --console` does.
#[test]
fn replay_console() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/missing.pbox"));
    pbox(&["run", "--journal", journal, &reference("busybox"), "cat", "/proc/no-such-file"]);
    let replay = pbox_command().args(["replay", "--console", journal]).output().unwrap();
    let stderr = String::from_utf8(replay.stderr).unwrap();
    assert!(stderr.contains("missing /proc/no-such-file"), "{stderr}");
}

/// A run (no `-d`) needs a command: `--entrypoint ''` with no args is
/// none, refused (an environment's is not: tests/pbox/features/python.rs).
#[test]
fn a_run_needs_a_command() {
    let run = pbox_command().args(["run", "--entrypoint", "", &reference("busybox")]).output();
    let run = run.unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("no command") && run.status.code() == Some(2), "{stderr}");
}
/// Asked for (`--help`, `-h`, `help`), the usage goes to stdout and the
/// exit is 0, as a CLI's caller expects; a wrong usage prints it to
/// stderr and exits 2.
#[test]
fn help_succeeds_and_a_misuse_is_two() {
    for help in ["--help", "-h", "help"] {
        let ran = pbox_command().arg(help).output().unwrap();
        let out = String::from_utf8_lossy(&ran.stdout);
        assert_eq!(ran.status.code(), Some(0), "{help}");
        assert!(out.starts_with("usage: pbox") && ran.stderr.is_empty(), "{help}: {out}");
    }
    let ran = pbox_command().arg("bogus").output().unwrap();
    let err = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.status.code(), Some(2));
    assert!(err.starts_with("usage: pbox") && ran.stdout.is_empty(), "{err}");
}

/// An image reference that starts with `-` is an unknown option, refused
/// (exit 2) before any pull. Registry requests go to a proxy that refuses
/// them, so even a pbox that pulled would reach no network.
#[test]
fn an_unknown_option_is_no_image() {
    for args in [&["run", "--bogus"][..], &["run", "-d", "--bogus", "true"], &["pull", "-x"]] {
        let mut pbox = pbox_command();
        pbox.args(args).env("ALL_PROXY", "http://127.0.0.1:9");
        let ran = pbox.output().unwrap();
        let err = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(ran.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("unknown option") && !err.contains("pulling"), "{args:?}: {err}");
    }
}

/// `--publish` and `--no-publish` say one fact, so both at once (either
/// order), or either twice, are refused as a misuse, exit 2, before any pull.
#[test]
fn publish_and_no_publish_are_one_or_the_other() {
    let both = &["--publish", "127.1.0.1", "--no-publish"][..];
    let reversed = &["--no-publish", "--publish", "127.1.0.1"];
    let twice = &["--no-publish", "--no-publish"];
    for flags in [both, reversed, twice] {
        let args = [&["run", "-d"][..], flags, &["true"]].concat();
        let ran = pbox_command().args(&args).env("ALL_PROXY", "http://127.0.0.1:9").output();
        let ran = ran.unwrap();
        let err = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(ran.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("one, once") && !err.contains("pulling"), "{args:?}: {err}");
    }
}

/// A VM's RAM below 64 MiB or above 63 GiB, or a command past the boot
/// block's 512 KiB, fails before the VM is made, saying why.
#[test]
fn ram_and_command_must_fit() {
    let fails = |args: &[&str]| {
        let out = pbox_command().arg("run").args(args).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    let (code, why) = fails(&["-m", "32m", &reference("busybox"), "true"]);
    assert_eq!(code, Some(1));
    assert!(why.contains("a VM's RAM is 64 MiB or more"), "{why}");
    let (code, why) = fails(&["-m", "64g", &reference("busybox"), "true"]);
    assert_eq!(code, Some(1));
    assert!(why.contains("and 63 GiB at most"), "{why}");
    let long = "x".repeat(120 << 10); // under the host's MAX_ARG_STRLEN
    let (code, why) = fails(&[&[&reference("busybox")[..], "true"][..], &[&long[..]; 5]].concat());
    assert_eq!(code, Some(1));
    assert!(why.contains("the command and its environment are too long"), "{why}");
}

/// A name is refused empty, with whitespace at either end, or with a '/',
/// before anything is made: with a '/' its socket and record would be
/// outside run/ (`../x`), or nowhere one can make (`/x`). One wrongly
/// started ends with this process (`detached`).
#[test]
fn a_name_is_refused_empty_spaced_or_with_a_slash() {
    let busybox = reference("busybox");
    let outside = format!("../slashed-{}", std::process::id());
    for name in ["", "a ", " a", "a\n", "a/b", &outside, "/slashed"] {
        let mut run = detached(&["--name", name, &busybox]);
        let mut run = run.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut started = String::new();
        run.stdout.take().unwrap().read_to_string(&mut started).unwrap();
        if !started.is_empty() {
            let _ = run.kill();
            panic!("{name:?} started {started:?}");
        }
        let out = run.wait_with_output().unwrap();
        let why = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{name:?}: {why}");
        assert!(why.contains("a name is not empty"), "{name:?}: {why}");
    }
    let made = tests_common::data().join(format!("slashed-{}.json", std::process::id()));
    assert!(!made.exists(), "a record outside run/: {}", made.display());
}

/// A command near the boot block's 512 KiB boots whole: the kernel reads
/// the boot block out of the call area before its first call writes there.
/// Its journal replays the same.
#[test]
fn a_command_near_the_boot_limit() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/long.pbox"));
    let args: Vec<String> =
        (0..4u8).map(|i| ((b'a' + i) as char).to_string().repeat(120 << 10)).collect();
    let script = "read line; echo $line $#; for a; do echo ${#a} $(printf %.1s \"$a\"); done";
    let cmd = [&reference("busybox"), "sh", "-c", script, "sh"];
    let mut run = pbox_command();
    run.args(["run", "-i", "--console", "--journal", journal]).args(cmd).args(&args);
    let mut child =
        run.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().map(Owned::new).unwrap();
    child.stdin.take().unwrap().write_all(b"in\n").unwrap();
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let each: String = "abcd".chars().map(|c| format!("122880 {c}\n")).collect();
    assert_eq!(out, format!("in 4\n{each}"));
    assert_eq!(pbox(&["replay", journal]), out);
}

/// Out of memory, the run ends killed (137), whether pid 1 or the kernel
/// touches the page, and for pid 1 (`pbox run`'s program, exec'd in
/// init's place) the console says why. Files count too, as Docker's
/// memory cgroup counts tmpfs, but a write past the limit is ENOSPC.
#[test]
fn out_of_memory() {
    // `sh` reads its commands on stdin, as a live environment's does: the
    // kernel gives memory back at each read.
    let run_in = |memory: &str, command: &[&str], stdin: &str| {
        let mut child = pbox_command()
            .args(["run", "-i", "-m", memory, &reference("python")])
            .args(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map(Owned::new)
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    let run = |code: &str| run_in("128m", &["python3", "-c", code], "");
    let grab = "x = bytearray(300 << 20); x[::4096] = b'x' * len(x[::4096])";
    let args = ["run", "--console", "-m", "128m", &reference("python"), "python3", "-c", grab];
    let out = pbox_command().args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!((out.status.code(), out.stdout.as_slice()), (Some(137), &b""[..]), "{stderr}");
    assert!(stderr.contains("out of memory: pid 1 killed"), "{stderr}");
    // The kernel's copy into fresh memory (a read) runs out instead.
    let read = "open('/dev/zero', 'rb', buffering=0).readinto(bytearray(200 << 20))";
    assert_eq!(run(read), (Some(137), String::new()));
    // Shared anonymous memory counts too, freed with its last mapping. A
    // page it can't be given fails the process (EFAULT here, SIGBUS on a
    // touch; memory.md), and the run goes on.
    let shared =
        "import mmap; open('/dev/zero', 'rb', buffering=0).readinto(mmap.mmap(-1, 200 << 20))";
    assert_eq!(run(shared), (Some(1), String::new()));
    let again = "import mmap\nfor i in range(5):\n    m = mmap.mmap(-1, 64 << 20)\n    m[::4096] = b'x' * (16 << 10)\n    m.close()\nprint('ok')";
    assert_eq!(run(again), (Some(0), "ok\n".into()));
    // A file that fills it: ENOSPC (28), and once it is deleted its pages
    // serve the next.
    let fill = "import os\nf = open('/tmp/f', 'wb', buffering=0)\ntry:\n    while True: f.write(b'x' * (1 << 20))\nexcept OSError as e: f.close(); print(e.errno, 64 < os.path.getsize('/tmp/f') >> 20 < 128)\nos.remove('/tmp/f')\nopen('/tmp/g', 'wb').write(b'x' * (16 << 20))\nprint('ok')";
    assert_eq!(run(fill), (Some(0), "28 True\nok\n".into()));
    // The limit is on what is in use, not the most ever used: frames a
    // program freed serve the kernel's heap after it.
    let big = "x = bytearray(110 << 20); x[::4096] = b'x' * len(x[::4096])";
    let files = "for i in range(150000): open('/tmp/f%d' % i, 'w').close()";
    let then = format!("python3 -c \"{big}\"\npython3 -c \"{files}\"\necho $?\n");
    assert_eq!(run_in("128m", &["sh"], &then), (Some(0), "0\n".into()));
}

/// The kernel's heap out of RAM ends the run, killed (137), and the console
/// says why: empty files made until it is full, each a node and a name on
/// the heap and no page of its own.
#[test]
fn the_heaps_end_ends_the_run() {
    let make = "import os\nos.mkdir('/d')\ni = 0\nwhile True:\n    open('/d/%d' % i, 'w').close()\n    i += 1";
    let args = ["run", "--console", "-m", "64m", &reference("python"), "python3", "-c", make];
    let out = pbox_command().args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(137), "{stderr}");
    assert!(stderr.contains("out of memory: the run ends, killed"), "{stderr}");
}
