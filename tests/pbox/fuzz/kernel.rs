//! The syscall fuzzer Trinity (github.com/kernelslacker/trinity) on the
//! debug kernel, whose overflow checks it trips, for PBOX_TRINITY_SECONDS
//! (60) of the guest's clock (its waits skipped, so far less wall time),
//! with the seed PBOX_TRINITY_SEED (1) (`./test.sh fuzz-kernel [s
//! [seed]]`). Its image is built from trinity.Dockerfile by `pbox build`,
//! once: later builds are its cache's.

use std::fs;
use tests_common::{command, pbox, root, target};

/// Fails if the kernel panics, keeping the journal to replay it with, or
/// if Trinity didn't run.
#[test]
#[ignore]
fn trinity() {
    let var = |name, default| std::env::var(name).unwrap_or_else(|_| String::from(default));
    let (seconds, seed) = (var("PBOX_TRINITY_SECONDS", "60"), var("PBOX_TRINITY_SEED", "1"));
    let dir = target().join("tmp/trinity");
    fs::create_dir_all(&dir).unwrap();
    let image = "localhost/trinity";
    let dockerfile = root().join("tests/pbox/fuzz/trinity.Dockerfile");
    let mut build = command(pbox());
    build.args(["build", "-t", image, "-m", "4g", "-f"]).arg(dockerfile);
    let built = build.arg(&dir).output().unwrap(); // its context: no COPY reads it
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));

    let journal = dir.join("run.pbox");
    let _ = fs::remove_file(&journal); // a panic's, kept
    let mut run = command(pbox());
    run.args(["run", "-m", "4g", "--console", "--journal"]).arg(&journal).arg(image);
    run.args(["/trinity/trinity", "--dangerous", "--hermetic", "--no-cgroup"]);
    run.args(["--no-startup-isolation", "-C", "4", "-s", &seed, "--max-runtime", &seconds]);
    let ran = run.args(["-V", "/tmp"]).output().unwrap();
    let out = String::from_utf8_lossy(&ran.stdout);
    // The kernel's console, on stderr.
    let console = String::from_utf8_lossy(&ran.stderr);
    let count = out.lines().rev().find(|line| line.contains("Ran ") && line.contains(" syscalls"));
    let last = console.lines().last().unwrap_or("");
    let code = ran.status.code();
    println!(
        "trinity: seed {seed}, {seconds} s: {}, exit {code:?} ({last})",
        count.unwrap_or("no count")
    );
    if console.contains("guest kernel panicked") {
        let is_told = |l: &&str| !l.starts_with("missing") && !l.starts_with("absorbed");
        let told: Vec<&str> = console.lines().filter(is_told).collect();
        println!("{}", told[told.len().saturating_sub(20)..].join("\n"));
        panic!(
            "the kernel panicked; replay: {} replay --console {}",
            pbox().display(),
            journal.display()
        );
    }
    assert!(count.is_some(), "trinity didn't run: {out}{console}");
    fs::remove_file(&journal).unwrap();
}
