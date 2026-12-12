//! `pbox run`'s output, at its end once it has exited: a test binary of
//! its own, as another test's spawn could fork while pbox's output pipe is
//! open and hold a copy of it until its exec.

use std::io::Read;
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};

/// Once `pbox run` has exited, its output is at its end: the VM's teardown,
/// which goes on after it, holds no copy of it (a harness reads output
/// until it closes, and would wait out the teardown).
#[test]
fn output_ends_with_pbox() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../images/commands.json")).unwrap();
    let busybox = spec["busybox"]["image"].as_str().unwrap();
    let mut child = Command::new(picobox_tests::pbox())
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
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
