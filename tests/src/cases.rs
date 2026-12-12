//! Running a tier's cases (tests/commands/commands.json, tests/apps/apps.json):
//! each a command of a real image (pinned by digest) in the VM, its output
//! and exit what the case expects (what docker gives for it).
//!
//! Each case's run goes to target/tmp/<tier>/<image>-<name>.out (its
//! output, exit, and what the kernel lacked; and .want beside it, what it
//! expected, if it failed), and the tier's table to target/tmp/<tier>.md.
//! `PBOX_CASE=<part of image/name>` runs only the cases it names, slow ones
//! too: `PBOX_CASE=golang cargo test --release --test commands`.

use crate::{Outcome, image, root, vm_console};
use picobox_host::Exit;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

/// A case, `name` unique within its image's: run as
/// `docker run [-i] [--entrypoint E] IMAGE CMD...` (with `-i` and this
/// input if it has `stdin`), it prints `want`. `stdin_file` names a file in
/// its tier's scripts/ that is the input instead: a program too long for one line,
/// for a command that reads its program from stdin (`sh -s`, `python3 -`).
struct Case {
    image: String,
    name: String,
    reference: String,
    cmd: Vec<String>,
    entrypoint: Option<String>,
    stdin: Option<String>,
    want: Outcome,
    /// Seconds, not milliseconds (`go build`, a browser): run only with
    /// `--ignored`, or by name.
    slow: bool,
}

/// The cases of `tier`, whose file is `json`.
fn cases(tier: &str, json: &str) -> Vec<Case> {
    let str = |v: &Value| v.as_str().map(String::from);
    let script = |f: String| {
        fs::read_to_string(root().join("tests").join(tier).join("scripts").join(f)).unwrap()
    };
    let spec: Value = serde_json::from_str(json).unwrap();
    let mut cases = Vec::new();
    for (name, image) in spec.as_object().unwrap() {
        for c in image["cases"].as_array().unwrap() {
            cases.push(Case {
                image: name.clone(),
                name: str(&c["name"]).unwrap(),
                reference: str(&image["image"]).unwrap(),
                cmd: c["cmd"].as_array().unwrap().iter().flat_map(str).collect(),
                entrypoint: str(&c["entrypoint"]),
                stdin: str(&c["stdin"]).or_else(|| str(&c["stdin_file"]).map(script)),
                want: Outcome {
                    output: str(&c["out"]).unwrap(),
                    exit: Exit::Code(c["exit"].as_u64().unwrap_or(0) as u8),
                },
                slow: c["slow"].as_bool().unwrap_or(false),
            });
        }
    }
    cases
}

/// A case's name, as PBOX_CASE matches it and its output file is named.
fn full_name(case: &Case) -> String {
    format!("{}/{}", case.image, case.name)
}

/// A tier's test: its cases (all but the slow, or with `slow` the slow
/// ones; or those PBOX_CASE names), all at once, each named uniquely.
pub fn check(tier: &str, json: &str, slow: bool) {
    let cases = cases(tier, json);
    let mut names: Vec<String> = cases.iter().map(full_name).collect();
    names.sort();
    let all = names.len();
    names.dedup();
    assert_eq!(names.len(), all, "two cases share a name");
    match (std::env::var("PBOX_CASE"), slow) {
        (Ok(only), false) => run(tier, cases, |c| full_name(c).contains(&only)),
        (Ok(_), true) => {} // the named cases ran in the other
        (Err(_), slow) => run(tier, cases, |c| c.slow == slow),
    }
}

fn run(tier: &str, cases: Vec<Case>, chosen: impl Fn(&Case) -> bool) {
    let cases: Vec<Case> = cases.into_iter().filter(chosen).collect();
    let dir = root().join("target/tmp").join(tier);
    fs::create_dir_all(&dir).unwrap();
    let results: Vec<(bool, String)> = thread::scope(|s| {
        let runs: Vec<_> = (cases.iter()).map(|case| s.spawn(|| run_one(case, &dir))).collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    let mut report = String::from("| case | command | result | missing |\n|---|---|---|---|\n");
    for (_, row) in &results {
        report += &format!("{row}\n");
    }
    fs::write(dir.with_extension("md"), &report).unwrap();
    print!("{report}");
    let bad: Vec<String> =
        (results.into_iter()).filter(|(ok, _)| !ok).map(|(_, row)| row).collect();
    assert!(bad.is_empty(), "cases to fix:\n{}", bad.join("\n"));
}

/// One case's run, its files written under `dir`: whether it passed, and
/// its row of the table.
fn run_one(case: &Case, dir: &Path) -> (bool, String) {
    let args: Vec<&str> = case.cmd.iter().map(String::as_str).collect();
    let mapped = image(&case.reference); // pulls it, before its config is read
    let config = crate::config(&case.reference);
    let cmd = config.argv(&args, case.entrypoint.as_deref());
    let cmd: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let env: Vec<&str> = config.env.iter().map(String::as_str).collect();
    let stdin = case.stdin.as_ref().map(String::as_bytes);
    let (got, log) = vm_console(mapped, &cmd, &env, &config.cwd, stdin);
    let missing = crate::missing(&log);
    let passed = got == case.want;
    let file = |ext: &str| -> PathBuf { dir.join(format!("{}-{}.{ext}", case.image, case.name)) };
    let show = |o: &Outcome| format!("{}\n[exit: {:?}]\n", o.output, o.exit);
    fs::write(file("out"), show(&got) + &format!("[missing: {}]\n", missing.join(" "))).unwrap();
    let _ = fs::remove_file(file("want"));
    if !passed {
        fs::write(file("want"), show(&case.want)).unwrap();
    }
    let result = if passed { "pass".into() } else { format!("FAIL: {got:?}") };
    let command = cmd.join(" ").replace('|', "\\|").replace('\n', " ");
    (passed, format!("| {} | `{command}` | {result} | {} |", full_name(case), missing.join(" ")))
}
