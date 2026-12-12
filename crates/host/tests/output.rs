//! `nook run`'s output, at its end once it has exited: a test binary of
//! its own, as no other test may spawn a program beside it. A spawn forks
//! this process, copying each fd it has, the pipe of nook's output among
//! them if the fork came while that pipe was being made, and holds the copy
//! until its exec, under load for longer than nook runs (cli.rs's tests
//! made this one fail 8 runs of 25 at a load of 60, none run one at a time).

use std::io::Read;
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};

/// Once `nook run` has exited, its output is at its end: the VM's teardown,
/// which goes on after it, holds no copy of it (a harness reads output
/// until it closes, and would wait out the teardown).
#[test]
fn output_ends_with_nook() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/commands/commands.json")).unwrap();
    let busybox = spec["busybox"]["image"].as_str().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nook"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(["run", busybox, "echo", "hi"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(child.wait().unwrap().success());
    let mut out = child.stdout.take().unwrap();
    unsafe { libc::fcntl(out.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    let mut all = Vec::new();
    let read = out.read_to_end(&mut all);
    assert_eq!((read.ok(), &all[..]), (Some(3), &b"hi\n"[..]), "output still open");
}
