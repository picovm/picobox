//! stress-ng (github.com/ColinIanKing/stress-ng) in a live environment,
//! in rounds, for PBOX_STRESS_SECONDS (60) of wall time.

use picobox_runtime::Exec;
use picobox_runtime::env::{Env, ExecOptions, Exited, Source};
use std::fs;
use std::io;
use std::time::{Duration, Instant};
use tests_common::{data, detached, exec, pbox, served, target};

/// stress-ng's image, its linux/amd64 manifest.
const IMAGE: &str = "colinianking/stress-ng@sha256:cdd4634a3ac6983afa08788a6a8bc5cf78a9e3dace97a443e7785e747441fe2a";

/// A round's stressors, at once. Left out: brk, which takes all RAM by
/// design; rename, open, dentry, pipe and hdd, which ask for calls the
/// kernel lacks.
const STRESSORS: [&str; 14] = [
    "cpu", "fork", "sock", "sockpair", "mmap", "vm", "stack", "link", "futex", "sigq", "clock",
    "poll", "get", "io",
];

/// A round's bound in bogo-ops for each stressor: stress-ng's `-t` is the
/// guest's clock, which a busy stressor barely moves.
const OPS: &str = "200";

/// Past this, a round is stuck, and the environment with it.
const ROUND: Duration = Duration::from_secs(600);

/// A leak: free memory after the last round short of after the first by
/// more than this.
const LEAK_KIB: u64 = 1024;

/// Rounds until the time is up. Fails if a round doesn't end by
/// stress-ng's own exit (a kernel panic, the environment gone or stuck)
/// or memory leaks, keeping the journal; a round stress-ng fails (a
/// stressor's error) is counted, not failed on.
#[test]
#[ignore]
fn stress() {
    let seconds: u64 = std::env::var("PBOX_STRESS_SECONDS").map_or(60, |s| s.parse().unwrap());
    let dir = target().join("tmp/stress");
    fs::create_dir_all(&dir).unwrap();
    let journal = dir.join("run.pbox");
    let _ = fs::remove_file(&journal);
    let recorded = journal.to_str().unwrap();
    let mut run = detached(&["--console", "--journal", recorded, "--entrypoint", "", IMAGE]);
    let env = Env::open(data(), &served(&mut run)).unwrap();
    let mut argv = vec!["stress-ng".to_string()];
    for stressor in STRESSORS {
        argv.extend([format!("--{stressor}"), "1".into(), format!("--{stressor}-ops"), OPS.into()]);
    }
    argv.extend(["-t".into(), "60s".into()]);
    let command = Exec { cwd: "/".into(), argv, ..Exec::default() };

    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut rounds, mut failed, mut first) = (0, 0, None);
    let mut gone = None;
    while Instant::now() < end {
        let deadline = Instant::now() + ROUND;
        let mut check = || {
            let is_past = Instant::now() >= deadline;
            if is_past { Err(io::ErrorKind::TimedOut.into()) } else { Ok(()) }
        };
        let options = ExecOptions { check: Some(&mut check), ..ExecOptions::default() };
        match env.exec(&command, options, &mut io::sink(), &mut io::sink()) {
            Ok(Exited { code: 0, .. }) => {}
            Ok(_) => failed += 1,
            Err(error) => {
                gone = Some(error.to_string());
                break;
            }
        }
        rounds += 1;
        if first.is_none() {
            first = Some(mem_free(&env));
        }
    }
    let last = gone.is_none().then(|| mem_free(&env));
    let kib = |k: Option<u64>| k.map_or("-".into(), |k| k.to_string());
    let (from, to) = (kib(first), kib(last));
    println!("stress: {rounds} rounds in {seconds} s, {failed} failed; MemFree {from} to {to} KiB");
    let leaked = first.zip(last).is_some_and(|(first, last)| first > last + LEAK_KIB);
    if gone.is_some() || leaked {
        let console = data().join(format!("run/{}.console", env.name()));
        let console = fs::read_to_string(console).unwrap_or_default();
        let kept: Vec<&str> = console.lines().filter(|l| !l.starts_with("missing")).collect();
        println!("{}", kept[kept.len().saturating_sub(20)..].join("\n"));
        let replay = format!("{} replay --console {}", pbox().display(), journal.display());
        panic!("stress: {}; replay: {replay}", gone.unwrap_or("a leak".into()));
    }
    env.stop().unwrap();
    fs::remove_file(&journal).unwrap();
}

/// The environment's free memory, /proc/meminfo's MemFree, in KiB.
fn mem_free(env: &Env) -> u64 {
    let command = exec(&["cat", "/proc/meminfo"]);
    let mut out = Vec::new();
    let ran = env.exec(&command, ExecOptions::default(), &mut out, &mut io::sink());
    assert_eq!(ran.unwrap().code, 0);
    let meminfo = String::from_utf8(out).unwrap();
    let line = meminfo.lines().find(|l| l.starts_with("MemFree:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}
