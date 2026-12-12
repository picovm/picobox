//! `pbox` as a command.

use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Output, Stdio};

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

/// `pbox`, run from the repository.
fn pbox_command() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_pbox"));
    c.current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
    c
}

fn pbox(args: &[&str]) -> String {
    String::from_utf8(pbox_command().args(args).output().unwrap().stdout).unwrap()
}

/// An environment or snapshot a test started (its name), stopped
/// when dropped, a panic's too; one the test stopped itself is gone, its
/// stop here failing unseen. Bounded: a panic can leave one wedged (a
/// full journal FIFO, a snapshot out of fds), whose stop would wait.
struct Stopping(String);

impl Stopping {
    /// The one `pbox <args>` starts (`run -d`, `branch`, `snapshot`).
    fn start(args: &[&str]) -> Stopping {
        Stopping(pbox(args).trim().to_owned())
    }

    /// The environment `pbox run -d <args>` starts, ending with this process.
    fn run(args: &[&str]) -> Stopping {
        Stopping(served(&mut detached(args)))
    }
}

/// `pbox run -d <args>` ending with this process (`--end-with`), so a test
/// run killed leaves none: what a case that needs only an environment
/// starts (`served`). These start the forked server instead, so the
/// user's default stays tested: the `--trace` and `--stat` refusals, a
/// busy environment's stop (by the socket peer's pid), the journal FIFOs
/// (`a_failed_stop_fails`, `recording_to_a_fifo`), a plain one and its
/// stop (`pid_1_is_our_init`); and two that need it: a killed server's
/// leftovers (its starter gone), and `--publish`'s, whose refusals are checked.
fn detached(args: &[&str]) -> Command {
    let owner = std::process::id().to_string();
    let mut run = pbox_command();
    run.args(["run", "-d", "--end-with", &owner]).args(args);
    run
}

/// What `pbox <args> --end-with <a process>` starts ends once that
/// process does.
fn ends_with_its_owner(args: &[&str]) {
    let mut owner = Command::new("sleep").arg("60").spawn().unwrap();
    let owned = Stopping::start(&[args, &["--end-with", &owner.id().to_string()]].concat());
    assert_eq!(pbox(&["exec", &owned, "echo", "up"]), "up\n", "{args:?}");
    owner.kill().unwrap();
    owner.wait().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while run_dir().join(format!("{}.sock", &*owned)).exists() {
        assert!(std::time::Instant::now() < deadline, "{args:?} outlived its owner");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The name `run`, a `detached` one, prints once its environment is up; it
/// must succeed (its errors shown). Its server, this process's child,
/// serves the environment to the end, so isn't waited for; it ends with
/// the thread that started it (PR_SET_PDEATHSIG).
#[allow(clippy::zombie_processes)] // it serves on, not waited for
fn served(run: &mut Command) -> String {
    let mut child = run.stdout(Stdio::piped()).spawn().unwrap();
    let mut name = String::new();
    io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut name).unwrap();
    assert!(!name.is_empty(), "{run:?} failed");
    name.trim().to_owned()
}

impl std::ops::Deref for Stopping {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl Drop for Stopping {
    fn drop(&mut self) {
        let stop = ["10", env!("CARGO_BIN_EXE_pbox"), "stop", &self.0];
        let _ = Command::new("timeout").args(stop).output();
    }
}

/// An image, pinned as the tests pin it.
fn pinned(name: &str) -> String {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/commands/commands.json")).unwrap();
    spec[name]["image"].as_str().unwrap().into()
}

/// The kernel's console comes only with `--console`: without it, a program's
/// stderr is its own and nothing missing is reported.
#[test]
fn console_only_when_asked() {
    let image = pinned("busybox");
    let stderr = |flags: &[&str]| {
        let args = [&["run"], flags, &[&image, "cat", "/proc/no-such-file"]].concat();
        String::from_utf8(pbox_command().args(args).output().unwrap().stderr).unwrap()
    };
    assert!(!stderr(&[]).contains("missing"));
    assert!(stderr(&["--console"]).contains("missing /proc/no-such-file"));
}

/// `pbox run -i`'s guest waits for stdin in POLL, not in its RECV on
/// CONTROL: while a reader waits, another process sleeps and writes
/// (part of a line, which reaches stdout as it is written), and only
/// then does the input come.
#[test]
fn an_interactive_run_waits_for_stdin_in_poll() {
    let script = "(sleep 1; printf slept) & read line; echo \" got $line\"; wait";
    let mut command = pbox_command();
    command.args(["run", "-i", &pinned("busybox"), "sh", "-c", script]);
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

/// `--trace` prints a line per syscall, which `--console` doesn't, and a
/// journal recorded without it replays with it (`a_trace_changes_nothing`);
/// an environment (`-d`) refuses it, as it does `--sample`.
#[test]
fn trace_only_when_asked() {
    let image = pinned("busybox");
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/trace.pbox"));
    let stderr = |args: &[&str]| {
        String::from_utf8(pbox_command().args(args).output().unwrap().stderr).unwrap()
    };
    let write = " write 0x1 "; // echo's write(1, ...)
    assert!(
        !stderr(&["run", "--console", "--journal", journal, &image, "echo", "hi"]).contains(write)
    );
    assert!(stderr(&["run", "--trace", &image, "echo", "hi"]).contains(write));
    assert!(stderr(&["replay", "--trace", journal]).contains(write));
    let detached = pbox_command().args(["run", "-d", "--trace", &image]).output().unwrap();
    if detached.status.success() {
        pbox(&["stop", String::from_utf8_lossy(&detached.stdout).trim()]);
    }
    let why = String::from_utf8_lossy(&detached.stderr);
    assert!(why.contains("--trace traces a run, not an environment (-d)"), "{why}");
}

/// A trace's line joins its journal: cat's two sendfiles from stdin, at
/// indexes 0 and 1, are the journal's events 0 and 1 (its 3 bytes,
/// then the end); each line has the instructions it took (each its own,
/// not a count so far), and `--trace=summary`'s row for them has the two
/// lines and the sum of their instructions (the same every run). A replay
/// of the journal cut short says where the guest was when it failed.
#[test]
fn a_trace_line_joins_its_journal() {
    let image = pinned("busybox");
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/joined.pbox"));
    let traced = |flag: &str| {
        let args = ["run", "-i", flag, "--journal", journal, &image, "cat"];
        let mut command = pbox_command();
        command.args(args).stdin(ready_stdin(b"hi\n")).stdout(Stdio::null()).stderr(Stdio::piped());
        let child = command.spawn().map(Owned::new).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stderr).unwrap()
    };
    let trace = traced("--trace");
    let lines = trace.lines().map(|l| l.split(' ').collect::<Vec<_>>());
    let sendfiles: Vec<Vec<&str>> = lines.filter(|w| w.get(3) == Some(&"sendfile")).collect();
    let joined: Vec<(&str, &str)> = sendfiles.iter().map(|w| (w[0], w[8])).collect();
    assert_eq!(joined, [("0", "0x3"), ("1", "0x0")], "{trace}");
    assert!(sendfiles.iter().all(|w| w[9] == "ins"), "{trace}");
    let spent: Vec<u64> = sendfiles.iter().map(|w| w[10].parse().unwrap()).collect();
    assert!(spent.iter().all(|&n| (1..100_000).contains(&n)), "{trace}");
    let shown = pbox(&["journal", "-v", journal]);
    let responses: Vec<Vec<&str>> = shown.lines().map(|l| l.split_whitespace().collect()).collect();
    let reads: Vec<(&str, &str)> = responses.iter().map(|w| (w[0], w[5])).collect();
    assert_eq!((responses[0][2], reads), ("RECV", vec![("0", "3"), ("1", "0")]), "{shown}");
    let cut = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/joined-cut.pbox"));
    // The journal less its last event: each a length (u32), then its bytes.
    let mut bytes = std::fs::read(journal).unwrap();
    let (mut at, mut last) = (0, 0);
    while at < bytes.len() {
        last = at;
        at += 4 + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    }
    bytes.truncate(last);
    std::fs::write(cut, bytes).unwrap();
    let replayed = pbox_command().args(["replay", cut]).output().unwrap();
    let failed = String::from_utf8(replayed.stderr).unwrap();
    assert!(failed.contains("pbox: where the guest was:\nkvm_regs {"), "{failed}");
    assert!(failed.contains("asked for input past its end"), "{failed}");
    fresh(journal);
    let summary = traced("--trace=summary");
    let row = format!("sendfile 2 {}", spent.iter().sum::<u64>());
    assert!(summary.lines().any(|l| l == row), "{row}: {summary}");
}

/// `--stat`'s fields after the run, on stderr: `--stat` a line each
/// (the value, then the name), `--stat=json` one JSON line, the same
/// names; stdout and the exit code the program's. Two runs of one
/// program count the same instructions, and so does a replay of its
/// journal; stdin's and stdout's bytes, the journal's responses (as
/// `pbox journal -v` lists them) and its length are as counted. Where
/// the host has no counter (perf_event_paranoid, no PMU) `instructions`
/// is unavailable (null), and the counts that need it aren't compared.
/// An environment (`-d`) refuses it.
#[test]
fn stat_counts_a_run_from_the_host() {
    let image = pinned("busybox");
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/stat.pbox"));
    // cat's 3 bytes from stdin, then its end: two reads.
    let stat = |flags: &[&str]| {
        let args = [&["run", "-i"], flags, &[&image, "sh", "-c", "cat; exit 3"]].concat();
        let mut command = pbox_command();
        command
            .args(args)
            .stdin(ready_stdin(b"hi\n"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().map(Owned::new).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!((out.status.code(), &out.stdout[..]), (Some(3), &b"hi\n"[..]));
        String::from_utf8(out.stderr).unwrap()
    };
    let text = stat(&["--stat"]);
    let block = text.split_once("pbox stat:\n").expect("the stat's block").1;
    let fields: Vec<(&str, &str)> = block
        .lines()
        .map(|line| {
            let (value, name) = line.trim_start().split_once("  ").expect("a value and a name");
            (name.trim(), value)
        })
        .collect();
    let field = |name| fields.iter().find(|(n, _)| *n == name).map(|(_, value)| *value);
    assert_eq!((field("stdin_bytes"), field("stdout_bytes")), (Some("3"), Some("3")), "{text}");
    let json = stat(&["--stat=json", "--journal", journal]);
    let parsed = |json: &str| -> serde_json::Value {
        serde_json::from_str(json.lines().last().unwrap()).expect("one JSON line")
    };
    let recorded = parsed(&json);
    // The JSON's keys come sorted (serde_json's map).
    let keys: Vec<&str> = recorded.as_object().unwrap().keys().map(String::as_str).collect();
    let mut names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    names.extend(["journal_events", "journal_bytes"]);
    names.sort();
    assert_eq!(keys, names, "{text}{json}");
    let journal_len = std::fs::metadata(journal).unwrap().len();
    assert_eq!(recorded["journal_bytes"], journal_len);
    let responses = pbox(&["journal", "-v", journal]).lines().count() as u64;
    let calls = |name: &str| recorded[name].as_u64().unwrap();
    assert_eq!(calls("journal_events"), responses, "{json}");
    assert!(calls("hypercalls_recv") >= 2, "{json}");
    // The VM made within the run, which started a moment ago.
    assert!(0 < calls("vm_us") && calls("vm_us") < calls("wall_us"), "{json}");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let ago = now.as_micros() as u64 - calls("started_unix_us");
    assert!(ago < 60_000_000, "{json}");
    // Its first write to stdout (cat's) after the VM made; `true` writes none.
    let first = calls("first_output_us");
    assert!(calls("vm_us") < first && first < calls("wall_us"), "{json}");
    let silent = pbox_command().args(["run", "--stat=json", &image, "true"]).output().unwrap();
    let silent = parsed(&String::from_utf8(silent.stderr).unwrap());
    assert!(silent.get("first_output_us").is_none(), "{silent}");
    let replay = pbox_command().args(["replay", "--stat=json", journal]).output().unwrap();
    assert_eq!(replay.status.code(), Some(3));
    let replayed = parsed(&String::from_utf8(replay.stderr).unwrap());
    assert_eq!(replayed["hypercalls"], recorded["hypercalls"]);
    let detached = pbox_command().args(["run", "-d", "--stat", &image]).output().unwrap();
    if detached.status.success() {
        pbox(&["stop", String::from_utf8_lossy(&detached.stdout).trim()]);
    }
    let why = String::from_utf8_lossy(&detached.stderr);
    assert!(why.contains("--stat counts a run, not an environment (-d)"), "{why}");
    let instructions = &recorded["instructions"];
    if instructions.is_null() {
        assert_eq!(field("instructions"), Some("unavailable"));
        return;
    }
    assert!(calls("instructions") > 0, "{json}");
    assert_eq!(field("instructions"), Some(&instructions.to_string()[..]), "{text}{json}");
    assert_eq!(replayed["instructions"], *instructions);
}

/// `pbox exec --stat[=json]` prints, on stderr, the guest's instructions
/// from the EXEC to the EXITED: a busy loop's more than `true`'s, before
/// it and after (a counter that ran from the server's start would count
/// the second `true` past the loop), and `--stat` the same field as a
/// line. Where `pbox run --stat` counts, so does exec; where it doesn't
/// (the host has no counter), each is unavailable (null). A plain exec
/// prints no stat.
#[test]
fn exec_stat_counts_a_command() {
    let env = Stopping::run(&[&pinned("busybox")]);
    let stderr = |args: &[&str]| {
        let out = pbox_command().arg("exec").args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let instructions = |script| {
        let json = stderr(&["--stat=json", &env, "sh", "-c", script]);
        let stat: serde_json::Value = serde_json::from_str(&json).expect("one JSON line");
        assert_eq!(stat.as_object().unwrap().len(), 1, "{json}");
        stat["instructions"].as_u64()
    };
    let busy_loop = "i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done";
    let counts = ["true", busy_loop, "true"].map(instructions);
    let text = stderr(&["--stat", &env, "true"]);
    let line = text.strip_prefix("pbox stat:\n").expect(&text).trim_start();
    let (value, name) = line.split_once("  ").expect(&text);
    assert_eq!(name, "instructions\n");
    assert_eq!(stderr(&[&env, "true"]), "", "a plain exec's");
    if !run_counts() {
        assert_eq!((counts, value), ([None; 3], "unavailable"), "the host has no counter");
        return;
    }
    let [before, busy, after] = counts.map(|count| count.expect("counted, as a run is"));
    assert!(before < busy && after < busy, "{counts:?}");
    assert!(value.parse::<u64>().is_ok(), "{text}");
}

/// Whether `pbox run --stat` counts the guest's instructions on this host.
fn run_counts() -> bool {
    let run = ["run", "--stat=json", &pinned("busybox"), "true"];
    let out = pbox_command().args(run).output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    let stat: serde_json::Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    !stat["instructions"].is_null()
}

/// Two runs of one loop retire the same guest branches, exactly, where
/// instructions differ by about 1 ppm (docs/running.md, "A run's
/// counts"). Where the host has no counter they are unavailable (null).
#[test]
fn stat_branches_repeat_exactly() {
    let image = pinned("busybox");
    let run = || {
        let loop_ = "i=0; while [ $i -lt 2000 ]; do i=$((i+1)); echo $i | cat >/dev/null; done";
        let args = ["run", "--stat=json", &image, "sh", "-c", loop_];
        let out = pbox_command().args(args).output().unwrap();
        assert!(out.status.success());
        let stderr = String::from_utf8(out.stderr).unwrap();
        let stat: serde_json::Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
        stat.get("branches").cloned().expect("branches")
    };
    let (first, second) = (run(), run());
    assert!(first.is_null() || first.as_u64().unwrap() > 0, "{first:?}");
    assert_eq!(first, second);
}

/// A profiled run is the run unprofiled: its output, trace, and guest
/// instruction and branch counts (perf's) are the same (pbox's warning
/// that samples were lost would show in the trace's stderr too), by guest
/// instructions; samples come in proportion to instructions
/// (half as many at twice the period), and a kernel one is a rip in its
/// image.
#[test]
fn sample_leaves_the_run_unchanged() {
    use picobox_abi::*;
    let image = pinned("busybox");
    let tmp = env!("CARGO_TARGET_TMPDIR");
    let (file, counted) = (format!("{tmp}/samples"), format!("{tmp}/samples.perf"));
    let forks = "for i in $(seq 100); do echo $i | cat >/dev/null; done";
    let run = |profile: &[&str], every: &str| {
        let mut perf = Command::new("perf");
        perf.args(["stat", "-x,", "-o", &counted, "-e", "instructions:G,branches:G", "--"]);
        perf.arg(env!("CARGO_BIN_EXE_pbox")).current_dir(pbox_command().get_current_dir().unwrap());
        let args = [&["run", "--trace"], profile, &[&image, "sh", "-c", forks]].concat();
        let out = perf.args(args).env("PBOX_SAMPLE_EVERY", every).output().unwrap();
        assert!(out.status.success());
        let perf = std::fs::read_to_string(&counted).unwrap();
        let counts: Vec<String> = perf
            .lines()
            .filter(|l| l.contains(":G"))
            .map(|l| l.split(',').next().unwrap().to_owned())
            .collect();
        assert_eq!(counts.len(), 2, "perf's counts: {perf}");
        (out.stdout, out.stderr, counts)
    };
    let kernel = |rips: &[u64]| {
        let image = KERNEL_VIRT + KERNEL_SLOT.0..KERNEL_VIRT + KERNEL_SLOT.1;
        let kernel: Vec<_> = rips.iter().filter(|&&rip| rip >= KERNEL_VIRT).collect();
        assert!(kernel.iter().all(|rip| image.contains(rip)));
        kernel.len()
    };
    let plain = run(&[], "");
    let mut counts = Vec::new();
    for every in ["100000", "200000"] {
        assert!(run(&["--sample", &file], every) == plain, "every {every} instructions");
        let samples = picobox_host::profile::read(&file, env!("PICOBOX_COMMIT")).unwrap();
        assert!(kernel(&samples) > 0, "no kernel samples in {}", samples.len());
        counts.push(samples.len());
    }
    let ratio = counts[0] as f64 / counts[1] as f64;
    assert!((1.8..2.2).contains(&ratio), "{counts:?} samples at 100,000 and 200,000");
}

/// pbox needs nothing but itself to name the kernel's functions: a copy
/// elsewhere, run where no tool is on the PATH (llvm-addr2line, a build's
/// ELF read by path, as before), names them in `pbox report` of a
/// replay's samples and in the report of a replay that fails; and samples
/// from another build are refused, naming both.
#[test]
fn pbox_alone_names_the_kernels_functions() {
    let dir = format!("{}/alone-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    std::fs::create_dir_all(&dir).unwrap();
    let copy = format!("{dir}/pbox");
    std::fs::copy(env!("CARGO_BIN_EXE_pbox"), &copy).unwrap();
    // For a pull, if its image isn't here yet.
    let images = format!("{dir}/pbox-images");
    let _ = std::fs::remove_file(&images);
    std::fs::hard_link(env!("CARGO_BIN_EXE_pbox-images"), images).unwrap();
    let alone = |args: &[&str]| {
        let mut command = Command::new(&copy);
        command.env_clear().env("HOME", std::env::var_os("HOME").unwrap()).env("PATH", &dir);
        command.env("PBOX_DATA", picobox_host::store::data_dir());
        command.current_dir(&dir).args(args);
        // Another test's fork between the copy's open and its close holds
        // the copy's write fd until that child's exec (O_CLOEXEC closes it
        // only then): ETXTBSY a moment, retried as Go's own tests do.
        for _ in 0..50 {
            match command.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                output => return output.unwrap(),
            }
        }
        panic!("{copy} busy for a second");
    };
    let (journal, samples) = (format!("{dir}/journal"), format!("{dir}/samples"));
    // Its last response the end of its stdin, which the replay asks past
    // once the journal is cut short.
    let forks = "for i in $(seq 20); do echo $i | cat >/dev/null; done; cat";
    let run = ["run", "-i", "--journal", &journal, &pinned("busybox"), "sh", "-c", forks];
    assert!(alone(&run).status.success());
    // A profiled replay is the replay: its output and exit the same.
    let profiled = alone(&["replay", "--sample", &samples, &journal]);
    let plain = alone(&["replay", &journal]);
    assert!(profiled.status.success(), "{}", String::from_utf8_lossy(&profiled.stderr));
    assert_eq!((profiled.status.code(), &profiled.stdout), (plain.status.code(), &plain.stdout));
    let flat = String::from_utf8(alone(&["report", &samples]).stdout).unwrap();
    assert!(flat.contains("picobox_kernel::"), "{flat}");
    // The journal less its last event (each a u32 length, then its
    // bytes).
    let mut bytes = std::fs::read(&journal).unwrap();
    let (mut at, mut last) = (0, 0);
    while at < bytes.len() {
        last = at;
        at += 4 + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    }
    bytes.truncate(last);
    std::fs::write(&journal, bytes).unwrap();
    let failed = String::from_utf8(alone(&["replay", &journal]).stderr).unwrap();
    assert!(failed.contains(" is in picobox_kernel::"), "{failed}");
    // Samples are keyed on the kernel's digest, not the commit: another
    // commit's, of this kernel, are read; this commit's, of another
    // kernel, are refused.
    let ours = format!("pbox {} kernel {}\n", env!("PICOBOX_COMMIT"), picobox_host::KERNEL_DIGEST);
    let rips = std::fs::read(&samples).unwrap().split_off(ours.len());
    let with_header = |header: &str| [header.as_bytes(), &rips].concat();
    let other_commit = format!("pbox 0123-dirty kernel {}\n", picobox_host::KERNEL_DIGEST);
    std::fs::write(&samples, with_header(&other_commit)).unwrap();
    assert_eq!(String::from_utf8(alone(&["report", &samples]).stdout).unwrap(), flat);
    let other_kernel = format!("pbox {} kernel 0123456789abcdef\n", env!("PICOBOX_COMMIT"));
    std::fs::write(&samples, with_header(&other_kernel)).unwrap();
    let refused = alone(&["report", &samples]);
    let why = String::from_utf8(refused.stderr).unwrap();
    let (commit, digest) = (env!("PICOBOX_COMMIT"), picobox_host::KERNEL_DIGEST);
    let expected = format!(
        "pbox: profiled on kernel 0123456789abcdef (pbox {commit}); this is {digest} (pbox {commit})\n"
    );
    assert!(!refused.status.success() && why == expected, "{why}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A run's directory is the image's (golang's WORKDIR), or `-w`'s.
#[test]
fn working_directory() {
    assert_eq!(pbox(&["run", &pinned("golang"), "pwd"]), "/go\n");
    assert_eq!(pbox(&["run", "-w", "/tmp", &pinned("busybox"), "pwd"]), "/tmp\n");
}

/// `-e K=V` overrides the image's variable K (golang's GOPATH) or adds
/// one, as `docker run -e` does, the last of a K's winning; the image's
/// others stay.
#[test]
fn run_environment() {
    let golang = pinned("golang");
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
    let run = ["run", "-w", "/made/on/start", &pinned("busybox"), "pwd"];
    assert_eq!(pbox(&run), "/made/on/start\n");
}

/// A working directory through a file, or at one, ends the run as
/// Docker's does (125), saying why, not with a kernel panic.
#[test]
fn a_working_directory_through_a_file() {
    for path in ["/etc/passwd/x", "/etc/passwd"] {
        let run = ["run", "--console", "-w", path, &pinned("busybox"), "true"];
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
    assert_eq!(pbox(&["run", &pinned("busybox"), "uname", "-n"]), "picobox\n");
}

/// `pbox replay --console` shows the kernel's console, as `pbox run --console` does.
#[test]
fn replay_console() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/missing.pbox"));
    pbox(&["run", "--journal", journal, &pinned("busybox"), "cat", "/proc/no-such-file"]);
    let replay = pbox_command().args(["replay", "--console", journal]).output().unwrap();
    let stderr = String::from_utf8(replay.stderr).unwrap();
    assert!(stderr.contains("missing /proc/no-such-file"), "{stderr}");
}

/// A journal recorded with `--console` replays without it, the header holding
/// no level: the console takes no heap, so it can't move where a run runs out
/// of memory (when it kept each missing path, this one replayed without it
/// printed more lines before its end, 120, not 103, and diverged). The
/// paths are long, so that few (500 a line, each a line of the console) would
/// take that much heap.
#[test]
fn a_run_with_its_console_replays_without() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/console.pbox"));
    let program = "import sys
held = []
long = 'x' * 200
for line in sys.stdin:
    for i in range(500):
        try: open('/proc/%s-%s-%d' % (long, line.strip(), i))
        except OSError: pass
    held.append(b'x' * (1 << 20))
    print(len(held), flush=True)";
    let image = pinned("python");
    let args =
        ["run", "-i", "--console", "--journal", journal, "-m", "128m", &image, "python3", "-c"];
    let mut run = pbox_command()
        .args(args)
        .arg(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map(Owned::new)
        .unwrap();
    let lines: String = (0..1000).map(|i| format!("{i}\n")).collect();
    let _ = run.stdin.take().unwrap().write_all(lines.as_bytes()); // it may end first
    let run = run.wait_with_output().unwrap();
    assert_eq!(run.status.code(), Some(137), "out of memory");
    let replay = pbox_command().args(["replay", journal]).output().unwrap();
    let stderr = String::from_utf8_lossy(&replay.stderr);
    assert_eq!(replay.status.code(), Some(137), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&replay.stdout), String::from_utf8_lossy(&run.stdout));
}

/// A step that never ends (a harness gave up on it) doesn't take the
/// environment hostage: `pbox stop` still ends it.
#[test]
fn stop_a_busy_environment() {
    let name = format!("busy-{}", std::process::id());
    let id = Stopping::start(&["run", "-d", "--name", &name, &pinned("busybox")]);
    let endless = pbox_command()
        .args(["exec", &id, "sh", "-c", "cat /dev/zero > /dev/null"])
        .spawn()
        .map(Owned::new)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(endless); // killed, as by the harness's timeout
    // A stop that hangs ends in test.sh's timeout.
    let pattern = format!("--name {name} ");
    let found = Command::new("pgrep").args(["-f", "--", &pattern]).output().unwrap();
    let pid: i32 = String::from_utf8_lossy(&found.stdout).trim().parse().expect("its VM's pid");
    // SAFETY: pidfd_open takes no pointers.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    assert!(pidfd >= 0, "pidfd_open: {}", io::Error::last_os_error());
    pbox_command().args(["stop", &id]).status().unwrap();
    // At stop's answer the name is free and the socket gone; the process
    // exits after, in KVM's teardown (15-20 ms idle; running.md), given
    // five seconds: at load 20-38 it took over one. Under B a busy step
    // is cancelled once its client goes, so its stop is an idle one.
    let socket = picobox_host::store::data_dir().join(format!("run/{}.sock", id.0));
    assert!(!socket.exists(), "{} is left", socket.display());
    let mut exited = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, ours.
    let ready = unsafe { libc::poll(&mut exited, 1, 5000) };
    // SAFETY: our fd, not used after.
    unsafe { libc::close(pidfd) };
    assert_eq!(ready, 1, "its VM is left running");
}

/// A stop ends the environment at once, as `docker kill` (init exits at
/// CONTROL's end): an entrypoint that ignores SIGTERM and spins on
/// syscalls kept the stop waiting for good while init gave it a second's
/// grace, which the guest's virtual clock never reached.
#[test]
fn a_stop_waits_for_no_entrypoint() {
    let script = "trap '' TERM; while :; do echo > /dev/null; done";
    let name = Stopping::run(&[&pinned("busybox"), "sh", "-c", script]);
    std::thread::sleep(std::time::Duration::from_millis(300)); // the trap set
    let mut stop = pbox_command().args(["stop", &name]).spawn().map(Owned::new).unwrap();
    let start = std::time::Instant::now();
    let stopped = loop {
        if let Some(status) = stop.try_wait().unwrap() {
            break status;
        }
        if start.elapsed().as_secs() >= 5 {
            pbox(&["rm", "-f", &name]);
            panic!("the stop waits on the entrypoint");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(stopped.success(), "pbox stop: {stopped}");
    let socket = picobox_host::store::data_dir().join(format!("run/{}.sock", name.0));
    assert!(!socket.exists(), "{} is left", socket.display());
}

/// A command whose client hung up (a harness's timeout) is cancelled
/// (init's SIGNAL of SIGKILL: its process group killed), and the environment goes
/// on: the next command runs, and nothing of the cancelled one is left.
#[test]
fn a_cancelled_command_ends_alone() {
    let name = Stopping::run(&[&pinned("busybox")]);
    let endless = pbox_command()
        .args(["exec", &name, "sh", "-c", "sleep 1000 & sleep 1000"])
        .spawn()
        .map(Owned::new)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(endless); // killed, as by the harness's timeout
    let left = "ps -o args | grep -c '^sleep 1000'";
    let after = pbox_command().args(["exec", &name, "sh", "-c", left]).output().unwrap();
    pbox(&["stop", &name]);
    let out = String::from_utf8_lossy(&after.stdout);
    assert_eq!((out.as_ref(), after.status.code()), ("0\n", Some(1))); // grep -c finding none
}

/// A loop that takes a second or so, as a shell command, and what it
/// prints.
const LOOP: (&str, &str) =
    ("i=0; while [ $i -lt 1500000 ]; do i=$((i+1)); done; echo $i", "1500000\n");

/// Stop and continue process `pid` three times, 300 ms apart (a terminal's
/// Ctrl-Z and `fg`): each signal ends KVM_RUN, which `Vm::run` returns as
/// `Ran::Signal`, for its caller to run on from.
fn stop_and_go(pid: u32) {
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(300));
        unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
        std::thread::sleep(std::time::Duration::from_millis(100));
        unsafe { libc::kill(pid as i32, libc::SIGCONT) };
    }
}

/// `pbox run`, stopped and continued as it runs, finishes as it would.
#[test]
fn a_stopped_run_goes_on() {
    let run = pbox_command()
        .args(["run", &pinned("busybox"), "sh", "-c", LOOP.0])
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    stop_and_go(run.id());
    let out = run.wait_with_output().unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout)), (Some(0), LOOP.1.into()));
}

/// A live environment, stopped and continued during a command, finishes
/// it as it would.
#[test]
fn a_stopped_environment_goes_on() {
    let name = format!("stopped-{}", std::process::id());
    let id = Stopping::run(&["--name", &name, &pinned("busybox")]);
    let pattern = format!("--name {name} ");
    let found = Command::new("pgrep").args(["-f", "--", &pattern]).output().unwrap();
    let pid: u32 = String::from_utf8_lossy(&found.stdout).trim().parse().unwrap();
    let exec =
        pbox_command().args(["exec", &id, "sh", "-c", LOOP.0]).stdout(Stdio::piped()).spawn();
    let exec = exec.map(Owned::new).unwrap();
    stop_and_go(pid);
    let out = exec.wait_with_output().unwrap();
    pbox(&["stop", &id]);
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout)), (Some(0), LOOP.1.into()));
}

