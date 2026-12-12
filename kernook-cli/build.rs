// KERNOOK_COMMIT, the commit nook is built from (`nook --version`; the benchmark harness's
// build.rs is this file too, for its in-process replays). Only nook and
// the benchmarks rebuild when HEAD moves: the kernook library, the binding, and
// the tests don't carry it.

use std::path::Path;
use std::process::Command;

fn main() {
    // The commit nook is built from (`nook --version`), which the benchmarks check
    // against the tree's HEAD before it measures, "-dirty" after it if
    // nook's sources (the core's crates, this one, and the build's files)
    // have uncommitted changes, which the benchmarks refuse to measure. Run again
    // when HEAD moves: its file (a checkout, a detached HEAD) and its
    // reflog (a commit, a reset), a worktree's own two; and when one of
    // those sources changes.
    let git = |args: &[&str]| Command::new("git").args(args).output().unwrap().stdout;
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    let top = text(git(&["rev-parse", "--show-toplevel"]));
    let top = Path::new(top.trim());
    let sources =
        ["kernook", "kernook-*", "Cargo.toml", "Cargo.lock", ".cargo", "rust-toolchain.toml"];
    let of_sources = |args: &[&str]| {
        let mut git = Command::new("git");
        git.current_dir(top).args(args).arg("--").args(sources);
        git.output().unwrap().stdout
    };
    // --no-optional-locks: a commit made while this builds isn't refused
    // for the index's lock.
    let changed = of_sources(&["--no-optional-locks", "status", "--porcelain", "-uno"]);
    let dirty = if changed.is_empty() { "" } else { "-dirty" };
    let commit = text(git(&["rev-parse", "HEAD"]));
    println!("cargo:rustc-env=KERNOOK_COMMIT={}{dirty}", commit.trim());
    for file in text(of_sources(&["ls-files"])).lines() {
        println!("cargo:rerun-if-changed={}", top.join(file).display());
    }
    let paths = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "HEAD",
        "--git-path",
        "logs/HEAD",
    ]);
    for path in String::from_utf8(paths).unwrap().lines().filter(|p| Path::new(p).exists()) {
        println!("cargo:rerun-if-changed={path}");
    }
}
