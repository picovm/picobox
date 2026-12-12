//! `pbox run`'s teardown child: a test binary of its own, as it makes this
//! process the subreaper of what it starts.

use std::collections::BTreeSet;
use std::process::{Command, Stdio};

/// The child that tears the VM down after `pbox run` has exited runs at
/// SCHED_IDLE: on a busy core, woken by pbox's exit, it would otherwise
/// run before the harness waiting for pbox. And it is still there once
/// every thread of pbox has ended: had it gone first, pbox's last thread
/// (KVM's huge-page recovery thread) would tear the VM down and pbox's
/// exit would wait for it. On two cores, as back-to-back runs were timed,
/// a child that ended at pbox's main thread's exit did first in a quarter
/// of runs. And it may run on every core this test may (and more, if the
/// test was started under taskset), though pbox ran on two
/// (a timed run's on one): kept to them, under a timing loop it waited
/// there, and hundreds piled up.
#[test]
fn the_teardown_child_runs_idle_last_and_anywhere() {
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let ours = allowed("self");
    two_cores();
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/commands/commands.json")).unwrap();
    let busybox = spec["busybox"]["image"].as_str().unwrap();
    for _ in 0..50 {
        let mut run = Command::new(env!("CARGO_BIN_EXE_pbox"))
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
            .args(["run", busybox, "true"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pbox = run.id();
        // pbox's end, every thread of it gone: left unreaped, so its
        // teardown child, ours from then on, is still to be found.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let unreaped = libc::WEXITED | libc::WNOWAIT;
        assert_eq!(unsafe { libc::waitid(libc::P_PID, pbox, &mut info, unreaped) }, 0);
        let children = children();
        let others: Vec<u32> = children.iter().copied().filter(|&pid| pid != pbox).collect();
        let [child] = others[..] else { panic!("pbox {pbox}, our children {children:?}") };
        let fields = stat(child);
        assert_ne!(fields[0], "Z", "the teardown child ended before pbox");
        assert!(run.wait().unwrap().success());
        // Its policy and cores as it exited, before it is reaped.
        assert_eq!(unsafe { libc::waitid(libc::P_PID, child, &mut info, unreaped) }, 0);
        let fields = stat(child);
        let cores = allowed(&child.to_string());
        unsafe { libc::waitpid(child as i32, std::ptr::null_mut(), 0) };
        assert_eq!(fields[41 - 3].parse::<i32>().unwrap(), libc::SCHED_IDLE, "{fields:?}");
        assert!(ours.is_subset(&cores), "the teardown child's cores {cores:?}, ours {ours:?}");
    }
}

/// This thread, and what it starts, on the first two of its cores.
fn two_cores() {
    let size = std::mem::size_of::<libc::cpu_set_t>();
    let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::sched_getaffinity(0, size, &mut allowed) }, 0);
    let mut two: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let all = 0..libc::CPU_SETSIZE as usize;
    let cores = all.filter(|&c| unsafe { libc::CPU_ISSET(c, &allowed) });
    cores.take(2).for_each(|c| unsafe { libc::CPU_SET(c, &mut two) });
    assert_eq!(unsafe { libc::sched_setaffinity(0, size, &two) }, 0);
}

/// This process's children, every thread's (a reaped pbox's teardown
/// child among them).
fn children() -> Vec<u32> {
    let tasks = std::fs::read_dir("/proc/self/task").unwrap();
    let lists = tasks.map(|task| std::fs::read_to_string(task.unwrap().path().join("children")));
    let lists: Vec<String> = lists.map(Result::unwrap).collect();
    lists.iter().flat_map(|list| list.split_whitespace()).map(|pid| pid.parse().unwrap()).collect()
}

/// The cores process `pid` may run on.
fn allowed(pid: &str) -> BTreeSet<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let list = status.lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:")).unwrap();
    // Ranges, as `0-30,32-63`.
    let range = |part: &str| {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        first.parse().unwrap()..=last.parse().unwrap()
    };
    list.trim().split(',').flat_map(range).collect()
}

/// `/proc/<pid>/stat`'s fields after the name's ")": the state, field 3,
/// first.
fn stat(pid: u32) -> Vec<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit_once(')').unwrap().1.split_whitespace().map(String::from).collect()
}