/// `pbox stop` returns once the journal is whole, however long its end
/// takes to write (a loaded host's disk): the environment took the
/// request, so it isn't killed as a busy one is, its journal cut short.
/// Here the journal is a FIFO, kept full from the wait for the first
/// command until two seconds into the stop: then it replays.
#[test]
fn stop_waits_for_the_journal() {
    let fifo = format!("{}/stop-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (name, pipe, mut journal) = recording_to_a_fifo(&fifo);
    let filled = fill_but_a_wait(&pipe);
    let stop = std::thread::spawn(move || pbox_command().args(["stop", &name]).status().unwrap());
    std::thread::sleep(std::time::Duration::from_secs(2));
    let mut rest = Vec::new();
    drain(&pipe, &mut rest); // the filling: the journal's end goes on
    assert!(stop.join().unwrap().success());
    drain(&pipe, &mut rest);
    journal.extend(&rest[filled..]);
    std::fs::remove_file(&fifo).unwrap();
    std::fs::write(&fifo, journal).unwrap();
    let replay = pbox_command().args(["replay", &fifo]).output().unwrap();
    assert!(replay.status.success(), "{}", String::from_utf8_lossy(&replay.stderr));
}

/// A stop the environment took but couldn't end as it should (here its
/// journal's reader gone, so its next event fails) fails: its journal
/// is cut short. The reader is a `cat` of its own, not an fd of ours: a
/// child another case forks holds a copy of ours until its exec, and a
/// record written then finds a reader.
#[test]
fn a_failed_stop_fails() {
    let tmp = env!("CARGO_TARGET_TMPDIR");
    let fifo = format!("{tmp}/failed-stop-{}.pbox", std::process::id());
    let read = format!("{fifo}.read");
    mkfifo(&fifo);
    let out = std::fs::File::create(&read).unwrap();
    let reader = Command::new("cat").arg(&fifo).stdout(out).spawn().map(Owned::new).unwrap();
    let name = Stopping::start(&["run", "-d", "--journal", &fifo, &pinned("busybox")]);
    until_waiting(|journal| *journal = std::fs::read(&read).unwrap());
    // The reader stopped (before the filling, or its read would take some)
    // and the FIFO full, the stop is taken, and its next record waits
    // until the reader is gone.
    let pid = reader.id() as i32;
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    unsafe { libc::waitpid(pid, &mut 0, libc::WUNTRACED) };
    let filler = std::fs::File::options().write(true).open(&fifo).unwrap();
    fill_but_a_wait(&filler);
    let stop = std::thread::spawn(move || pbox_command().args(["stop", &name]).output().unwrap());
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(reader); // killed
    let stop = stop.join().unwrap();
    let why = String::from_utf8_lossy(&stop.stderr);
    assert!(!stop.status.success() && why.contains("cut short"), "{}: {why}", stop.status);
    std::fs::remove_file(&fifo).unwrap();
    std::fs::remove_file(&read).unwrap();
}

/// A stop the environment can't take within its ten seconds, killed
/// then, fails: its journal is cut short. Here the journal's FIFO is
/// full and nobody reads it during the stop, so the stop's own POLL
/// response waits to be written, before the server takes the request.
#[test]
fn a_killed_stop_fails() {
    use std::os::fd::AsRawFd;
    let fifo = format!("{}/killed-stop-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (name, pipe, _) = recording_to_a_fifo(&fifo);
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) } as usize;
    (&pipe).write_all(&vec![0; size]).unwrap();
    let stop = pbox_command().args(["stop", &name]).output().unwrap();
    let why = String::from_utf8_lossy(&stop.stderr);
    assert!(!stop.status.success() && why.contains("cut short"), "{}: {why}", stop.status);
    assert!(why.contains("within 10 s"), "{why}");
    std::fs::remove_file(&fifo).unwrap();
}

/// A killed stop fails, cut short, when the server's socket is gone by
/// the time it is killed: a sweep (another `pbox ls`'s, a start's) that
/// met the dead server first removed it, and the stop failed with ENOENT
/// (the full CLI run, at load 3-5). The test removes the socket itself
/// once the stop holds its connection (its server's pidfd, taken after
/// the connect), so the race lands every time.
#[test]
fn a_killed_stop_fails_its_socket_swept() {
    use std::os::fd::AsRawFd;
    let fifo = format!("{}/swept-stop-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (name, pipe, _) = recording_to_a_fifo(&fifo);
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) } as usize;
    (&pipe).write_all(&vec![0; size]).unwrap();
    let stop = pbox_command().args(["stop", &name]).stderr(Stdio::piped()).spawn().unwrap();
    let fds = format!("/proc/{}/fd", stop.id());
    let holds_a_pidfd = || {
        let fds = std::fs::read_dir(&fds).into_iter().flatten().flatten();
        let mut links = fds.filter_map(|fd| std::fs::read_link(fd.path()).ok());
        links.any(|link| link == std::path::Path::new("anon_inode:[pidfd]"))
    };
    while !holds_a_pidfd() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let socket = picobox_host::store::data_dir().join(format!("run/{}.sock", &*name));
    std::fs::remove_file(socket.with_extension("json")).unwrap();
    std::fs::remove_file(&socket).unwrap();
    let stop = stop.wait_with_output().unwrap();
    let why = String::from_utf8_lossy(&stop.stderr);
    assert!(!stop.status.success() && why.contains("cut short"), "{}: {why}", stop.status);
    std::fs::remove_file(&fifo).unwrap();
}

