//! `pbox run`'s teardown child: a test binary of its own, as it makes this
//! process the subreaper of what it starts.

use std::collections::BTreeSet;
use std::process::Stdio;
use std::sync::Mutex;
use tests_common::stat_fields;

/// Held by each test: our children are every test's.
static ALONE: Mutex<()> = Mutex::new(());

/// The child that tears the VM down after `pbox run` has exited runs at
/// SCHED_IDLE, or on a busy core it would run before the harness waiting
/// for pbox. It outlives every thread of pbox, or pbox's last thread (KVM's
/// huge-page recovery) would tear the VM down and pbox's exit wait for it.
/// And it may run on any core this test may, not only pbox's two, or
/// under a tight loop of runs the children pile up there.
#[test]
fn the_teardown_child_runs_idle_last_and_anywhere() {
    let _alone = ALONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let ours = allowed("self");
    two_cores();
    let busybox = &tests_common::reference("busybox");
    for _ in 0..50 {
        let mut run = tests_common::command(tests_common::pbox())
            .current_dir(tests_common::root())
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
        let fields = stat_fields(child).unwrap();
        assert_ne!(fields[0], "Z", "the teardown child ended before pbox");
        assert!(run.wait().unwrap().success());
        // Its policy and cores as it exited, before it is reaped.
        assert_eq!(unsafe { libc::waitid(libc::P_PID, child, &mut info, unreaped) }, 0);
        let fields = stat_fields(child).unwrap();
        let cores = allowed(&child.to_string());
        unsafe { libc::waitpid(child as i32, std::ptr::null_mut(), 0) };
        assert_eq!(fields[41 - 3].parse::<i32>().unwrap(), libc::SCHED_IDLE, "{fields:?}");
        assert!(ours.is_subset(&cores), "the teardown child's cores {cores:?}, ours {ours:?}");
    }
}

/// A live environment's server answers a stop, then exits before its
/// VM's teardown (closing a KVM VM waits for RCU), left to a child as
/// `pbox run`'s: whoever waits for the server (`pbox build`'s steps)
/// waits for the answer alone. Seen while the teardown lasts (~10 ms),
/// as the test above sees `pbox run`'s.
#[test]
fn a_server_exits_before_its_teardown() {
    let _alone = ALONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let busybox = &tests_common::reference("busybox");
    let name = format!("server-teardown-{}", std::process::id());
    let pbox = |args: &[&str]| {
        let mut command = tests_common::command(tests_common::pbox());
        let ran = command.current_dir(tests_common::root()).args(args).output().unwrap();
        assert!(ran.status.success(), "pbox {args:?}: {}", String::from_utf8_lossy(&ran.stderr));
    };
    pbox(&["run", "-d", "--name", &name, busybox]);
    // The server, its starter gone: ours.
    let [server] = children()[..] else { panic!("our children {:?}", children()) };
    pbox(&["stop", &name]);
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let unreaped = libc::WEXITED | libc::WNOWAIT;
    assert_eq!(unsafe { libc::waitid(libc::P_PID, server, &mut info, unreaped) }, 0);
    let others: Vec<u32> = children().into_iter().filter(|&pid| pid != server).collect();
    let [child] = others[..] else { panic!("server {server}, our children {others:?}") };
    let fields = stat_fields(child).unwrap();
    assert_ne!(fields[0], "Z", "the teardown child ended before the server");
    for pid in [server, child] {
        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) };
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
