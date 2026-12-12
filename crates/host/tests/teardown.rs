//! `nook run`'s teardown child: a test binary of its own, as it makes this
//! process the subreaper of what it starts.

use std::process::{Command, Stdio};

/// The child that tears the VM down after `nook run` has exited runs at
/// SCHED_IDLE: on a busy core, woken by nook's exit, it would otherwise
/// run before the harness waiting for nook (the measurements).
#[test]
fn the_teardown_child_runs_idle() {
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/commands/commands.json")).unwrap();
    let busybox = spec["busybox"]["image"].as_str().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_nook"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(["run", busybox, "true"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    // The child, ours now: its policy as it exited, before it is reaped.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let exited = libc::WEXITED | libc::WNOWAIT;
    assert_eq!(unsafe { libc::waitid(libc::P_ALL, 0, &mut info, exited) }, 0);
    let pid = unsafe { info.si_pid() };
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    // After the name's ")": the state is field 3, the policy field 41.
    let fields: Vec<&str> = stat.rsplit_once(')').unwrap().1.split_whitespace().collect();
    unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
    assert_eq!(fields[41 - 3].parse::<i32>().unwrap(), libc::SCHED_IDLE, "{stat}");
}