/// A stop answers once the journal is whole, before the VM's teardown
/// (closing KVM's VM waits for RCU, 15-20 ms), as `pbox run` exits before
/// it: when the stop returns, the serving process still maps the VM's
/// memory (its RAM, over 1 GiB), which the teardown unmaps last (torn
/// down first, it was gone already, every time). Real time still bounds
/// it, loosely: the maps are read microseconds after the answer, inside
/// the teardown's 15-20 ms. And its name is free at once.
#[test]
fn stop_answers_before_the_teardown() {
    use std::os::fd::AsRawFd;
    let name = format!("teardown-{}", std::process::id());
    let env = start(&["--name", &name, &pinned("busybox")]);
    let _env = Stopping(name.clone());
    // The server, as `Env::stop` finds it; the connection, empty, it ignores.
    let s = std::os::unix::net::UnixStream::connect(&env.socket).unwrap();
    let mut server: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let opt = (&raw mut server).cast();
    let fd = s.as_raw_fd();
    let got = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, opt, &mut len) };
    assert_eq!(got, 0, "{}", std::io::Error::last_os_error());
    drop(s);
    env.stop().unwrap();
    // Gone (its process exited too), it reads as empty.
    let maps = std::fs::read_to_string(format!("/proc/{}/maps", server.pid)).unwrap_or_default();
    let size = |line: &str| {
        let range = line.split_whitespace().next().unwrap();
        let (from, to) = range.split_once('-').unwrap();
        u64::from_str_radix(to, 16).unwrap() - u64::from_str_radix(from, 16).unwrap()
    };
    let ram = maps.lines().any(|line| size(line) >= 1 << 30);
    assert!(ram, "the VM was gone when the stop returned:\n{maps}");
    start(&["--name", &name, &pinned("busybox")]).stop().unwrap();
}

/// A name holding '/' is refused before anything is made: its socket and
/// record would be outside run/ (`../x`), or nowhere one can make (`/x`).
#[test]
fn a_name_with_a_slash_is_refused() {
    let data = picobox_host::store::data_dir();
    let outside = format!("../slashed-{}", std::process::id());
    for name in [&*outside, "/slashed"] {
        let run = pbox_command().args(["run", "-d", "--name", name, &pinned("busybox")]).output();
        let run = run.unwrap();
        let why = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success() && why.contains("'/'"), "{name}: {why}");
    }
    let made = data.join(format!("slashed-{}.json", std::process::id()));
    assert!(!made.exists(), "a record outside run/: {}", made.display());
}

/// A recorded environment of busybox (its name) at its first wait for a
/// command, journaling to the FIFO `fifo`, and the journal so far. The
/// FIFO's ends are ours, read and write (so pbox's open finds a reader,
/// and ours never an end), not blocking.
fn recording_to_a_fifo(fifo: &str) -> (Stopping, std::fs::File, Vec<u8>) {
    use std::os::unix::fs::OpenOptionsExt;
    mkfifo(fifo);
    let mut ends = std::fs::File::options();
    let pipe = ends.read(true).write(true).custom_flags(libc::O_NONBLOCK).open(fifo).unwrap();
    let name = Stopping::start(&["run", "-d", "--journal", fifo, &pinned("busybox")]);
    let journal = until_waiting(|journal| drain(&pipe, journal));
    (name, pipe, journal)
}

/// Fill the empty FIFO `pipe` but for room for the POLL's response a stop
/// wakes (32 bytes), journaled before the stop is taken: the bytes put
/// in. Whole pages, then all but 38 bytes of the last, which a write
/// small enough fills up first.
fn fill_but_a_wait(pipe: &std::fs::File) -> usize {
    use std::os::fd::AsRawFd;
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) } as usize;
    let mut writer = pipe;
    writer.write_all(&vec![0; size - 38]).unwrap();
    size - 38
}

fn mkfifo(path: &str) {
    let _ = std::fs::remove_file(path);
    let path = std::ffi::CString::new(path).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

/// The journal `read` gives (into what it has read so far), once it is at
/// the environment's first wait for a command: init has found CONTROL
/// empty (a RECV's none yet, -EAGAIN) twice, once before its first wait
/// and once after the busybox entrypoint's exit (its SIGCHLD) ends that
/// wait; then nothing more is written until a client asks. A count, as
/// the guest is deterministic, not a pause in the writing: a VMM thread
/// preempted between the two reads makes a pause of any length, and a
/// 10 ms one let the second read land after a test's filling.
fn until_waiting(mut read: impl FnMut(&mut Vec<u8>)) -> Vec<u8> {
    let mut journal = Vec::new();
    let none_yet = -libc::EAGAIN as i64;
    let reads_before_the_wait = 2;
    let waiting = |journal: &[u8]| {
        picobox_host::journal::parse(journal).is_ok_and(|(_, events)| {
            let responses = events_of(events);
            let empty_reads = responses.iter().filter(|(result, _)| *result == none_yet).count();
            empty_reads >= reads_before_the_wait
        })
    };
    while !waiting(&journal) {
        std::thread::sleep(std::time::Duration::from_millis(10));
        read(&mut journal);
    }
    journal
}

/// What `pipe` (not blocking) holds now, into `into`.
fn drain(mut pipe: &std::fs::File, into: &mut Vec<u8>) {
    let mut buf = [0; 1 << 16];
    while let Ok(n) = io::Read::read(&mut pipe, &mut buf) {
        into.extend(&buf[..n]);
    }
}

/// A live environment's clock catches up to the host's when a command
/// comes, as real time passes between an agent's steps.
#[test]
fn commands_bring_the_time() {
    let name = format!("clock-{}", std::process::id());
    let _env = Stopping::run(&["--name", &name, &pinned("busybox")]);
    let date: u64 = pbox(&["exec", &name, "date", "+%s"]).trim().parse().unwrap();
    pbox(&["stop", &name]);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap().as_secs();
    assert!(date + 5 >= now && date <= now, "date {date}, host {now}");
}

/// A client killed while writing its request (a `pbox exec -i` with a
/// large stdin) leaves it cut short: the environment drops it, not taking
/// the next client's bytes as its rest, and the next command runs. Here the request is `x`, the length
/// of the whole, and half of it.
#[test]
fn a_request_cut_short_is_dropped() {
    let id = format!("cut-{}", std::process::id());
    let _env = Stopping::run(&["--name", &id, &pinned("busybox")]);
    let socket = picobox_host::store::data_dir().join(format!("run/{id}.sock"));
    let request = b"\n2\necho\ncut\n0\n";
    let mut cut = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    let len = (request.len() as u64).to_le_bytes();
    cut.write_all(&[&b"x"[..], &len, &request[..7]].concat()).unwrap();
    drop(cut);
    let exec = |args: &[&str]| {
        let mut timeout = Command::new("timeout");
        timeout.args(["10", env!("CARGO_BIN_EXE_pbox"), "exec", &id]).args(args);
        timeout.output().unwrap()
    };
    let after = exec(&["echo", "ok"]);
    // Taken as the rest, the cut request's garbage may never read its
    // stdin again, and a stop taken then would wait for good.
    let mut stop = Command::new("timeout");
    stop.args(["10", env!("CARGO_BIN_EXE_pbox"), "stop", &id]);
    if !stop.status().unwrap().success() {
        Command::new("pkill")
            .args(["-KILL", "-f", "--", &format!("--name {id} ")])
            .status()
            .unwrap();
        let _ = std::fs::remove_file(&socket);
    }
    assert_eq!((after.status.code(), &after.stdout[..]), (Some(0), &b"ok\n"[..]));
}

/// Each guest socket is two of the host's fds in the environment's
/// process: under a soft limit of 1024 (systemd's default, many
/// containers'), a guest's 600 UDP sockets (connect sends nothing) all
/// open, held by a child in the background, and the next command runs.
#[test]
fn many_sockets_under_a_low_fd_limit() {
    use std::os::unix::process::CommandExt;
    let id = format!("fds-{}", std::process::id());
    let mut run = detached(&["--name", &id, &pinned("python")]);
    let _env = Stopping(id.clone());
    let soft_limit = || {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        limit.rlim_cur = 1024;
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
        Ok(())
    };
    unsafe { run.pre_exec(soft_limit) };
    served(&mut run);
    let script = "import os, socket, time
held = []
try:
    for _ in range(600):
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u.connect(('8.8.8.8', 53))
        held.append(u)
except OSError as e:
    print(e)
print(len(held), flush=True)
if os.fork() == 0:
    time.sleep(1000)";
    let exec = |args: &[&str]| {
        let mut timeout = Command::new("timeout");
        timeout.args(["20", env!("CARGO_BIN_EXE_pbox"), "exec", &id]).args(args);
        timeout.output().unwrap()
    };
    let opened = exec(&["python3", "-c", script]);
    let after = exec(&["true"]);
    let mut stop = Command::new("timeout");
    stop.args(["10", env!("CARGO_BIN_EXE_pbox"), "stop", &id]);
    if !stop.status().unwrap().success() {
        let pattern = format!("--name {id} ");
        Command::new("pkill").args(["-KILL", "-f", "--", &pattern]).status().unwrap();
        let _ =
            std::fs::remove_file(picobox_host::store::data_dir().join(format!("run/{id}.sock")));
    }
    assert_eq!(String::from_utf8_lossy(&opened.stdout), "600\n");
    assert_eq!(after.status.code(), Some(0), "{}", String::from_utf8_lossy(&after.stderr));
}

/// `pbox run -d` lets go of the fds its caller left open: a launcher's
/// build lock (fd 10, flock'd, not close-on-exec) stayed held for as long
/// as the environment lived. The file is this run's own and the check is
/// the server's fd table, not the lock: a lock could be held by anything
/// else that has the file open (another run's pbox, a test's fork).
#[test]
fn an_environment_drops_inherited_fds() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    let id = format!("inherited-{}", std::process::id());
    let file = format!("{}/{id}", env!("CARGO_TARGET_TMPDIR"));
    std::fs::File::create(&file).unwrap();
    let mut run = detached(&["--name", &id, &pinned("busybox")]);
    let _env = Stopping(id.clone());
    const INHERITED: i32 = 77; // not one a launcher's shell picks (10 up)
    // Opened in pbox's process alone, so no fork of ours has it.
    let path = std::ffi::CString::new(file.as_str()).unwrap();
    let open = move || match unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) } {
        -1 => Err(io::Error::last_os_error()),
        fd => match unsafe { libc::dup2(fd, INHERITED) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        },
    };
    unsafe { run.pre_exec(open) };
    served(&mut run);
    let server = Command::new("pgrep").args(["-f", "--", &format!("--name {id} ")]).output();
    let server = String::from_utf8(server.unwrap().stdout).unwrap();
    let inode = |m: &std::fs::Metadata| (m.dev(), m.ino());
    let ours = inode(&std::fs::metadata(&file).unwrap());
    let fds = std::fs::read_dir(format!("/proc/{}/fd", server.trim())).map(|fds| {
        let open = fds.filter_map(|fd| std::fs::metadata(fd.ok()?.path()).ok());
        open.filter(|m| inode(m) == ours).count()
    });
    pbox(&["stop", &id]);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(fds.unwrap(), 0, "the environment holds the caller's file");
}

