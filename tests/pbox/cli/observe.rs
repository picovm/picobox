//! What `pbox` shows of a run when asked: the kernel's console, the
//! trace, the counts (`--stat`), and the kernel's functions by name.

use super::*;

/// The kernel's console comes only with `--console`: without it, a program's
/// stderr is its own and nothing missing is reported.
#[test]
fn console_only_when_asked() {
    let image = reference("busybox");
    let stderr = |flags: &[&str]| {
        let args = [&["run"], flags, &[&image, "cat", "/proc/no-such-file"]].concat();
        String::from_utf8(pbox_command().args(args).output().unwrap().stderr).unwrap()
    };
    assert!(!stderr(&[]).contains("missing"));
    assert!(stderr(&["--console"]).contains("missing /proc/no-such-file"));
}

/// `--trace` prints a line per syscall, which `--console` doesn't, and a
/// journal recorded without it replays with it (the syscalls tier's `signals_traced`);
/// an environment (`-d`) refuses it.
#[test]
fn trace_only_when_asked() {
    let image = reference("busybox");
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

/// A trace line carries its journal index (cat's two sendfiles are events
/// 0 and 1) and the instructions that call took. A replay of the journal
/// cut short says where the guest was when it failed.
#[test]
fn a_trace_line_joins_its_journal() {
    let image = reference("busybox");
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/joined.pbox"));
    let args = ["run", "-i", "--trace", "--journal", journal, &image, "cat"];
    let mut command = pbox_command();
    command.args(args).stdin(ready_stdin(b"hi\n")).stdout(Stdio::null()).stderr(Stdio::piped());
    let child = command.spawn().map(Owned::new).unwrap();
    let trace = String::from_utf8(child.wait_with_output().unwrap().stderr).unwrap();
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
}

/// `--stat` prints its fields on stderr, a line each or (`--stat=json`) one
/// JSON line, leaving stdout and the exit code to the program. A run and
/// its replay count the same instructions. Where the host has no counter
/// (perf_event_paranoid, no PMU) they are null. `-d` refuses it.
#[test]
fn stat_counts_a_run_from_the_host() {
    let image = reference("busybox");
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/stat.pbox"));
    // cat's 3 bytes from stdin, to stdout.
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
    let json = stat(&["--stat=json", "--journal", journal]);
    let parsed = |json: &str| -> serde_json::Value {
        serde_json::from_str(json.lines().last().unwrap()).expect("one JSON line")
    };
    let recorded = parsed(&json);
    // The JSON's keys come sorted (serde_json's map).
    let keys: Vec<&str> = recorded.as_object().unwrap().keys().map(String::as_str).collect();
    let mut names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    names.sort();
    assert_eq!(keys, names, "{text}{json}");
    let all =
        ["branches", "first_output_us", "instructions", "started_unix_us", "vm_us", "wall_us"];
    assert_eq!(keys, all, "its fields");
    let calls = |name: &str| recorded[name].as_u64().unwrap();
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
    // Branches, where the host counts them: fewer than the instructions,
    // and the replay's the run's.
    if let Some(branches) = recorded["branches"].as_u64() {
        assert!(0 < branches && branches < calls("instructions"), "{json}");
        assert_eq!(replayed["branches"], recorded["branches"]);
    }
}

/// `--stat`'s `branches`: two runs of one program count the same, and a
/// loop that runs once more counts more. Null without a branch counter.
#[test]
fn stat_counts_a_runs_branches() {
    let image = reference("busybox");
    let branches = |iterations: u32| {
        let script = format!("i=0; while [ $i -lt {iterations} ]; do i=$((i+1)); done");
        let run = ["run", "--stat=json", &image, "sh", "-c", &script];
        let out = pbox_command().args(run).output().unwrap();
        assert!(out.status.success(), "{script}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        let stat: serde_json::Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
        assert!(stat.get("branches").is_some(), "{stderr}");
        stat["branches"].as_u64()
    };
    let [first, again, longer] = [100, 100, 101].map(branches);
    if first.is_none() {
        assert_eq!([again, longer], [None; 2], "the host has no branch counter");
        return;
    }
    assert_eq!(first, again, "one program's");
    assert!(longer > first, "{longer:?} after {first:?}");
}

/// `pbox exec --stat[=json]` counts one command, from EXEC to EXITED: a
/// busy loop counts more than `true` before and after it (a counter run
/// from the server's start would not). Null where the host can't count;
/// a plain exec prints no stat.
#[test]
fn exec_stat_counts_a_command() {
    let env = Stopping::run(&[&reference("busybox")]);
    let stderr = |args: &[&str]| {
        let out = pbox_command().arg("exec").args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let counts = |script| {
        let json = stderr(&["--stat=json", &env, "sh", "-c", script]);
        let stat: serde_json::Value = serde_json::from_str(&json).expect("one JSON line");
        assert_eq!(stat.as_object().unwrap().len(), 2, "{json}");
        [stat["instructions"].as_u64(), stat["branches"].as_u64()]
    };
    let busy_loop = "i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done";
    let counts = ["true", busy_loop, "true"].map(counts);
    let text = stderr(&["--stat", &env, "true"]);
    let block = text.strip_prefix("pbox stat:\n").expect(&text);
    let lines: Vec<(&str, &str)> =
        block.lines().map(|line| line.trim_start().split_once("  ").expect(&text)).collect();
    let names: Vec<&str> = lines.iter().map(|(_, name)| *name).collect();
    assert_eq!(names, ["instructions", "branches"], "{text}");
    let value = lines[0].0;
    assert_eq!(stderr(&[&env, "true"]), "", "a plain exec's");
    if !can_count() {
        assert_eq!((counts, value), ([[None; 2]; 3], "unavailable"), "the host has no counter");
        return;
    }
    let [before, busy, after] = counts.map(|[instructions, _]| instructions.expect("counted"));
    assert!(before < busy && after < busy, "{counts:?}");
    // Where the host counts branches too.
    if let [[_, Some(before)], [_, Some(busy)], [_, Some(after)]] = counts {
        assert!(before < busy && after < busy, "{counts:?}");
    }
    assert!(value.parse::<u64>().is_ok(), "{text}");
}

/// Whether `pbox run --stat` counts the guest's instructions on this host.
fn can_count() -> bool {
    let run = ["run", "--stat=json", &reference("busybox"), "true"];
    let out = pbox_command().args(run).output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    let stat: serde_json::Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    !stat["instructions"].is_null()
}

/// pbox needs nothing but itself to name the kernel's functions: a copy
/// run with an empty PATH names them in a failed replay's report.
#[test]
fn pbox_alone_names_the_kernels_functions() {
    let dir = format!("{}/alone-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    std::fs::create_dir_all(&dir).unwrap();
    let copy = format!("{dir}/pbox");
    std::fs::copy(pbox_exe(), &copy).unwrap();
    // For a pull, if its image isn't here yet.
    let images = format!("{dir}/pbox-images");
    let _ = std::fs::remove_file(&images);
    std::fs::hard_link(pbox_images(), images).unwrap();
    let alone = |args: &[&str]| {
        let mut command = Command::new(&copy);
        command.env_clear().env("HOME", std::env::var_os("HOME").unwrap()).env("PATH", &dir);
        command.env("XDG_DATA_HOME", tests_common::data().parent().unwrap());
        command.current_dir(&dir).args(args);
        // Another test's fork can hold the copy's write fd until its exec:
        // ETXTBSY for a moment, retried.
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
    let journal = format!("{dir}/journal");
    // Its last response the end of its stdin, which the replay asks past
    // once the journal is cut short.
    let forks = "for i in $(seq 20); do echo $i | cat >/dev/null; done; cat";
    let run = ["run", "-i", "--journal", &journal, &reference("busybox"), "sh", "-c", forks];
    assert!(alone(&run).status.success());
    // The journal less its last event (each a u32 length, then bytes).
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
    std::fs::remove_dir_all(&dir).unwrap();
}