/// `pbox exec`'s options, as mini-swe-agent passes them: `-w` the
/// command's directory, each `-e K=V` a variable of its environment, and
/// `-i` its stdin.
#[test]
fn exec_options() {
    let name = format!("exec-{}", std::process::id());
    let _env = Stopping::run(&["--name", &name, &pinned("busybox")]);
    let script = "pwd; echo \"$A,$B\"";
    let options = ["exec", "-w", "/tmp", "-e", "A=1", "-e", "B=two words", &name, "sh", "-c"];
    let set = pbox(&[&options[..], &[script]].concat());
    let unset = pbox(&["exec", &name, "sh", "-c", script]);
    let mut cat = pbox_command()
        .args(["exec", "-i", &name, "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    cat.stdin.take().unwrap().write_all(b"in\n").unwrap();
    let cat = cat.wait_with_output().unwrap();
    pbox(&["stop", &name]);
    assert_eq!((set.as_str(), unset.as_str()), ("/tmp\n1,two words\n", "/\n,\n"));
    assert_eq!(String::from_utf8(cat.stdout).unwrap(), "in\n");
}

/// `pbox exec -it` from a host pty of 30x100: the guest's command
/// is on a terminal of 24x80 all the same, what is typed reaches it (the
/// local tty raw: `\r` goes as itself, the guest's ICRNL making it
/// `\n`), and its exit code comes back; the host tty is as it was after;
/// and the recorded session replays.
#[test]
fn exec_on_a_terminal() {
    let journal = format!("{}/terminal-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &pinned("busybox")]);
    let name: &str = &name;
    let script = "tty; stty size; read line; echo \"got $line\"; exit 3";
    let terminal = Terminal::new(&["exec", "-it", name, "sh", "-c", script], [30, 100]);
    terminal.wait_for("24 80\r\n");
    terminal.type_in(b"hello\r");
    let (ended, shown, restored) = terminal.end();
    pbox(&["stop", name]);
    assert!(shown.starts_with("/dev/pts/"), "{shown:?}");
    assert!(shown.contains("\r\n24 80\r\nhello\r\ngot hello\r\n"), "{shown:?}");
    assert_eq!((ended.code(), restored), (Some(3), true));
    assert!(pbox(&["replay", &journal]).contains("got hello"));
}

/// A ^C typed on `pbox exec -it` (the byte 0x03, the local tty raw)
/// interrupts the command, as a terminal's ISIG does: its group gets
/// SIGINT, and the code is 128 + 2.
#[test]
fn a_typed_interrupt_ends_the_command() {
    let name = Stopping::run(&[&pinned("busybox")]);
    let name: &str = &name;
    let script = "echo ready; exec sleep 100";
    let terminal = Terminal::new(&["exec", "-it", name, "sh", "-c", script], [24, 80]);
    terminal.wait_for("ready");
    terminal.type_in(b"\x03");
    let (ended, _, restored) = terminal.end();
    pbox(&["stop", name]);
    assert_eq!((ended.code(), restored), (Some(130), true));
}

/// A SIGTERM or SIGHUP to `pbox exec -it` restores the host tty before
/// it ends `pbox`, by that signal, as ssh's does.
#[test]
fn a_signalled_exec_restores_the_tty() {
    use std::os::unix::process::ExitStatusExt;
    let name = Stopping::run(&[&pinned("busybox")]);
    let name: &str = &name;
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let script = "echo ready; exec sleep 100";
        let terminal = Terminal::new(&["exec", "-it", name, "sh", "-c", script], [24, 80]);
        terminal.wait_for("ready");
        // SAFETY: kill reads no memory.
        assert_eq!(unsafe { libc::kill(terminal.pbox.id() as i32, signal) }, 0);
        let (ended, _, restored) = terminal.end();
        assert_eq!((ended.signal(), restored), (Some(signal), true));
    }
    pbox(&["stop", name]);
}

/// Docker's cases: `-it` with stdin no tty fails, exit 1; `-t` alone runs
/// on a terminal with nothing typed, 24x80.
#[test]
fn exec_t_without_a_tty() {
    let name = Stopping::run(&[&pinned("busybox")]);
    let name: &str = &name;
    let it = pbox_command().args(["exec", "-it", name, "true"]).output().unwrap();
    let t = pbox_command().args(["exec", "-t", name, "sh", "-c", "tty; stty size"]).output();
    let t = t.unwrap();
    pbox(&["stop", name]);
    let refused = String::from_utf8_lossy(&it.stderr);
    assert_eq!((refused.trim(), it.status.code()), ("the input device is not a TTY", Some(1)));
    let shown = String::from_utf8_lossy(&t.stdout);
    assert!(shown.starts_with("/dev/pts/") && shown.ends_with("\r\n24 80\r\n"), "{shown:?}");
    assert_eq!(t.status.code(), Some(0));
}

/// `pbox exec -t`'s command has a TERM, as tmux needs, docker's: `xterm`
/// unless the environment sets one, the client's never passed; an `-e
/// TERM=` wins; without `-t`, none.
#[test]
fn exec_t_term_as_docker() {
    let plain = Stopping::run(&[&pinned("busybox")]);
    // A run's `-e` is the environment's, as an image's Env is.
    let own = Stopping::run(&["-e", "TERM=vt100", &pinned("busybox")]);
    let term = |name: &str, options: &[&str]| {
        let mut exec = pbox_command();
        exec.env("TERM", "screen");
        let args = [&["exec"], options, &[name, "sh", "-c", "echo \"[$TERM]\""]].concat();
        String::from_utf8(exec.args(args).output().unwrap().stdout).unwrap()
    };
    assert_eq!(term(&plain, &["-t"]), "[xterm]\r\n");
    assert_eq!(term(&own, &["-t"]), "[vt100]\r\n");
    assert_eq!(term(&plain, &["-t", "-e", "TERM=foo"]), "[foo]\r\n");
    assert_eq!(term(&own, &["-t", "-e", "TERM=foo"]), "[foo]\r\n");
    assert_eq!(term(&plain, &[]), "[]\n");
}

/// All a terminal shows arrives, what is still in it at its command's end
/// too: 1 MiB of zeros in one write of dd's, dd the command itself, so
/// its end follows its last bytes with no shell between.
#[test]
fn exec_t_shows_all_of_a_large_output() {
    let name = Stopping::run(&[&pinned("busybox")]);
    let name: &str = &name;
    let dd = "exec dd if=/dev/zero bs=1048576 count=1 2>/dev/null";
    let shown = pbox_command().args(["exec", "-t", name, "sh", "-c", dd]).output().unwrap();
    pbox(&["stop", name]);
    let zeros = shown.stdout.iter().filter(|&&b| b == 0).count();
    assert_eq!((shown.stdout.len(), zeros), (1 << 20, 1 << 20));
}

/// `pbox` with a host pty's terminal end as its stdio, what the master
/// shows read as it comes, and the terminal's modes before it ran.
struct Terminal {
    master: std::fs::File,
    terminal: std::fs::File,
    before: [libc::tcflag_t; 3],
    pbox: Owned,
    shown: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    reader: std::thread::JoinHandle<()>,
}

impl Terminal {
    fn new(args: &[&str], [rows, cols]: [u16; 2]) -> Terminal {
        use std::os::fd::FromRawFd;
        let (mut master, mut terminal) = (0, 0);
        let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        let (no_name, no_termios) = (std::ptr::null_mut(), std::ptr::null());
        // SAFETY: openpty writes the two fds, and reads `size` alone.
        let opened =
            unsafe { libc::openpty(&mut master, &mut terminal, no_name, no_termios, &size) };
        assert_eq!(opened, 0);
        // SAFETY: two new fds, owned by nothing else.
        let [master, terminal] =
            [master, terminal].map(|fd| unsafe { std::fs::File::from_raw_fd(fd) });
        let before = modes(&terminal);
        let stdio = || Stdio::from(terminal.try_clone().unwrap());
        let mut pbox = pbox_command();
        pbox.args(args).stdin(stdio()).stdout(stdio()).stderr(stdio());
        let pbox = pbox.spawn().map(Owned::new).unwrap();
        let shown = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut from, into) = (master.try_clone().unwrap(), shown.clone());
        let reader = std::thread::spawn(move || {
            let mut buf = [0; 4096];
            // Its end: EIO, once no terminal end is open.
            while let Ok(n @ 1..) = io::Read::read(&mut from, &mut buf) {
                into.lock().unwrap().extend(&buf[..n]);
            }
        });
        Terminal { master, terminal, before, pbox, shown, reader }
    }

    fn wait_for(&self, text: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !String::from_utf8_lossy(&self.shown.lock().unwrap()).contains(text) {
            assert!(std::time::Instant::now() < deadline, "no {text:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn type_in(&self, bytes: &[u8]) {
        (&self.master).write_all(bytes).unwrap();
    }

    /// How it ended, what was shown, and whether the terminal's modes are
    /// as they were before.
    fn end(mut self) -> (std::process::ExitStatus, String, bool) {
        let ended = self.pbox.wait().unwrap();
        let restored = modes(&self.terminal) == self.before;
        // The last terminal end closed, the reader reads all to EIO.
        drop(self.terminal);
        self.reader.join().unwrap();
        let shown = String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned();
        (ended, shown, restored)
    }
}

/// A terminal's input, output and local modes.
fn modes(terminal: &std::fs::File) -> [libc::tcflag_t; 3] {
    use std::os::fd::AsRawFd;
    // SAFETY: a termios is integers alone; tcgetattr fills it.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes the termios `t` is.
    assert_eq!(unsafe { libc::tcgetattr(terminal.as_raw_fd(), &mut t) }, 0);
    [t.c_iflag, t.c_oflag, t.c_lflag]
}

/// pid 1 is our init (`/pbox-init`, as `ps` and /proc/1/cmdline show
/// it), and an orphan's parent; the image's command runs in the background,
/// its output dropped, the environment living on after it ends, or after
/// one that isn't there, unsaid.
#[test]
fn pid_1_is_our_init() {
    let name = format!("init-{}", std::process::id());
    let entrypoint = "echo out; echo err >&2; echo started > /tmp/e";
    let _env = Stopping::start(&[
        "run",
        "-d",
        "--name",
        &name,
        &pinned("busybox"),
        "sh",
        "-c",
        entrypoint,
    ]);
    let script = "cat /proc/1/cmdline; echo; ps -o pid,args | grep -c '^ *1 /pbox-init'; \
        (sh -c 'sleep 0.2; grep PPid /proc/self/status' &) ; sleep 0.5; cat /tmp/e";
    let shown = pbox_command().args(["exec", &name, "sh", "-c", script]).output().unwrap();
    pbox(&["stop", &name]);
    let out = String::from_utf8_lossy(&shown.stdout);
    assert_eq!(out, "/pbox-init\0\n1\nPPid:\t1\nstarted\n");
    assert_eq!((shown.stderr.as_slice(), shown.status.code()), (&b""[..], Some(0)));
    let none = Stopping::start(&["run", "-d", &pinned("busybox"), "nosuch"]);
    let next = pbox_command().args(["exec", &none, "echo", "next"]).output().unwrap();
    pbox(&["stop", &none]);
    assert_eq!((next.stdout.as_slice(), next.stderr.as_slice()), (&b"next\n"[..], &b""[..]));
}

/// A command stuck for good (a thread waiting on a lock it holds, nothing
/// else to run) doesn't end the environment: init still awaits CONTROL,
/// so no thread is blocked for good. Its client waits until it gives up
/// (a harness's timeout), and the command is then cancelled, the next one
/// running.
#[test]
fn a_stuck_command_is_cancelled() {
    let name = Stopping::run(&[&pinned("python")]);
    let stuck = "import threading; l = threading.Lock(); l.acquire(); l.acquire()";
    let client = pbox_command().args(["exec", &name, "python3", "-c", stuck]).spawn();
    let client = client.map(Owned::new).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1000));
    drop(client); // killed, as by the harness's timeout
    let after = pbox_command().args(["exec", &name, "echo", "alive"]).output().unwrap();
    pbox(&["stop", &name]);
    assert_eq!((after.status.success(), after.stdout.as_slice()), (true, &b"alive\n"[..]));
}

/// An image reference that starts with `-` is an option pbox doesn't
/// know, refused (exit 2) before any pull: `pbox run --bogus` once asked
/// docker.io for `library/--bogus`. Its registry requests go to a proxy
/// that refuses them (the discard port), so even a pbox that pulled would
/// reach no network. `--addr`, `--publish`'s old name, is one too (no alias).
#[test]
fn an_unknown_option_is_no_image() {
    let old_addr = ["run", "-d", "--addr", "127.1.0.1", "true"];
    for args in
        [&["run", "--bogus"][..], &["run", "-d", "--bogus", "true"], &["pull", "-x"], &old_addr]
    {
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

/// A VM's RAM below 64 MiB or above 63 GiB, or a command past the boot block's 512 KiB
/// (the call area, HYPERCALL_AREA), fails before the VM is made, saying
/// why (`picobox_host::boot`).
#[test]
fn ram_and_command_must_fit() {
    let fails = |args: &[&str]| {
        let out = pbox_command().arg("run").args(args).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    let (code, why) = fails(&["-m", "32m", &pinned("busybox"), "true"]);
    assert_eq!(code, Some(1));
    assert!(why.contains("a VM's RAM is 64 MiB or more"), "{why}");
    let (code, why) = fails(&["-m", "64g", &pinned("busybox"), "true"]);
    assert_eq!(code, Some(1));
    assert!(why.contains("and 63 GiB at most"), "{why}");
    let long = "x".repeat(120 << 10); // under the host's MAX_ARG_STRLEN
    let (code, why) = fails(&[&[&pinned("busybox")[..], "true"][..], &[&long[..]; 5]].concat());
    assert_eq!(code, Some(1));
    assert!(why.contains("the command and its environment are too long"), "{why}");
}

/// A command near the boot block's 512 KiB (four arguments of 120 KiB,
/// each under Linux's MAX_ARG_STRLEN) boots, its program finding every
/// byte: the kernel reads the boot block out of the call area before its
/// first call writes there (here the console's, `--console`, and stdin's read,
/// whose response is that read's alone); and its journal replays it the
/// same.
#[test]
fn a_command_near_the_boot_limit() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/long.pbox"));
    let args: Vec<String> =
        (0..4u8).map(|i| ((b'a' + i) as char).to_string().repeat(120 << 10)).collect();
    let script = "read line; echo $line $#; for a; do echo ${#a} $(printf %.1s \"$a\"); done";
    let cmd = [&pinned("busybox"), "sh", "-c", script, "sh"];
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

/// Out of memory (`-m 128m`), the run ends, killed (137), whether pid 1
/// or the kernel (a read into its memory) touches the page: not a kernel
/// panic; another process's touch ends that process alone.
/// Files are in that memory too, as Docker's memory cgroup counts tmpfs
/// and the page cache, but a write past it is ENOSPC, and the run goes on.
#[test]
fn out_of_memory() {
    // `sh` reads its commands on stdin, as a live environment's does: the
    // kernel gives memory back at each read.
    let run_in = |memory: &str, command: &[&str], stdin: &str| {
        let mut child = pbox_command()
            .args(["run", "-i", "-m", memory, &pinned("python")])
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
    assert_eq!(run(grab), (Some(137), String::new()));
    // The kernel's copy into fresh memory (a read) runs out instead.
    let read = "open('/dev/zero', 'rb', buffering=0).readinto(bytearray(200 << 20))";
    assert_eq!(run(read), (Some(137), String::new()));
    // Shared anonymous memory counts too (a file, but in RAM), and its
    // frames are freed when its last mapping goes. A page it can't be given
    // fails the process (the copy's EFAULT, as memory.md's shared mapping's
    // SIGBUS), and the run goes on; the heap's own end is
    // `the_heaps_end_ends_the_run`'s.
    let shared =
        "import mmap; open('/dev/zero', 'rb', buffering=0).readinto(mmap.mmap(-1, 200 << 20))";
    assert_eq!(run(shared), (Some(1), String::new()));
    let again = "import mmap\nfor i in range(5):\n    m = mmap.mmap(-1, 64 << 20)\n    m[::4096] = b'x' * (16 << 10)\n    m.close()\nprint('ok')";
    assert_eq!(run(again), (Some(0), "ok\n".into()));
    // A file that fills it: ENOSPC (28), and once it is deleted its pages
    // serve the next.
    let fill = "import os\nf = open('/tmp/f', 'wb', buffering=0)\ntry:\n    while True: f.write(b'x' * (1 << 20))\nexcept OSError as e: f.close(); print(e.errno, 64 < os.path.getsize('/tmp/f') >> 20 < 128)\nos.remove('/tmp/f')\nopen('/tmp/g', 'wb').write(b'x' * (16 << 20))\nprint('ok')";
    assert_eq!(run(fill), (Some(0), "28 True\nok\n".into()));
    // In a shell that goes on (a live environment's), the child is killed
    // and the shell goes on (once, the run ended here too).
    let child = format!("python3 -c \"{grab}\"\necho $?\n");
    assert_eq!(run_in("128m", &["sh"], &child), (Some(0), "137\n".into()));
    // The limit is on what is in use, not the most ever used: frames a
    // program freed serve the kernel's heap after it (150,000 files' nodes
    // once 110 MiB is freed; the heap grew only into frames never handed
    // out, and the run ended).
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
    let args = ["run", "--console", "-m", "64m", &pinned("python"), "python3", "-c", make];
    let out = pbox_command().args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(137), "{stderr}");
    assert!(stderr.contains("out of memory: the run ends, killed"), "{stderr}");
}

/// Pid 1 (`pbox run`'s program, exec'd in init's place) out of memory at
/// its own page fault is killed as any process is, its end the run's
/// (137), and the console says why.
#[test]
fn pid_1_out_of_memory_says_why() {
    let grab = "x = bytearray(300 << 20); x[::4096] = b'x' * len(x[::4096])";
    let args = ["run", "--console", "-m", "128m", &pinned("python"), "python3", "-c", grab];
    let out = pbox_command().args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(137), "{stderr}");
    assert!(stderr.contains("out of memory: pid 1 killed"), "{stderr}");
}

/// A snapshot keeps an environment's state, memory and files: a branch of
/// it starts in it, its next pid the same, and goes on apart (and `pbox
/// branch` of that prints a name the client opens); a snapshot runs no
/// command; a stopped snapshot is gone, and so is a stopped environment.
#[test]
fn snapshot_and_branch() {
    use picobox_host::env::Env;
    let data = picobox_host::store::data_dir();
    let env = start(&[&pinned("busybox")]);
    let _env = Stopping(env.name().to_owned());
    let run = |env: &Env, cmd: &str| {
        let mut out = Vec::new();
        let argv = ["sh".into(), "-c".into(), cmd.into()];
        let (code, ..) =
            env.exec("", "", &argv, &[], 0, None, None, &mut out, &mut io::sink()).unwrap();
        assert_eq!(code, 0, "{cmd}");
        String::from_utf8(out).unwrap()
    };
    run(&env, "echo kept > /f");
    let snapshot = env.snapshot().unwrap();
    let _snapshot = Stopping(snapshot.name().to_owned());
    // Only an environment runs commands: a snapshot's name is none.
    let ran = pbox_command().args(["exec", snapshot.name(), "true"]).output().unwrap();
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(!ran.status.success() && err.contains("no such environment"), "{err}");
    // Nor snapshots: a snapshot of one fails.
    let again = pbox_command().args(["snapshot", snapshot.name()]).output().unwrap();
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(!again.status.success() && err.contains("the snapshot failed"), "{err}");
    let pid = run(&env, "echo $$; echo changed > /f");
    let id = env.name().to_owned();
    let copy = snapshot.branch().unwrap();
    let _copy = Stopping(copy.name().to_owned());
    assert_eq!(run(&copy, "echo $$; cat /f"), format!("{pid}kept\n"));
    run(&copy, "echo copy > /f");
    assert_eq!(run(&env, "cat /f"), "changed\n");
    // `pbox branch` of an environment prints the copy's name.
    let cli = Env::open(&data, pbox(&["branch", copy.name()]).trim()).unwrap();
    let _cli = Stopping(cli.name().to_owned());
    assert_eq!(run(&cli, "cat /f"), "copy\n");
    cli.stop().unwrap();
    // `pbox branch --copies` of a snapshot prints each copy's name.
    let names = pbox(&["branch", snapshot.name(), "--copies", "2"]);
    let copies: Vec<Stopping> = names.lines().map(|name| Stopping(name.to_owned())).collect();
    assert_eq!(copies.len(), 2, "{names}");
    for copy in &copies {
        assert_eq!(run(&Env::open(&data, &copy.0).unwrap(), "cat /f"), "kept\n");
    }
    drop(copies);

    snapshot.stop().unwrap();
    assert!(
        picobox_host::env::Snapshot::open(&data, snapshot.name()).is_err(),
        "the snapshot is left"
    );
    assert!(snapshot.branch().is_err(), "a stopped snapshot branched");
    assert_eq!(run(&copy, "cat /f"), "copy\n");
    copy.stop().unwrap();
    env.stop().unwrap();
    assert!(Env::open(&data, &id).is_err(), "a stopped environment is left");
}

/// `pbox stop` of a snapshot's name stops it: `pbox ps` lists it no more.
#[test]
fn a_snapshot_stops_by_name() {
    let _alone = sweeps_alone(); // `pbox ps` sweeps run/
    let env = Stopping::run(&[&pinned("busybox")]);
    let snapshot = Stopping::start(&["snapshot", &env]);
    assert!(pbox(&["ps"]).contains(&*snapshot), "the snapshot isn't listed");
    let stopped = pbox_command().args(["stop", &snapshot]).output().unwrap();
    assert!(stopped.status.success(), "{}", String::from_utf8_lossy(&stopped.stderr));
    assert!(!pbox(&["ps"]).contains(&*snapshot), "a stopped snapshot is listed");
}

/// `pbox branch --copies 3` of an environment makes three live copies,
/// each answering an exec.
#[test]
fn an_environment_branches_into_copies() {
    let env = Stopping::run(&[&pinned("busybox")]);
    let names = pbox(&["branch", &env, "--copies", "3"]);
    let copies: Vec<Stopping> = names.lines().map(|name| Stopping(name.to_owned())).collect();
    assert_eq!(copies.len(), 3, "{names}");
    for copy in &copies {
        assert_eq!(pbox(&["exec", copy, "echo", "up"]), "up\n", "{}", copy.0);
    }
}

/// A snapshot out of fds (its accept EMFILE) waits for one without
/// spinning: a second of a branch waiting costs it little CPU, and the
/// branch is answered once fds are there again.
#[test]
fn a_snapshot_out_of_fds_waits_idle() {
    let data = picobox_host::store::data_dir();
    let env = start(&[&pinned("busybox")]);
    let _env = Stopping(env.name().to_owned());
    let snapshot = env.snapshot().unwrap();
    let _snapshot = Stopping(snapshot.name().to_owned());
    // Its server's pid from its record (read, not listed: a list sweeps).
    let record = data.join("run").join(format!("{}.json", snapshot.name()));
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let pid = record["pid"].as_i64().unwrap() as i32;
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, std::ptr::null(), &mut limit) };
    // Its limit at its lowest free fd, so no new one (not 0, which a poll
    // of one fd is past, EINVAL).
    let fd = |entry: io::Result<std::fs::DirEntry>| entry.unwrap().file_name().into_string();
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
    let open: Vec<u64> = fds.map(|e| fd(e).unwrap().parse().unwrap()).collect();
    let free = (0..).find(|fd| !open.contains(fd)).unwrap();
    let no_fds = libc::rlimit { rlim_cur: free, rlim_max: limit.rlim_max };
    unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &no_fds, std::ptr::null_mut()) };
    // utime and stime, its stat's 14th and 15th fields, in clock ticks.
    let cpu = || {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let (_, fields) = stat.rsplit_once(") ").unwrap();
        let fields: Vec<&str> = fields.split(' ').collect();
        let tick = |n: usize| fields[n - 3].parse::<u64>().unwrap();
        tick(14) + tick(15)
    };
    let again = picobox_host::env::Snapshot::open(&data, snapshot.name()).unwrap();
    let branching = std::thread::spawn(move || again.branch());
    std::thread::sleep(std::time::Duration::from_millis(200));
    let before = cpu();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let spent = cpu() - before;
    unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, std::ptr::null_mut()) };
    let copy = branching.join().unwrap().unwrap();
    let _copy = Stopping(copy.name().to_owned());
    assert!(spent < 10, "{spent} ticks of a second spent waiting");
}

/// `pbox ps` lists environments and snapshots as a tree by parent: a
/// branch and a snapshot under the environment, a branch of the snapshot
/// under that, each copy at the index it was copied at, and `pbox ls`
/// is the same; `--json` gives each record. Once the environment is
/// stopped, its copies are listed under its name, marked gone.
#[test]
fn ps_shows_the_tree_by_parent() {
    let _alone = sweeps_alone();
    let image = pinned("busybox");
    let env = served(&mut detached(&[&image]));
    let _env = Stopping(env.clone());
    pbox(&["exec", &env, "true"]);
    let branch = pbox(&["branch", &env]).trim().to_owned();
    let snapshot = pbox(&["snapshot", &env]).trim().to_owned();
    let started = pbox(&["branch", &snapshot]).trim().to_owned();
    let _copies = [branch.clone(), snapshot.clone(), started.clone()].map(Stopping);
    // Ours, by name: other tests' run beside.
    let records = || -> std::collections::HashMap<String, serde_json::Value> {
        let lines = pbox(&["ps", "--json"]);
        let records = lines.lines().map(|line| serde_json::from_str(line).unwrap());
        records.map(|r: serde_json::Value| (r["name"].as_str().unwrap().to_owned(), r)).collect()
    };
    let listed = records();
    assert!(listed[&env]["parent"].is_null(), "{}", listed[&env]);
    assert_eq!(listed[&env]["image"], *image);
    assert!(listed[&env]["memory"].as_u64().unwrap() > 0, "{}", listed[&env]);
    for (copy, source) in [(&branch, &env), (&snapshot, &env), (&started, &snapshot)] {
        let parent = &listed[copy]["parent"];
        assert_eq!(parent["name"], **source, "{copy}: {parent}");
        assert!(parent["index"].as_u64().unwrap() > 0, "{copy}: {parent}");
    }
    let tree = pbox(&["ps"]);
    // Started seconds ago: in the record since 1970, in the tree as an age.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let ago = now.unwrap().as_secs() - listed[&env]["started"].as_u64().unwrap();
    assert!(ago < 600, "{}", listed[&env]);
    let line = tree.lines().nth(line_of(&tree, &env).0).unwrap();
    let age = line.split("  ").nth(2).unwrap();
    let seconds = age.strip_suffix('s').and_then(|n| n.parse::<u64>().ok());
    assert!(seconds.is_some_and(|n| n < 60) || age.ends_with('m'), "{line}");
    // Ours the same (others' start and stop meanwhile).
    let ls = pbox(&["ls"]);
    for name in [&env, &branch, &snapshot, &started] {
        assert_eq!(line_of(&tree, name).1, line_of(&ls, name).1, "{tree}{ls}");
    }
    let (root, branched) = (line_of(&tree, &env), line_of(&tree, &branch));
    let (kept, from_kept) = (line_of(&tree, &snapshot), line_of(&tree, &started));
    assert_eq!([root.1, branched.1, kept.1, from_kept.1], [0, 2, 2, 4], "{tree}");
    assert!((root.0 + 1..=root.0 + 3).contains(&branched.0), "{tree}");
    assert!(kept.0 > root.0 && from_kept.0 == kept.0 + 1, "{tree}");
    // Each environment at an address of its own, the snapshot at none.
    let addrs = [&env, &branch, &started].map(|name| listed[name]["addr"].as_str().unwrap());
    let distinct: std::collections::HashSet<_> = addrs.iter().collect();
    assert_eq!(distinct.len(), 3, "{addrs:?}");
    assert!(listed[&snapshot]["addr"].is_null(), "{}", listed[&snapshot]);
    let index = &listed[&branch]["parent"]["index"];
    assert!(tree.lines().nth(branched.0).unwrap().ends_with(&format!("at {index}")), "{tree}");

    pbox(&["stop", &env]);
    let listed = records();
    assert!(!listed.contains_key(&env), "a stopped environment listed");
    assert_eq!(listed[&branch]["parent"]["name"], *env);
    let tree = pbox(&["ps"]);
    let gone = tree.lines().position(|line| line == format!("{env} (gone)"));
    let gone = gone.unwrap_or_else(|| panic!("{env} not marked gone: {tree}"));
    let (branched, kept) = (line_of(&tree, &branch), line_of(&tree, &snapshot));
    assert_eq!([branched.1, kept.1, line_of(&tree, &started).1], [2, 2, 4], "{tree}");
    assert!(branched.0 > gone && kept.0 > gone, "{tree}");
}

/// The line `pbox ps` printed for `name`, and its indent.
fn line_of(tree: &str, name: &str) -> (usize, usize) {
    let line = tree.lines().position(|line| line.trim_start().starts_with(&format!("{name} ")));
    let line = line.unwrap_or_else(|| panic!("{name} not listed: {tree}"));
    let text = tree.lines().nth(line).unwrap();
    (line, text.len() - text.trim_start().len())
}

/// A snapshot copies no journal: it keeps where in the environment's it
/// was taken, and a branch of it journals a branch of the environment's
/// there (the commands since left out), then its own, even once the
/// environment is stopped (a step past its timeout, as a harness's): it
/// replays the branch. With `pbox snapshot` and `pbox branch` of a
/// snapshot.
#[test]
fn snapshot_journals() {
    let journal = format!("{}/snapshot-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &pinned("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "echo", "before"]);
    let snapshot = Stopping::start(&["snapshot", name]);
    let snapshot: &str = &snapshot;
    let copied = format!("{journal}.{snapshot}");
    assert!(!std::path::Path::new(&copied).exists(), "a snapshot copied the journal");
    assert_eq!(pbox(&["exec", name, "echo", "dropped"]), "dropped\n");
    pbox(&["stop", name]);
    let copy = Stopping::start(&["branch", snapshot]);
    let copy: &str = &copy;
    assert_eq!(pbox(&["exec", copy, "echo", "branched"]), "branched\n");
    for env in [copy, snapshot] {
        pbox(&["stop", env]);
    }
    // The environment's journal is its own still, whole.
    assert!(pbox(&["replay", &journal]).contains("dropped"));
    let replayed = pbox(&["replay", &format!("{journal}.{copy}")]);
    assert!(replayed.contains("before\n") && replayed.contains("branched"), "{replayed}");
    assert!(!replayed.contains("dropped"), "{replayed}");
}

/// A branch's journal points at its parent's: a branch of a
/// branch of a recorded environment holds only its own responses, and
/// replays as the copy `pbox journal --flatten` writes of it does; with
/// its parent gone it fails, naming it.
#[test]
fn branches_point_at_their_parents() {
    let journal = format!("{}/chain-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &pinned("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "echo", "one"]);
    let a = Stopping::start(&["branch", name]);
    let a: &str = &a;
    pbox(&["exec", a, "echo", "two"]);
    let b = Stopping::start(&["branch", a]);
    let b: &str = &b;
    pbox(&["exec", b, "echo", "three"]);
    for env in [b, a, name] {
        pbox(&["stop", env]);
    }
    let (parent, chained) = (format!("{journal}.{a}"), format!("{journal}.{a}.{b}"));
    let flat = pbox_command().args(["journal", "--flatten", &chained]).output().unwrap().stdout;
    let own = events(&std::fs::read(&chained).unwrap()).len();
    assert!(own < events(&flat).len(), "{own} responses of its own");
    let copy = format!("{journal}.copy");
    std::fs::write(&copy, &flat).unwrap();
    let replayed = pbox(&["replay", &chained]);
    assert_eq!(replayed, pbox(&["replay", &copy]));
    let three = ["one\n", "two\n", "three\n"];
    assert!(three.iter().all(|line| replayed.contains(line)), "{replayed}");
    let moved = format!("{journal}.moved");
    std::fs::rename(&parent, &moved).unwrap();
    let gone = pbox_command().args(["replay", &chained]).output().unwrap();
    let why = String::from_utf8_lossy(&gone.stderr);
    assert!(!gone.status.success() && why.contains(&parent), "{why}");
    assert!(pbox(&["replay", &journal]).contains("one\n"));
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(&journal).unwrap();
}

/// A checkpoint restored from its file (`pbox restore <file>`) is a
/// snapshot, its journal unread, and a branch of it has what the original
/// had at the checkpoint, not what it did after, going on from its index;
/// branched twice, two environments in the same state (its next pid too),
/// going on apart; `pbox branch <file>` is the two steps as one, ending
/// with `--end-with`'s process; a file that isn't there is an error, as
/// is its journal missing; and an unrecorded environment, or its
/// snapshot, has no checkpoint, leaving no file.
#[test]
fn restore_a_checkpoint() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/checkpointed-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &pinned("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "sh", "-c", "echo kept > /f"]);
    let file = pbox(&["checkpoint", name, "kept"]).trim().to_owned();
    assert_eq!(file, format!("{journal}.kept.checkpoint"), "beside its journal");
    pbox(&["exec", name, "sh", "-c", "echo changed > /f"]);
    // A restore reads no journal (the checkpoint holds its index): one
    // its owner can't read restores.
    let mode = |mode| std::fs::set_permissions(&journal, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o200);
    let restored = Stopping::start(&["restore", &file]);
    mode(0o600);
    assert!(!restored.is_empty(), "the restore failed");
    let ran = pbox_command().args(["exec", &restored, "true"]).output().unwrap();
    assert!(String::from_utf8_lossy(&ran.stderr).contains("no such environment"));
    let (from_file, again) =
        (Stopping::start(&["branch", &restored]), Stopping::start(&["branch", &restored]));
    let (from_file, again): (&str, &str) = (&from_file, &again);
    let state = "cat /f; echo $$";
    let kept = pbox(&["exec", from_file, "sh", "-c", state]);
    assert!(kept.starts_with("kept\n"), "{kept}");
    let header = picobox_host::checkpoint::header(&mut std::fs::File::open(&file).unwrap());
    let at = header.unwrap().2;
    assert_eq!(record(from_file)["parent"]["index"].as_u64(), Some(at));
    assert_eq!(pbox(&["exec", again, "sh", "-c", state]), kept);
    pbox(&["exec", again, "sh", "-c", "echo again > /f"]);
    assert_eq!(pbox(&["exec", from_file, "cat", "/f"]), "kept\n");
    assert_eq!(pbox(&["exec", name, "cat", "/f"]), "changed\n");
    let one_step = Stopping::start(&["branch", &file]);
    assert_eq!(pbox(&["exec", &one_step, "sh", "-c", state]), kept);
    let dropped = record(&one_step)["parent"]["name"].as_str().unwrap().to_owned();
    assert!(!run_dir().join(format!("{dropped}.snap")).exists(), "the one step's snapshot left");
    ends_with_its_owner(&["branch", &file]);
    let moved = format!("{journal}-moved");
    std::fs::rename(&journal, &moved).unwrap();
    let missing = pbox_command().args(["restore", &file]).output().unwrap();
    std::fs::rename(&moved, &journal).unwrap();
    let why = String::from_utf8_lossy(&missing.stderr);
    assert!(!missing.status.success() && why.contains(&journal), "{why}");
    std::fs::remove_file(&file).unwrap();
    let unrecorded = Stopping::run(&[&pinned("busybox")]);
    let snapshot = Stopping::start(&["snapshot", &unrecorded]);
    for env in [&*snapshot, &*unrecorded] {
        let none = pbox_command().args(["checkpoint", env, "kept"]).output().unwrap();
        let why = String::from_utf8_lossy(&none.stderr);
        assert!(!none.status.success() && why.contains("recorded"), "{why}");
    }
    for env in [name, from_file, again, &one_step, &restored, &snapshot, &unrecorded] {
        pbox(&["stop", env]);
    }
    let gone = pbox_command().args(["restore", &file]).output().unwrap();
    let why = String::from_utf8_lossy(&gone.stderr);
    assert!(why.contains("No such file or directory"), "{why}");
    // A journal is no checkpoint (it starts with its run, not a pointer
    // at a journal): it replays with `--at`.
    let journal_alone = pbox_command().args(["restore", &journal]).output().unwrap();
    let why = String::from_utf8_lossy(&journal_alone.stderr);
    assert!(!journal_alone.status.success() && why.contains("not a checkpoint"), "{why}");
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(&journal).unwrap();
}

/// A copy's checkpoint points at the copy's own journal as far as it had
/// come: a branch of it records on from there, so its journal replays the
/// copy's command before the checkpoint and not the one after.
#[test]
fn a_copys_checkpoint_is_of_its_journal() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/copied-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &pinned("busybox")]);
    let copy = Stopping::start(&["branch", &name]);
    pbox(&["exec", &copy, "echo", "before-it"]);
    let file = pbox(&["checkpoint", &copy, "of-copy"]).trim().to_owned();
    assert_eq!(file, format!("{journal}.{}.of-copy.checkpoint", &*copy), "beside its journal");
    pbox(&["exec", &copy, "echo", "after-it"]);
    let branch = Stopping::start(&["branch", &file]);
    pbox(&["stop", &branch]);
    let replayed = pbox(&["replay", &format!("{journal}.{}.{}", &*copy, &*branch)]);
    assert!(replayed.contains("before-it") && !replayed.contains("after-it"), "{replayed}");
    for env in [&copy, &name] {
        pbox(&["stop", env]);
    }
    for branch in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(branch)).unwrap();
    }
    std::fs::remove_file(journal).unwrap();
}

/// A restore maps its checkpoint's pages from the file (`checkpoint::read`):
/// the restored snapshot's own checkpoint, with no step between, holds
/// the same pages, those never touched too, and a branch's after a write,
/// each page once, the written and the untouched; a copy of it cut short
/// by whole pages fails its restore, as nothing would back them; a
/// checkpoint is a new file, never through a link to one not there; and a
/// second checkpoint written to the first one's name, once it is removed,
/// is a new file, so the restore of the first goes on with its memory;
/// `pbox branch <checkpoint>`, whose snapshot ends with the call, reads
/// its pages in, owing the file nothing after.
#[test]
fn a_restores_checkpoint_is_the_one_it_restored() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/remapped-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &pinned("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "sh", "-c", "head -c 3000000 /dev/urandom > /f; md5sum /f > /sum"]);
    let file = pbox(&["checkpoint", name, "mapped"]).trim().to_owned();
    let restored = Stopping::start(&["restore", &file]);
    let again = pbox(&["checkpoint", &restored, "again"]).trim().to_owned();
    let pages = |file: &str| {
        let mut input = std::fs::File::open(file).unwrap();
        picobox_host::checkpoint::header(&mut input).unwrap();
        let mut pages = Vec::new();
        picobox_host::checkpoint::pages(&mut input, |at, bytes| pages.push((at, bytes.to_vec())))
            .unwrap();
        pages
    };
    assert!(pages(&file) == pages(&again), "the restore's checkpoint differs");
    // Beside the journal, so its restore finds the journal.
    let cut = format!("{tmp}/cut-{pid}");
    let written = Stopping::start(&["branch", &restored]);
    let write = "dd if=/dev/zero of=/f bs=4096 count=10 conv=notrunc 2>/dev/null; md5sum /f > /sum";
    pbox(&["exec", &written, "sh", "-c", write]);
    let touched = pbox(&["checkpoint", &written, "touched"]).trim().to_owned();
    let addresses: Vec<usize> = pages(&touched).into_iter().map(|(at, _)| at).collect();
    assert!(addresses.windows(2).all(|pair| pair[0] < pair[1]), "a page twice, or out of order");
    let from_touched = Stopping::start(&["branch", &touched]);
    assert!(pbox(&["exec", &from_touched, "md5sum", "-c", "/sum"]).ends_with(": OK\n"));
    let bytes = std::fs::read(&file).unwrap();
    std::fs::write(fresh(&cut), &bytes[..bytes.len() - 2 * 4096]).unwrap();
    let restore_cut = pbox_command().args(["restore", &cut]).output().unwrap();
    assert!(!restore_cut.status.success(), "a checkpoint cut short restored");
    let (link, missing) = (format!("{journal}.link.checkpoint"), format!("{tmp}/missing-{pid}"));
    std::os::unix::fs::symlink(&missing, fresh(&link)).unwrap();
    let through = pbox_command().args(["checkpoint", name, "link"]).output().unwrap();
    let why = String::from_utf8_lossy(&through.stderr);
    assert!(!through.status.success() && why.contains("a new name"), "{why}");
    assert!(!std::path::Path::new(&missing).exists(), "a checkpoint through a link");
    std::fs::remove_file(&file).unwrap();
    pbox(&["exec", name, "sh", "-c", "echo changed > /f"]);
    assert_eq!(pbox(&["checkpoint", name, "mapped"]).trim(), file);
    let branch = Stopping::start(&["branch", &restored]);
    assert!(pbox(&["exec", &branch, "md5sum", "-c", "/sum"]).ends_with(": OK\n"));
    // One step, its snapshot gone: read in, so the file emptied after
    // takes nothing from it (a mapped page would end it, SIGBUS).
    let changed = Stopping::start(&["branch", &file]);
    std::fs::write(&file, b"").unwrap();
    assert_eq!(pbox(&["exec", &changed, "cat", "/f"]), "changed\n");
    for env in [name, &restored, &branch, &changed, &written, &from_touched] {
        pbox(&["stop", env]);
    }
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    for file in [journal, cut] {
        std::fs::remove_file(file).unwrap();
    }
}

/// A checkpoint sits beside its journal and names it by its file name, as
/// a branch's journal names its parent: their directory moved whole, it
/// restores from the new place, and a branch of it records on from the
/// journal there.
#[test]
fn a_checkpoint_moves_with_its_journal() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (dir, moved) = (format!("{tmp}/moving-{pid}"), format!("{tmp}/moved-{pid}"));
    for dir in [&dir, &moved] {
        let _ = std::fs::remove_dir_all(dir);
    }
    std::fs::create_dir_all(&dir).unwrap();
    let name = Stopping::run(&["--journal", &format!("{dir}/journal"), &pinned("busybox")]);
    pbox(&["exec", &name, "sh", "-c", "echo kept > /f"]);
    pbox(&["checkpoint", &name, "kept"]);
    pbox(&["stop", &name]);
    std::fs::rename(&dir, &moved).unwrap();
    let file = format!("{moved}/journal.kept.checkpoint");
    let restored = Stopping::start(&["restore", &file]);
    let branch = Stopping::start(&["branch", &restored]);
    assert_eq!(pbox(&["exec", &branch, "cat", "/f"]), "kept\n");
    pbox(&["stop", &branch]);
    let replayed = pbox(&["replay", &format!("{moved}/journal.{}", &*branch)]);
    assert!(replayed.contains("kept\n"), "{replayed}");
    pbox(&["stop", &restored]);
    // And `--at` its index finds it beside the journal moved: it reads
    // no journal, so one its owner can't read branches.
    let header = picobox_host::checkpoint::header(&mut std::fs::File::open(&file).unwrap());
    let at = header.unwrap().2.to_string();
    let journal = format!("{moved}/journal");
    let mode = |mode| std::fs::set_permissions(&journal, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o200);
    let branch = Stopping::start(&["branch", &journal, "--at", &at]);
    mode(0o600);
    assert_eq!(pbox(&["exec", &branch, "cat", "/f"]), "kept\n");
    pbox(&["stop", &branch]);
    std::fs::remove_dir_all(&moved).unwrap();
}

/// A snapshot's checkpoint (`pbox checkpoint <snapshot> <name>`) restores
/// to the state the live environment's checkpoint taken at that point
/// does: its files and its next pid, whatever the environment did after;
/// and a branch of each records on from the environment's journal there.
#[test]
fn a_snapshots_checkpoint_is_its_environments() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/snapshotted-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &pinned("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "sh", "-c", "echo kept > /f"]);
    let snapshot = Stopping::start(&["snapshot", name]);
    let live = pbox(&["checkpoint", name, "of-live"]).trim().to_owned();
    // The checkpoint's own snapshot, stopped: ours is the one left of it.
    let records = std::fs::read_dir(run_dir()).unwrap().map(|e| e.unwrap().path());
    let records = records.filter(|path| path.extension() == Some("json".as_ref()));
    let copies = records.filter_map(|path| {
        let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        (record["parent"]["name"] == name).then(|| record["name"].as_str().unwrap().to_owned())
    });
    assert_eq!(copies.collect::<Vec<_>>(), std::slice::from_ref(&snapshot.0));
    pbox(&["exec", name, "sh", "-c", "echo changed > /f"]);
    let kept = pbox(&["checkpoint", &snapshot, "of-snapshot"]).trim().to_owned();
    let state = |file: &str| {
        let branch = Stopping::start(&["branch", file]);
        let state = pbox(&["exec", &branch, "sh", "-c", "cat /f; echo $$"]);
        pbox(&["stop", &branch]);
        let replayed = pbox(&["replay", &format!("{journal}.{}", &*branch)]);
        assert!(replayed.contains("kept") && !replayed.contains("changed"), "{replayed}");
        state
    };
    let from_live = state(&live);
    assert!(from_live.starts_with("kept\n"), "{from_live}");
    assert_eq!(state(&kept), from_live);
    for env in [name, &snapshot] {
        pbox(&["stop", env]);
    }
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(journal).unwrap();
}

/// A restore kept for branching (`pbox restore`) maps its checkpoint, so
/// the snapshot's process has the file in its maps; a one-step `pbox
/// branch <checkpoint>`, whose snapshot ends with the call, reads it in,
/// so its branch's process maps none of it (`checkpoint::read`'s `kept`).
#[test]
fn only_a_kept_restore_maps_its_checkpoint() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/only-kept-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &pinned("busybox")]);
    pbox(&["exec", &name, "sh", "-c", "echo kept > /f"]);
    let file = pbox(&["checkpoint", &name, "kept"]).trim().to_owned();
    let path = std::fs::canonicalize(&file).unwrap().to_string_lossy().into_owned();
    let maps = |env: &str| {
        let pid = record(env)["pid"].as_u64().unwrap();
        std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap()
    };
    let kept = Stopping::start(&["restore", &file]);
    assert!(maps(&kept).contains(&path), "a kept restore doesn't map its checkpoint");
    let one = Stopping::start(&["branch", &file]);
    assert!(!maps(&one).contains(&path), "a one-step branch maps its checkpoint");
    for env in [&name, &kept, &one] {
        pbox(&["stop", env]);
    }
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(&journal).unwrap();
}

/// The data directory's `run/`, where the records and API sockets are.
fn run_dir() -> std::path::PathBuf {
    picobox_host::store::data_dir().join("run")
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

/// `bytes` as a stdin all there before the run reads it, then ended: a
/// file's. Written to a pipe as the run goes, an input may not be there
/// yet at a read, which the journal records as such (`journals.md`).
fn ready_stdin(bytes: &[u8]) -> Stdio {
    let thread = std::thread::current().id();
    let path = format!("{}/stdin-{}-{thread:?}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    std::fs::write(&path, bytes).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    Stdio::from(file)
}

/// The events `journal` holds so far: an index after the commands that
/// have returned.
fn index(journal: &str) -> usize {
    let bytes = picobox_host::journal::read(journal.as_ref()).unwrap();
    picobox_host::journal::events(picobox_host::journal::parse(&bytes).unwrap().1).count()
}

/// `cmd` run in environment `name`, by `pbox exec --index`: the index it
/// reports after the command.
fn exec_at(name: &str, cmd: &str) -> String {
    let file = format!("{}/index-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    pbox(&["exec", "--index", &file, name, "sh", "-c", cmd]);
    let at = std::fs::read_to_string(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    at.trim().to_owned()
}

/// The files beside `journal` named after it: its branches' journals.
fn branches_of(journal: &str) -> Vec<std::ffi::OsString> {
    let path = std::path::Path::new(journal);
    let name = format!("{}.", path.file_name().unwrap().to_str().unwrap());
    let files = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name());
    let mut branches: Vec<_> = files.filter(|f| f.to_str().unwrap().starts_with(&name)).collect();
    branches.sort();
    branches
}

/// A recorded environment replayed to an index (`pbox replay <journal>
/// --at <index>`), a snapshot, and branched: after the first of two
/// commands, the copy has what that one left and goes on apart, and its journal replays
/// the recording's first command and its own, and goes on live in turn; the
/// index `pbox exec --index` reports is the events before the server's
/// next read of its stdin, the copy's counted on from the recording's; at
/// 0, it is as it started, and with `--end-with` ends with that process;
/// past the last event, or past any, there is no
/// such event;
/// and the journal of a `pbox run` without -d, which served no commands,
/// can't go on live.
#[test]
fn replay_a_recording_at() {
    let journal = format!("{}/branch-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &pinned("busybox")]);
    let name: &str = &name;
    let one = exec_at(name, "echo one > /f");
    // A live copy counts on from its original's, as its journal does.
    let copy = Stopping::start(&["branch", name]);
    let copied = exec_at(&copy, "true");
    assert!(copied.parse::<usize>().unwrap() > one.parse().unwrap(), "{copied} after {one}");
    pbox(&["stop", &copy]);
    pbox(&["exec", name, "sh", "-c", "echo two >> /f"]);
    pbox(&["stop", name]);
    // The response at `one` is the read for the next command, none yet.
    let shown = pbox(&["journal", "-v", &journal]);
    let next = shown.lines().find(|l| l.split_whitespace().next() == Some(&one[..]));
    let next: Vec<&str> = next.unwrap().split_whitespace().collect();
    assert_eq!(next[2..6], ["RECV", "on", "0", "-11"], "{one}: {shown}");
    let at_one = Stopping::start(&["replay", &journal, "--at", &one]);
    let branch = Stopping::start(&["branch", &at_one]);
    let branch: &str = &branch;
    let branched = format!("{journal}.{branch}");
    assert_eq!(pbox(&["exec", branch, "cat", "/f"]), "one\n");
    let three = exec_at(branch, "echo three >> /f");
    assert!(three.parse::<usize>().unwrap() > one.parse().unwrap(), "{three} after {one}");
    assert_eq!(pbox(&["exec", branch, "cat", "/f"]), "one\nthree\n");
    pbox(&["stop", branch]);
    let replay = pbox_command().args(["replay", &branched]).output().unwrap();
    assert!(replay.status.success(), "{}", String::from_utf8_lossy(&replay.stderr));
    let replayed = String::from_utf8(replay.stdout).unwrap();
    assert!(replayed.contains("one\n") && replayed.contains("one\nthree\n"), "{replayed}");
    assert!(!replayed.contains("two"), "{replayed}");
    // The copy's journal counts its events on from the recording's.
    let again = Stopping::start(&["branch", &branched, "--at", &three]);
    let again: &str = &again;
    assert_eq!(pbox(&["exec", again, "cat", "/f"]), "one\nthree\n");
    pbox(&["stop", again]);

    let start = Stopping::start(&["branch", &journal, "--at", "0"]);
    let start: &str = &start;
    assert_eq!(pbox(&["exec", start, "sh", "-c", "test -e /f || echo none"]), "none\n");
    pbox(&["stop", start]);
    ends_with_its_owner(&["branch", &journal, "--at", "0"]);
    let past = (index(&journal) + 1).to_string();
    let before = branches_of(&journal);
    let past = pbox_command().args(["replay", &journal, "--at", &past]).output().unwrap();
    assert!(!past.status.success());
    let why = String::from_utf8_lossy(&past.stderr);
    assert!(why.contains("no event"), "{why}");
    // A failed branch leaves no journal of its own.
    assert_eq!(branches_of(&journal), before);
    let huge = pbox_command().args(["replay", &journal, "--at", &usize::MAX.to_string()]).output();
    assert!(String::from_utf8_lossy(&huge.unwrap().stderr).contains("no event"));
    // The journal of a `pbox run` without -d can't go on live.
    let run = format!("{journal}.run");
    fresh(&run);
    pbox(&["run", "--journal", &run, &pinned("busybox"), "echo", "hi"]);
    let not = pbox_command().args(["replay", &run, "--at", "0"]).output().unwrap();
    let why = String::from_utf8_lossy(&not.stderr);
    assert!(why.contains("not a live environment's journal"), "{why}");
}

/// A journal is never recorded over: recording onto one fails, as does a
/// checkpoint written again under a name taken, so a checkpoint, once the
/// run is recorded again under a new name, still branches from the
/// prefix it was taken at.
#[test]
fn a_journal_is_never_recorded_over() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/kept-{pid}.pbox");
    let again = format!("{tmp}/kept-{pid}-again.pbox");
    for file in [&journal, &again] {
        fresh(file);
    }
    let name = Stopping::run(&["--journal", &journal, &pinned("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "sh", "-c", "echo one > /f"]);
    let checkpoint = pbox(&["checkpoint", name, "one"]).trim().to_owned();
    let onto = pbox_command().args(["checkpoint", name, "one"]).output().unwrap();
    pbox(&["stop", name]);
    let why = String::from_utf8_lossy(&onto.stderr);
    assert!(!onto.status.success() && why.contains("written to a new name"), "{why}");
    let over = ["run", "--journal", &journal, &pinned("busybox"), "true"];
    let over = pbox_command().args(over).output().unwrap();
    let why = String::from_utf8_lossy(&over.stderr);
    assert!(!over.status.success() && why.contains("exists"), "{why}");
    pbox(&["run", "--journal", &again, &pinned("busybox"), "echo", "two"]);
    let branch = Stopping::start(&["branch", &checkpoint]);
    let branch: &str = &branch;
    assert_eq!(pbox(&["exec", branch, "cat", "/f"]), "one\n");
    pbox(&["stop", branch]);
    let branched = format!("{journal}.{branch}");
    assert!(pbox(&["replay", &branched]).contains("one\n"));
    for file in [journal, again, branched, checkpoint] {
        std::fs::remove_file(file).unwrap();
    }
}

/// A checkpoint of a recorded environment points at its journal so far:
/// a branch of it records on from there, a branch of that
/// journal beside it, and its journal replays
/// from boot to the outputs the environment and the branch gave; and
/// `pbox replay <journal> --at` past the checkpoint (beside the journal)
/// reaches the state the recording had there, passing over one past it.
#[test]
fn replay_at_a_checkpoint() {
    let journal = format!("{}/recorded-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&journal);
    let id = Stopping::run(&["--journal", &journal, &pinned("busybox")]);
    let id: &str = &id;
    let one = pbox(&["exec", id, "sh", "-c", "echo one > /f; cat /f"]);
    let checkpoint = format!("{journal}.one.checkpoint");
    assert_eq!(pbox(&["checkpoint", id, "one"]), format!("{checkpoint}\n"));
    pbox(&["exec", id, "sh", "-c", "echo two >> /f"]);
    let two = index(&journal).to_string();
    // One past the index, and cut short, is passed over by the index it
    // holds: never read.
    let after = format!("{journal}.after.checkpoint");
    pbox(&["checkpoint", id, "after"]);
    let bytes = std::fs::read(&after).unwrap();
    std::fs::write(&after, &bytes[..bytes.len() - 16]).unwrap();
    pbox(&["stop", id]);
    let branch = Stopping::start(&["branch", &checkpoint]);
    let branch: &str = &branch;
    let three = pbox(&["exec", branch, "sh", "-c", "echo three >> /f; cat /f"]);
    pbox(&["stop", branch]);
    assert_eq!((&one[..], &three[..]), ("one\n", "one\nthree\n"));
    let replay = pbox_command().args(["replay", &format!("{journal}.{branch}")]).output().unwrap();
    assert!(replay.status.success(), "{}", String::from_utf8_lossy(&replay.stderr));
    // Each command's output, then its exit (`<name> <status>`).
    let replayed = String::from_utf8(replay.stdout).unwrap();
    let outputs: String =
        replayed.lines().filter(|l| !l.ends_with(" 0")).map(|l| l.to_owned() + "\n").collect();
    assert_eq!(outputs, one + &three, "{replayed}");
    let at_two = Stopping::start(&["replay", &journal, "--at", &two]);
    let at = Stopping::start(&["branch", &at_two]);
    let at: &str = &at;
    assert_eq!(pbox(&["exec", at, "cat", "/f"]), "one\ntwo\n");
    pbox(&["stop", at]);
    let replayed = pbox(&["replay", &format!("{journal}.{at}")]);
    assert!(replayed.contains("one\n") && !replayed.contains("three"), "{replayed}");
    // A checkpoint cut short fails `--at` past it, so it was read; at 0,
    // before it, the branch boots.
    let bytes = std::fs::read(&checkpoint).unwrap();
    std::fs::write(&checkpoint, &bytes[..bytes.len() - 16]).unwrap();
    let cut = pbox_command().args(["replay", &journal, "--at", &two]).output().unwrap();
    assert!(!cut.status.success());
    // One pointing at another journal (its name's last byte but one
    // changed, the name ending its first frame) is passed over, never
    // read on: the branch boots.
    let header = 4 + u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    let mut other = bytes[..bytes.len() - 16].to_vec();
    other[header - 2] ^= 1;
    std::fs::write(&checkpoint, other).unwrap();
    let booted = Stopping::start(&["branch", &journal, "--at", &two]);
    assert_eq!(pbox(&["exec", &booted, "cat", "/f"]), "one\ntwo\n");
    pbox(&["stop", &booted]);
    let start = Stopping::start(&["replay", &journal, "--at", "0"]);
    pbox(&["stop", &start]);
    for file in [journal, checkpoint, after] {
        std::fs::remove_file(file).unwrap();
    }
}

/// `pbox replay <journal> --at` a checkpoint's own index is its state,
/// the journal not read: it replays with the journal unreadable to its
/// owner, and a branch of it records on from there; one past the index
/// reads the journal, and fails.
#[test]
fn replay_at_a_checkpoints_index_reads_no_journal() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/unread-{pid}.pbox");
    let id = Stopping::run(&["--journal", fresh(&journal), &pinned("busybox")]);
    pbox(&["exec", &id, "sh", "-c", "echo kept > /f"]);
    let checkpoint = pbox(&["checkpoint", &id, "kept"]).trim().to_owned();
    pbox(&["exec", &id, "sh", "-c", "echo changed > /f"]);
    pbox(&["stop", &id]);
    let header = picobox_host::checkpoint::header(&mut std::fs::File::open(&checkpoint).unwrap());
    let at = header.unwrap().2;
    let mode = |mode| std::fs::set_permissions(&journal, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o200);
    let past = pbox_command().args(["replay", &journal, "--at", &(at + 1).to_string()]).output();
    let snapshot = Stopping::start(&["replay", &journal, "--at", &at.to_string()]);
    mode(0o600);
    assert!(!past.unwrap().status.success(), "replayed past the checkpoint unread");
    let branch = Stopping::start(&["branch", &snapshot]);
    assert_eq!(pbox(&["exec", &branch, "cat", "/f"]), "kept\n");
    pbox(&["stop", &branch]);
    let replayed = pbox(&["replay", &format!("{journal}.{}", &*branch)]);
    assert!(replayed.contains("kept\n") && !replayed.contains("changed"), "{replayed}");
    pbox(&["stop", &snapshot]);
    for branch in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(branch)).unwrap();
    }
    std::fs::remove_file(journal).unwrap();
}

/// Stdin arrives whole and in order, and ends, whether a program takes
/// it a byte at a time (a shell's `read`, which must not take past the
/// line) or in big reads (`cat`), across the kernel's reads of the
/// host (64 KiB each); and a byte at a time is not a read of the host each
/// (the kernel reads ahead: 17 µs a byte of a live environment's command,
/// before), as the journal's replay shows.
#[test]
fn stdin_read_ahead() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/stdin.pbox"));
    let input: String = (0..30000).map(|i| format!("{i}\n")).collect();
    // Lines to 20000 (109 KB) by `read`, the rest by `cat`, to the end.
    let script = r#"while read -r l && [ "$l" != 20000 ]; do echo "$l"; done; echo $l; cat"#;
    let mut child = pbox_command()
        .args(["run", "-i", "--journal", journal, &pinned("busybox"), "sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    // Written meanwhile: the output, as long, fills its pipe first.
    let mut stdin = child.stdin.take().unwrap();
    let bytes = input.clone().into_bytes();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert_eq!((out.status.code(), out.stdout == input.as_bytes()), (Some(0), true));
    let reads = events(&std::fs::read(journal).unwrap()).len();
    assert!(reads < 10, "{reads} reads of the host");
}

/// The responses after a journal file's header (a boot's or a branch's:
/// its length, then it), each from outside (here a read of the host's
/// stdin): its result and its data, past the response's head.
fn events(file: &[u8]) -> Vec<(i64, Vec<u8>)> {
    let header = u32::from_le_bytes(file[..4].try_into().unwrap()) as usize;
    events_of(&file[4 + header..])
}

/// `events`' responses in a journal's responses, the whole ones; a POLL's
/// own timeout's result not kept, 0 here.
fn events_of(events: &[u8]) -> Vec<(i64, Vec<u8>)> {
    let result_and_data = |event| match event {
        picobox_host::journal::Event::Response(head, data) => (head.result, data.to_vec()),
        picobox_host::journal::Event::Timeout(_) => (0, Vec::new()),
    };
    picobox_host::journal::events(events).map(result_and_data).collect()
}

/// An input is one call, so one event, its bytes: `cat` of one line
/// makes two, the line and the end (a POLL's record before each, the old
/// two-call shape, would show).
#[test]
fn one_event_per_input() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/input.pbox"));
    let child = pbox_command()
        .args(["run", "-i", "--journal", journal, &pinned("busybox"), "cat"])
        .stdin(ready_stdin(b"x\n"))
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!((out.status.code(), &out.stdout[..]), (Some(0), &b"x\n"[..]));
    let inputs = [(2, b"x\n".to_vec()), (0, vec![])];
    assert_eq!(events(&std::fs::read(journal).unwrap()), inputs);
}

/// A run without `-i` reads no stdin: fd 0 is at its end at once, even
/// while the terminal's stays open with input in it (`cat` ends at once,
/// having read nothing), and the end is the journal's one input.
#[test]
fn no_stdin_ends_at_once() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/no-stdin.pbox"));
    let mut child = pbox_command()
        .args(["run", "--journal", journal, &pinned("busybox"), "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    let mut open = child.stdin.take().unwrap();
    // Broken if `pbox` has already ended (a loaded host kept us from
    // writing first): it ended without the input, as it should.
    if let Err(e) = open.write_all(b"x\n") {
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
    }
    // Had cat waited for stdin (still open), test.sh's timeout ends this.
    let out = child.wait_with_output().unwrap();
    drop(open);
    assert_eq!((out.status.code(), &out.stdout[..]), (Some(0), &b""[..]));
    assert_eq!(events(&std::fs::read(journal).unwrap()), [(0, vec![])]);
}

/// Under `pbox run`, the program's fd 0 is read-only, as a pipe's read
/// end: a write to it fails with EBADF (not taken and dropped), and the
/// stdin given still comes whole after it.
#[test]
fn stdin_is_read_only() {
    let script = "echo x 2>&1 >&0; echo rc $?; cat";
    let mut child = pbox_command()
        .args(["run", "-i", &pinned("busybox"), "sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    child.stdin.take().unwrap().write_all(b"given\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Bad file descriptor"), "{stdout}");
    assert!(stdout.ends_with("rc 1\ngiven\n"), "{stdout}");
}

/// `pbox gc <image>` removes an image's name, and once no name is left,
/// the image as loaded: our layers of it and its blobs, leaving nothing in
/// a store of its own (PBOX_DATA) but the layer every image gets on top, so a
/// harness that built an image for one trial keeps no copy (and one that
/// built the same image under another name keeps it).
#[test]
fn remove_an_image() {
    let home = std::env::temp_dir().join(format!("pbox-gc-{}", std::process::id()));
    let save = program_image(&[]);
    let store = home.join("store");
    let pbox = |args: &[&str]| pbox_command().env("PBOX_DATA", &store).args(args).output().unwrap();
    let ran = b"a read of 0 bytes of stdin: 0\n";
    assert!(load(&store, "localhost/built", &save).status.success());
    assert_eq!(pbox(&["run", "localhost/built", "/prog"]).stdout, ran);
    // The same image by another name stays while that name does, as
    // `docker rmi` leaves an image another tag names.
    assert!(load(&store, "localhost/other", &save).status.success());
    assert!(pbox(&["gc", "localhost/other"]).status.success());
    assert_eq!(pbox(&["run", "localhost/built", "/prog"]).stdout, ran);
    assert!(!pbox(&["run", "localhost/other", "/prog"]).status.success(), "a removed name ran");
    // A flag gc doesn't know is refused, and a dry run removes nothing:
    // the image still runs after both.
    assert_eq!(pbox(&["gc", "--dryrun", "localhost/built"]).status.code(), Some(2));
    let dry = pbox(&["gc", "--dry-run", "localhost/built"]);
    let said = String::from_utf8_lossy(&dry.stdout);
    assert!(dry.status.success() && said.contains("would go"), "{said}");
    assert_eq!(pbox(&["run", "localhost/built", "/prog"]).stdout, ran);
    // An older version's directory and meta/ are every image's, which only
    // a bare gc removes (a Harbor job's cleanup once took the shared store's).
    let old = [store.join("layers/1"), store.join("meta/1.2")];
    let aged = std::time::SystemTime::now() - picobox_host::store::GRACE * 2;
    for dir in &old {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::File::open(dir).unwrap().set_modified(aged).unwrap(); // past gc's grace
    }
    assert!(pbox(&["gc", "localhost/built"]).status.success());
    assert!(old.iter().all(|dir| dir.exists()), "gc of an image took older versions'");
    let left = |dir: std::path::PathBuf| -> Vec<String> {
        let files = std::fs::read_dir(dir).unwrap();
        let mut left: Vec<String> =
            files.map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        left
    };
    assert_eq!(
        left(picobox_host::store::layer_path(&store, "")),
        Vec::<String>::new(),
        "a layer is left"
    );
    // Our layer, which every image gets, stays: no image names it.
    // Kept by its init's digest, pbox's (this test's build of init may
    // differ).
    let made = left(picobox_host::store::meta_path(&store, ""));
    let ours = made.first().filter(|name| name.starts_with("ours-")).expect("our layer");
    assert_eq!(made, [ours.clone(), format!("{ours}.json")], "metadata is left");
    assert_eq!(left(picobox_host::oci::blob(&store, "")), Vec::<String>::new(), "a blob is left");
    assert!(!pbox(&["run", "localhost/built", "/prog"]).status.success(), "a removed image ran");
    assert!(!pbox(&["gc", "localhost/built"]).status.success(), "no such image, removed");
    assert!(pbox(&["gc"]).status.success());
    assert!(old.iter().all(|dir| !dir.exists()), "a bare gc left older versions'");
    std::fs::remove_dir_all(&home).unwrap();
}

/// An image of a static test program (`/prog`, a layer of its own), then
/// the layers `more`, as docker save writes it.
fn program_image(more: &[Vec<u8>]) -> Vec<u8> {
    let program = std::fs::read(env!("CARGO_BIN_FILE_PICOBOX_SYSCALL_PROGRAMS_zeroread"));
    let program = program.unwrap();
    let mut layer = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(program.len() as u64);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    layer.append_data(&mut header, "prog", &program[..]).unwrap();
    let layer = layer.into_inner().unwrap();
    let config = b"{}".to_vec();
    let layers: Vec<Vec<u8>> = [layer].into_iter().chain(more.iter().cloned()).collect();
    let hexes: Vec<String> = layers.iter().map(|l| picobox_host::oci::sha256(l)).collect();
    let config_hex = picobox_host::oci::sha256(&config);
    let media_type = serde_json::json!("application/vnd.oci.image.manifest.v1+json");
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": media_type,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_hex}")},
        "layers": hexes.iter().map(|hex| serde_json::json!({
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": format!("sha256:{hex}")})).collect::<Vec<_>>(),
    });
    let manifest = manifest.to_string().into_bytes();
    let hex = &picobox_host::oci::sha256(&manifest);
    let size = manifest.len();
    let blobs = hexes.iter().zip(layers).chain([(&config_hex, config), (hex, manifest)]);
    let files = blobs.map(|(hex, bytes)| (format!("blobs/sha256/{hex}"), bytes));
    docker_save(&media_type, hex, size, files.collect())
}

/// A loaded image with a layer its load left a blob (not gzip or ustar
/// by its look: docker's empty layer, 1024 zero bytes) runs: `pbox`
/// converts nothing, so `pbox-images local` converts it, pulling nothing
/// (the proxy refuses; a loaded image has no registry).
#[test]
fn a_loaded_layer_left_a_blob_converts_at_its_run() {
    let store = std::env::temp_dir().join(format!("pbox-converted-{}", std::process::id()));
    let save = program_image(&[vec![0; 1024]]);
    assert!(load(&store, "localhost/empty-layer", &save).status.success());
    let mut run = pbox_command();
    run.env("PBOX_DATA", &store).env("ALL_PROXY", "http://127.0.0.1:9");
    let ran = run.args(["run", "localhost/empty-layer", "/prog"]).output().unwrap();
    let err = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.stdout, b"a read of 0 bytes of stdin: 0\n", "{err}");
    assert!(err.contains("converting a layer") && !err.contains("pulling"), "{err}");
    std::fs::remove_dir_all(&store).unwrap();
}

/// What `docker save` writes: an OCI layout as a tar, `files` its blobs
/// (each `blobs/sha256/<hex>` and its bytes) and its index naming manifest
/// `hex` (`size` bytes, of `media_type`).
fn docker_save(
    media_type: &serde_json::Value,
    hex: &str,
    size: usize,
    files: Vec<(String, Vec<u8>)>,
) -> Vec<u8> {
    let descriptor = serde_json::json!({"mediaType": media_type, "digest": format!("sha256:{hex}"), "size": size});
    let index = serde_json::json!({"manifests": [descriptor]}).to_string();
    let mut save = tar::Builder::new(Vec::new());
    for (path, bytes) in files.iter().chain([&("index.json".into(), index.into_bytes())]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        save.append_data(&mut header, path, &bytes[..]).unwrap();
    }
    save.into_inner().unwrap()
}

/// `pbox load reference` of `save`, on its stdin, into the data directory `store`.
fn load(store: &std::path::Path, reference: &str, save: &[u8]) -> std::process::Output {
    let mut load = pbox_command();
    load.env("PBOX_DATA", store).args(["load", reference]);
    load.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = load.spawn().map(Owned::new).unwrap();
    child.stdin.take().unwrap().write_all(save).unwrap();
    child.wait_with_output().unwrap()
}

/// A loaded image's manifest is checked as a pull checks one: one without
/// layers or a config (here `{}`) fails `pbox load` with a message, not a
/// panic, and names nothing.
#[test]
fn a_bad_manifest_fails_the_load() {
    let store = std::env::temp_dir().join(format!("pbox-bad-manifest-{}", std::process::id()));
    let manifest = b"{}";
    let hex = picobox_host::oci::sha256(manifest);
    let files = vec![(format!("blobs/sha256/{hex}"), manifest.to_vec())];
    let media_type = serde_json::json!("application/vnd.oci.image.manifest.v1+json");
    let loaded = load(&store, "localhost/bad", &docker_save(&media_type, &hex, 2, files));
    let why = String::from_utf8_lossy(&loaded.stderr);
    assert_eq!(loaded.status.code(), Some(1), "{why}");
    assert!(why.contains("manifest without"), "{why}");
    assert_eq!(picobox_host::oci::resolve(&store, "localhost/bad").unwrap(), None, "named");
    std::fs::remove_dir_all(&store).unwrap();
}

/// A load named with a digest (`name@sha256:...`) is of that manifest:
/// one of another fails and names nothing; the manifest's own is named.
#[test]
fn a_pinned_load_is_of_its_digest() {
    let store = std::env::temp_dir().join(format!("pbox-pinned-load-{}", std::process::id()));
    let sha256 = picobox_host::oci::sha256;
    let config = br#"{"config":{}}"#;
    let manifest = format!(r#"{{"layers":[],"config":{{"digest":"sha256:{}"}}}}"#, sha256(config));
    let hex = sha256(manifest.as_bytes());
    let files = vec![
        (format!("blobs/sha256/{}", sha256(config)), config.to_vec()),
        (format!("blobs/sha256/{hex}"), manifest.clone().into_bytes()),
    ];
    let media_type = serde_json::json!("application/vnd.oci.image.manifest.v1+json");
    let save = docker_save(&media_type, &hex, manifest.len(), files);
    let other = format!("localhost/pinned@sha256:{}", sha256(b"other"));
    let loaded = load(&store, &other, &save);
    let why = String::from_utf8_lossy(&loaded.stderr);
    assert_eq!(loaded.status.code(), Some(1), "{why}");
    assert!(why.contains(&format!("what was loaded is sha256:{hex}")), "{why}");
    assert_eq!(picobox_host::oci::resolve(&store, &other).unwrap(), None, "named");
    let own = format!("localhost/pinned@sha256:{hex}");
    let loaded = load(&store, &own, &save);
    assert!(loaded.status.success(), "{}", String::from_utf8_lossy(&loaded.stderr));
    assert_eq!(picobox_host::oci::resolve(&store, &own).unwrap(), Some(hex));
    std::fs::remove_dir_all(&store).unwrap();
}

/// `pbox` is static-pie (picobox-host's profile links it with
/// +crt-static, Cargo.toml; running.md): no program interpreter, so a
/// start loads no libraries, and position-independent.
#[test]
fn pbox_is_static_pie() {
    const ET_DYN: u16 = 3;
    const PT_INTERP: u32 = 3;
    let elf = std::fs::read(env!("CARGO_BIN_EXE_pbox")).unwrap();
    let u16_at = |at: usize| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
    let u64_at = |at: usize| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap());
    // ELF64's header: e_type, then the program headers' offset, size, and count.
    assert_eq!(u16_at(0x10), ET_DYN, "pbox isn't position-independent");
    let (headers, size, count) = (u64_at(0x20) as usize, u16_at(0x36), u16_at(0x38));
    let header = |i: u16| headers + usize::from(i) * usize::from(size);
    let kinds: Vec<u32> = (0..count).map(|i| u32_at(header(i))).collect();
    assert!(!kinds.contains(&PT_INTERP), "pbox names an interpreter: not static");
}

/// A server is in a process group of its own, not its starter's: a Ctrl-C
/// or a hangup to the starter's group (a shell's job, its terminal gone)
/// doesn't reach it, and the environment serves on.
#[test]
fn a_server_is_not_in_its_starters_group() {
    use std::os::unix::process::CommandExt;
    // Forked: `--end-with`'s server is its starter's process.
    let mut run = pbox_command();
    run.args(["run", "-d", &pinned("busybox")]).process_group(0).stdout(Stdio::piped());
    let mut starter = run.spawn().unwrap();
    let group = starter.id() as i32;
    let mut name = String::new();
    io::Read::read_to_string(&mut starter.stdout.take().unwrap(), &mut name).unwrap();
    let env = Stopping(name.trim().to_owned());
    let server = record(&env)["pid"].as_i64().unwrap() as i32;
    assert_ne!(unsafe { libc::getpgid(server) }, group, "in its starter's group");
    for signal in [libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::kill(-group, signal) };
    }
    starter.wait().unwrap();
    assert_eq!(pbox(&["exec", &env, "echo", "up"]), "up\n");
}

/// A server killed (SIGKILL, as an `--end-with` server's end is) can't
/// remove its API socket or its record: `pbox gc` would sweep both
/// (here only listed: `--dry-run`, the store being the user's), `pbox ps`
/// doesn't list it and removes them, a request then says there is no
/// such environment, and nothing of it is left in run/.
#[test]
fn a_killed_servers_socket_is_removed() {
    let _alone = sweeps_alone();
    let name = format!("killed-{}", std::process::id());
    let ours = ["run", "-d", "--name", &name];
    let _env = Stopping::start(&[&ours[..], &[&pinned("busybox")]].concat());
    // The server, the one process whose command line this is (the `pbox
    // run -d` that forked it has exited).
    let mut servers = std::fs::read_dir("/proc").unwrap().flatten().filter(|proc| {
        let cmdline = std::fs::read(proc.path().join("cmdline")).unwrap_or_default();
        let argv: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        argv.windows(ours.len()).any(|w| w.iter().zip(ours).all(|(a, b)| *a == b.as_bytes()))
    });
    let pid = servers.next().expect("its server").file_name().into_string().unwrap();
    assert!(servers.next().is_none(), "one server");
    Command::new("kill").args(["-KILL", &pid]).status().unwrap();
    // Gone, or a zombie: its files closed.
    let stat = || std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    while stat().rsplit_once(") ").is_some_and(|(_, rest)| !rest.starts_with('Z')) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let run = picobox_host::store::data_dir().join("run");
    let socket = run.join(format!("{name}.sock"));
    assert!(socket.exists(), "the killed server removed its socket after all");
    let record = run.join(format!("{name}.json"));
    assert!(record.exists(), "the killed server removed its record after all");
    let listed = pbox(&["gc", "--dry-run"]);
    assert!(listed.contains(&*socket.to_string_lossy()), "gc doesn't sweep it: {listed}");
    assert!(listed.contains(&*record.to_string_lossy()), "gc doesn't sweep it: {listed}");
    // `pbox ps` doesn't list it, and removes its record (and socket).
    let ps = pbox(&["ps", "--json"]);
    assert!(!ps.contains(&format!("\"{name}\"")), "listed: {ps}");
    assert!(!record.exists(), "pbox ps left its record");
    let exec = pbox_command().args(["exec", &name, "true"]).output().unwrap();
    let why = String::from_utf8_lossy(&exec.stderr);
    assert!(!exec.status.success() && why.contains("no such environment"), "{why}");
    let left = std::fs::read_dir(&run).unwrap().flatten();
    let left: Vec<_> =
        left.filter(|e| e.file_name().to_string_lossy().starts_with(&name)).collect();
    assert!(left.is_empty(), "left in run/: {left:?}");
    let doing = picobox_host::env::doing_of(&picobox_host::store::data_dir(), &name);
    assert!(!doing.exists(), "its record of what it ran left (unrecorded)");
}

/// `pbox run -d args` (`detached`): a new environment.
fn start(args: &[&str]) -> picobox_host::env::Env {
    let name = served(&mut detached(args));
    picobox_host::env::Env::open(&picobox_host::store::data_dir(), &name).unwrap()
}

/// Journals and checkpoints are the owner's alone (0600), whatever the
/// umask: they hold all that came in, a password written through `pbox
/// exec -i` too. A live environment's journal, its branch's, and a
/// checkpoint.
#[test]
fn journals_and_checkpoints_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = format!("{}/private-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    std::fs::create_dir_all(&dir).unwrap();
    let journal = format!("{dir}/journal");
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &pinned("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "true"]);
    let branch = Stopping::start(&["branch", name]);
    let branch: &str = &branch;
    let checkpoint = pbox(&["checkpoint", name, "kept"]).trim().to_owned();
    pbox(&["stop", name]);
    pbox(&["stop", branch]);
    let mode = |file: &str| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
    let branched = format!("{journal}.{branch}");
    let modes = [&journal, &branched, &checkpoint].map(|f| mode(f));
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(modes, [0o600; 3]);
}

/// An environment's servers are reached from the host only at the address
/// `pbox run -d --publish` gave it, none with `--no-publish` (benchmark
/// runs isolated); two on one port at different addresses each
/// reach only their own, and a connect to localhost with no listener inside
/// is refused there, never another's, nor is another's reached at Docker's
/// bridge, docker0's address. An address outside 127/8,
/// in 127.0.0.0/24, or another live environment's is refused; one is free
/// again once its environment has stopped.
#[test]
fn inbound_only_at_an_environments_own_addr() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let pid = std::process::id();
    // In 127.1/16: 127.0.81.1 and up are environments' without `--publish`.
    let (a_at, b_at) =
        (format!("127.1.{}.1", pid % 200 + 20), format!("127.1.{}.2", pid % 200 + 20));
    let start = |name: &str, addr: Option<&str>| {
        let id = format!("{name}-{pid}");
        let addr = addr.map_or(vec!["--no-publish"], |a| vec!["--publish", a]);
        let image = pinned("python");
        let args = [&["run", "-d", "--name", &id][..], &addr, &[&image]].concat();
        let out = pbox_command().args(args).output().unwrap();
        (id, out.status.success(), String::from_utf8(out.stderr).unwrap())
    };
    let exec = |id: &str, args: &[&str]| {
        let mut timeout = Command::new("timeout");
        timeout.args(["30", env!("CARGO_BIN_EXE_pbox"), "exec", id]).args(args);
        String::from_utf8(timeout.output().unwrap().stdout).unwrap()
    };
    let fetch = |at: &str, wait: bool| {
        loop {
            match std::net::TcpStream::connect((at, port)) {
                Ok(mut conn) => {
                    let mut name = String::new();
                    io::Read::read_to_string(&mut conn, &mut name).unwrap();
                    return name;
                }
                Err(_) if wait => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(e) => return e.kind().to_string(),
            }
        }
    };
    let (none, ..) = start("inbound-none", None);
    let (a, a_ok, _) = start("inbound-a", Some(&a_at));
    let (b, b_ok, _) = start("inbound-b", Some(&b_at));
    let _envs = [&none, &a, &b].map(|id| Stopping(id.clone()));
    let refused = [&a_at, "127.0.0.9", "10.0.0.1", "nonsense"].map(|addr| {
        let (id, ok, why) = start("inbound-refused", Some(addr));
        pbox(&["rm", "-f", &id]);
        (ok, why.contains(addr))
    });
    serve_in(&none, port, &none);
    serve_in(&b, port, &b);
    // The guest's own server answers inside; nothing of it on the host.
    let inside = exec(
        &none,
        &[
            "python3",
            "-c",
            &format!(
                "import socket; print(socket.create_connection(('127.0.0.1', {port})).recv(99).decode())"
            ),
        ],
    );
    // docker0's address (Docker's default 172.17.0.1, unless the host moved it).
    let ip =
        std::process::Command::new("ip").args(["-4", "-o", "addr", "show", "docker0"]).output();
    let ip = String::from_utf8(ip.unwrap().stdout).unwrap();
    let bridge = ip.split_whitespace().skip_while(|w| *w != "inet").nth(1).unwrap();
    let bridge = bridge.split('/').next().unwrap();
    let reach = format!(
        "import socket
for at in ('127.0.0.1', '{b_at}', '{bridge}'):
    try: print(socket.create_connection((at, {port}), timeout=5).recv(100))
    except OSError as e: print(type(e).__name__)"
    );
    let from_a = exec(&a, &["python3", "-c", &reach]);
    serve_in(&a, port, &a);
    let (at_a, at_b) = (fetch(&a_at, true), fetch(&b_at, true));
    let at_localhost = fetch("127.0.0.1", false);
    let held = |at: &str| std::net::UdpSocket::bind((at, 65535)).is_err();
    let held_live = held(&a_at);
    pbox(&["stop", &a]);
    let held_stopped = held(&a_at);
    for id in [&none, &b] {
        pbox(&["rm", "-f", id]);
    }
    assert!(a_ok && b_ok);
    assert_eq!(refused, [(false, true); 4]);
    assert_eq!(inside.trim(), none);
    assert_eq!(at_localhost, "connection refused");
    assert_eq!(from_a, "ConnectionRefusedError\n".repeat(3));
    assert_eq!((at_a, at_b), (a, b));
    assert_eq!((held_live, held_stopped), (true, false), "{a_at} held, then free");
}

/// A Python server in environment `env`, in the background, on `port`:
/// it sends each connection `reply` and closes it.
fn serve_in(env: &str, port: u16, reply: &str) {
    let server = format!(
        "import socket
l = socket.create_server(('', {port}))
while True:
    c, _ = l.accept(); c.sendall(b'{reply}'); c.close()"
    );
    let background = "python3 -c \"$1\" >/dev/null 2>&1 &";
    // Bounded, so a wedged guest fails the test instead of hanging it.
    let mut exec = Command::new("timeout");
    exec.args(["30", env!("CARGO_BIN_EXE_pbox"), "exec", env, "sh", "-c", background, "sh"]);
    assert!(exec.arg(&server).status().unwrap().success(), "the server in {env} didn't start");
}

/// Without `--publish`, each environment gets an address of its own
/// (127.0.81.1 and up), in its record: a server in each, on one port,
/// answers at its own.
#[test]
fn environments_get_addresses_of_their_own() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let image = pinned("python");
    let envs = [(); 2].map(|_| Stopping::start(&["run", "-d", &image]));
    let addr = |name: &str| {
        let record = record(name);
        record["addr"].as_str().unwrap_or_else(|| panic!("no addr: {record}")).to_owned()
    };
    let at = envs.each_ref().map(|env| addr(env));
    assert_ne!(at[0], at[1]);
    for env in &envs {
        serve_in(env, port, env);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let answered = at.each_ref().map(|at| {
        loop {
            match std::net::TcpStream::connect((at.as_str(), port)) {
                Ok(mut conn) => {
                    let mut name = String::new();
                    io::Read::read_to_string(&mut conn, &mut name).unwrap();
                    break name;
                }
                Err(e) if std::time::Instant::now() > deadline => panic!("{at}:{port}: {e}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
    });
    assert_eq!(answered, envs.each_ref().map(|env| env.to_string()));
}

/// A branch whose original's listener port the host can't take at the
/// copy's address still branches: the copy serves that port in the guest
/// alone, and says why, on `pbox branch`'s stderr and in its record.
/// (Here the 1,024 addresses from 127.0.81.1, where a copy's is the first
/// no environment holds, hold the port, so up to a thousand environments
/// may run on the host.)
#[test]
fn a_copy_whose_port_is_taken_serves_it_guest_only_and_says_why() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let env = Stopping::start(&["run", "-d", &pinned("python")]);
    serve_in(&env, port, "guest");
    let ask = format!(
        "import socket, time
for _ in range(200):
    try: print(socket.create_connection(('127.0.0.1', {port}), timeout=10).recv(9).decode()); break
    except ConnectionRefusedError: time.sleep(0.05)"
    );
    assert_eq!(pbox(&["exec", &env, "python3", "-c", &ask]), "guest\n");
    // Every address from it on, held by another environment or not: one
    // held now may be let go before the branch, and the copy take it.
    let first = u32::from(std::net::Ipv4Addr::new(127, 0, 81, 1));
    let taken: Vec<_> = (first..first + 1024)
        .filter_map(|n| std::net::TcpListener::bind((std::net::Ipv4Addr::from(n), port)).ok())
        .collect();
    let out = pbox_command().args(["branch", &env]).output().unwrap();
    let copy = Stopping(String::from_utf8(out.stdout).unwrap().trim().to_owned());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let copied = (!copy.is_empty()).then(|| record(&copy));
    let answered = pbox(&["exec", &copy, "python3", "-c", &ask]);
    drop(taken);
    assert!(out.status.success(), "{stderr}");
    let why = format!("port {port} isn't reachable in the copy: ");
    assert!(stderr.starts_with(&why), "{stderr}");
    let record = copied.expect("the copy's record");
    let unreachable = record["unreachable"][0].as_str().unwrap_or_default();
    assert!(unreachable.starts_with(&why), "{record}");
    assert_eq!(answered, "guest\n");
}

/// pbox loads no libraries as it starts, linked statically (0.27 ms of a
/// cold start): its ELF has no PT_INTERP, no dynamic loader.
#[test]
fn pbox_is_linked_statically() {
    // The ELF header's fields (64-bit, little-endian) and the type.
    const E_PHOFF: usize = 0x20;
    const E_PHENTSIZE: usize = 0x36;
    const E_PHNUM: usize = 0x38;
    const PT_INTERP: u64 = 3;
    let elf = std::fs::read(env!("CARGO_BIN_EXE_pbox")).unwrap();
    let read = |at: usize, len: usize| {
        let bytes = elf[at..at + len].iter().rev();
        bytes.fold(0u64, |value, &byte| value << 8 | u64::from(byte))
    };
    let at = read(E_PHOFF, 8) as usize;
    let size = read(E_PHENTSIZE, 2) as usize;
    let types = (0..read(E_PHNUM, 2) as usize).map(|i| read(at + i * size, 4));
    assert!(!types.collect::<Vec<_>>().contains(&PT_INTERP), "pbox has a dynamic loader");
}

/// Held by the tests whose `pbox ps` sweeps run/ and by the one whose
/// killed server's files must stay until it sweeps them itself.
fn sweeps_alone() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `pbox ps --json`'s `doing`: an environment's journal, the command it
/// runs while it runs (read from the server's file, not asked of it, so
/// while the command runs too), and the commands that ended, each with
/// its arguments, journal indexes, and exit code; a branch's are its own,
/// as its journal is. A recorded one's stays once it is gone (a
/// recording's); an unrecorded one's goes with it.
#[test]
fn ps_shows_what_an_environment_runs() {
    let _alone = sweeps_alone();
    use serde_json::{Value, json};
    let image = pinned("busybox");
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/doing.pbox"));
    let env = Stopping::run(&["--journal", journal, &image]);
    let doing = |name: &str| -> Value {
        let lines = pbox(&["ps", "--json"]);
        let mut records = lines.lines().map(|line| serde_json::from_str(line).unwrap());
        let ours = records.find(|r: &Value| r["name"] == *name).unwrap();
        ours["doing"].clone()
    };
    pbox(&["exec", &env, "true"]);
    pbox(&["exec", &env, "sh", "-c", "exit 3"]);
    let mut sleeping = pbox_command().args(["exec", &env, "sleep", "2"]).spawn().map(Owned::new);
    let running = loop {
        let running = doing(&env)["running"].clone();
        let ended = sleeping.as_mut().unwrap().try_wait().unwrap().is_some();
        if !running.is_null() || ended {
            break running;
        }
    };
    assert_eq!(running["argv"], json!(["sleep", "2"]), "{running}");
    sleeping.as_mut().unwrap().wait().unwrap();
    let ours = doing(&env);
    assert!(ours["running"].is_null(), "{ours}");
    assert!(
        std::path::Path::new(ours["journal"].as_str().unwrap()).ends_with("doing.pbox"),
        "{ours}"
    );
    let done = ours["done"].as_array().unwrap();
    let argv: Vec<&Value> = done.iter().map(|ran| &ran["argv"]).collect();
    assert_eq!(argv, [&json!(["true"]), &json!(["sh", "-c", "exit 3"]), &json!(["sleep", "2"])]);
    let codes: Vec<&Value> = done.iter().map(|ran| &ran["code"]).collect();
    assert_eq!(codes, [&json!(0), &json!(3), &json!(0)]);
    assert!(done.iter().all(|ran| ran["ended"].as_f64() >= ran["started"].as_f64()), "{ours}");
    let indexes = done.iter().flat_map(|ran| [&ran["at"], &ran["after"]]);
    let indexes: Vec<u64> = indexes.map(|at| at.as_u64().unwrap()).collect();
    assert!(indexes.is_sorted(), "{indexes:?}");
    let starts: Vec<u64> = indexes.iter().step_by(2).copied().collect();
    assert!(starts.windows(2).all(|pair| pair[0] < pair[1]), "{indexes:?}");
    let branch = Stopping::start(&["branch", &env]);
    let theirs = doing(&branch);
    assert_eq!(theirs["done"], serde_json::json!([]), "its own commands alone");
    pbox(&["exec", &branch, "true"]);
    assert_eq!(doing(&branch)["done"][0]["argv"], serde_json::json!(["true"]));
    assert_eq!(doing(&env)["done"], ours["done"], "a branch's command in its original's");
    let named = format!("doing.pbox.{}", &*branch);
    assert!(theirs["journal"].as_str().unwrap().ends_with(&named), "{theirs}");
    // A recording's stays once it is gone; an unrecorded one's goes.
    let recordings = picobox_host::store::data_dir().join("recordings");
    let file = recordings.join(format!("{}.doing", &*env));
    pbox(&["stop", &env]);
    let kept = picobox_host::env::read_doing(&file);
    assert_eq!(kept["done"], ours["done"], "a recording's commands, kept");
    std::fs::remove_file(&file).unwrap();
    let unrecorded = Stopping::run(&[&image]);
    pbox(&["exec", &unrecorded, "true"]);
    let file = recordings.join(format!("{}.doing", &*unrecorded));
    assert_eq!(
        picobox_host::env::read_doing(&file)["done"][0]["argv"],
        serde_json::json!(["true"])
    );
    pbox(&["stop", &unrecorded]);
    assert!(!file.exists(), "an unrecorded one's left after its stop");
}

/// `pbox`, which serves every VM, links none of the image commands' code
/// (TLS, HTTP, archives: `pbox-images`'), seen by their crates'
/// source paths, which their panics' locations carry; `pbox-images`
/// has each.
#[test]
fn pbox_links_no_image_commands() {
    let has = |bin: &str, path: &str| {
        let bytes = std::fs::read(bin).unwrap();
        bytes.windows(path.len()).any(|w| w == path.as_bytes())
    };
    for path in ["/rustls-", "/ureq-", "/ring-", "/tar-", "/flate2-"] {
        assert!(!has(env!("CARGO_BIN_EXE_pbox"), path), "pbox has {path}");
        assert!(has(env!("CARGO_BIN_EXE_pbox-images"), path), "pbox-images lacks {path}");
    }
}

/// An image command runs the `pbox-images` beside `pbox` in its place,
/// with its arguments; a run of an image not here runs its `local` first,
/// and fails as it did. Here a stand-in that records them, written by a
/// process of its own (one of this test's threads' forks holding it open
/// would fail its exec, ETXTBSY), beside a link to `pbox`.
#[test]
fn image_commands_run_pbox_images() {
    let dir = format!("{}/stand-in-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::fs::hard_link(env!("CARGO_BIN_EXE_pbox"), format!("{dir}/pbox")).unwrap();
    let mut write = Command::new("sh");
    write.args(["-c", "cat > \"$0\" && chmod +x \"$0\"", &format!("{dir}/pbox-images")]);
    let mut write = write.stdin(Stdio::piped()).spawn().unwrap();
    let stand_in = b"#!/bin/sh\necho \"$@\" >> \"$0.args\"\nexit 3\n";
    write.stdin.take().unwrap().write_all(stand_in).unwrap();
    assert!(write.wait().unwrap().success());
    let missing = format!("localhost/pbox-test-missing-{}", std::process::id());
    for args in [&["gc", "--dry-run"][..], &["run", &missing, "true"]] {
        let ran = Command::new(format!("{dir}/pbox")).args(args).output().unwrap();
        assert_eq!(ran.status.code(), Some(3), "{args:?}");
    }
    let asked = std::fs::read_to_string(format!("{dir}/pbox-images.args")).unwrap();
    assert_eq!(asked, format!("gc --dry-run\nlocal {missing}\n"));
    std::fs::remove_dir_all(&dir).unwrap();
}
