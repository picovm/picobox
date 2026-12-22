//! Stopping a run or an environment, and going on after a stop; a
//! journal recorded to a FIFO.

use super::*;

/// A stop ends the environment at once, as `docker kill` does: a
/// background job that ignores SIGTERM and spins on syscalls doesn't hold it.
/// At stop's answer the socket is gone; its VM's process (the default
/// forked server's) exits after, in KVM's teardown (environments.md),
/// given five seconds on a loaded host.
#[test]
fn a_stop_waits_for_no_background_job() {
    let script = "(trap '' TERM; while :; do echo; done) >/dev/null 2>&1 &";
    let name = format!("spinning-{}", std::process::id());
    let name = Stopping::start(&["create", "--name", &name, &reference("busybox")]);
    assert!(exec_within(10, &name, &["sh", "-c", script]).status.success());
    std::thread::sleep(std::time::Duration::from_millis(300)); // the trap set
    let [pid] = tests_common::pids_with(&["--name", &name])[..] else { panic!("its VM's pid") };
    // SAFETY: pidfd_open takes no pointers.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    assert!(pidfd >= 0, "pidfd_open: {}", io::Error::last_os_error());
    let mut stop = pbox_command().args(["stop", &name]).spawn().map(Owned::new).unwrap();
    let start = std::time::Instant::now();
    let stopped = loop {
        if let Some(status) = stop.try_wait().unwrap() {
            break status;
        }
        if start.elapsed().as_secs() >= 5 {
            pbox(&["stop", &name]);
            panic!("the stop waits on the background job");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(stopped.success(), "pbox stop: {stopped}");
    let socket = tests_common::data().join(format!("run/{}.sock", name.0));
    assert!(!socket.exists(), "{} is left", socket.display());
    let mut exited = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, ours.
    let ready = unsafe { libc::poll(&mut exited, 1, 5000) };
    // SAFETY: our fd, not used after.
    unsafe { libc::close(pidfd) };
    assert_eq!(ready, 1, "its VM is left running");
}

/// A loop that takes a second or so, as a shell command, and what it
/// prints.
const LOOP: (&str, &str) =
    ("i=0; while [ $i -lt 1500000 ]; do i=$((i+1)); done; echo $i", "1500000\n");

/// Stop and continue process `pid` three times, 300 ms apart (a terminal's
/// Ctrl-Z and `fg`): each signal ends KVM_RUN, which `Vm::run` returns as
/// `Ran::Signal`, for its caller to run on from.
fn stop_and_go(pid: u32) {
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(300));
        unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
        std::thread::sleep(std::time::Duration::from_millis(100));
        unsafe { libc::kill(pid as i32, libc::SIGCONT) };
    }
}

/// `pbox run`, stopped and continued as it runs, finishes as it would.
#[test]
fn a_stopped_run_goes_on() {
    let run = pbox_command()
        .args(["run", &reference("busybox"), "sh", "-c", LOOP.0])
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    stop_and_go(run.id());
    let out = run.wait_with_output().unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout)), (Some(0), LOOP.1.into()));
}

/// A live environment, stopped and continued during a command, finishes
/// it as it would.
#[test]
fn a_stopped_environment_goes_on() {
    let name = format!("stopped-{}", std::process::id());
    let id = Stopping::run(&["--name", &name, &reference("busybox")]);
    let [pid] = tests_common::pids_with(&["--name", &name])[..] else { panic!("its VM's pid") };
    let exec =
        pbox_command().args(["exec", &id, "sh", "-c", LOOP.0]).stdout(Stdio::piped()).spawn();
    let exec = exec.map(Owned::new).unwrap();
    stop_and_go(pid);
    let out = exec.wait_with_output().unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout)), (Some(0), LOOP.1.into()));
}

/// `pbox stop` returns once the journal is whole, however long its end
/// takes to write: a stop the environment took isn't killed. Here the
/// journal is a FIFO kept full until two seconds into the stop.
#[test]
fn stop_waits_for_the_journal() {
    let fifo = format!("{}/stop-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (name, pipe, mut journal) = recording_to_a_fifo(&fifo);
    let filled = fill_but_a_wait(&pipe);
    let stop = std::thread::spawn(move || pbox_command().args(["stop", &name]).status().unwrap());
    std::thread::sleep(std::time::Duration::from_secs(2));
    let mut rest = Vec::new();
    drain(&pipe, &mut rest); // the filling: the journal's end goes on
    assert!(stop.join().unwrap().success());
    drain(&pipe, &mut rest);
    journal.extend(&rest[filled..]);
    std::fs::remove_file(&fifo).unwrap();
    std::fs::write(&fifo, journal).unwrap();
    let replay = pbox_command().args(["replay", &fifo]).output().unwrap();
    assert!(replay.status.success(), "{}", String::from_utf8_lossy(&replay.stderr));
}

/// A stop the environment took but couldn't finish (its journal's reader
/// gone) fails, the journal cut short. The reader is a `cat`, not an fd
/// of ours, which another case's fork could hold open.
#[test]
fn a_failed_stop_fails() {
    let tmp = env!("CARGO_TARGET_TMPDIR");
    let fifo = format!("{tmp}/failed-stop-{}.pbox", std::process::id());
    let read = format!("{fifo}.read");
    mkfifo(&fifo);
    let out = std::fs::File::create(&read).unwrap();
    let reader = Command::new("cat").arg(&fifo).stdout(out).spawn().map(Owned::new).unwrap();
    let name = Stopping::start(&["create", "--journal", &fifo, &reference("busybox")]);
    until_waiting(|journal| *journal = std::fs::read(&read).unwrap());
    // With the reader stopped and the FIFO full, the stop is taken and its
    // next record waits until the reader is gone.
    let pid = reader.id() as i32;
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    unsafe { libc::waitpid(pid, &mut 0, libc::WUNTRACED) };
    let filler = std::fs::File::options().write(true).open(&fifo).unwrap();
    fill_but_a_wait(&filler);
    let stop = std::thread::spawn(move || pbox_command().args(["stop", &name]).output().unwrap());
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(reader); // killed
    let stop = stop.join().unwrap();
    let why = String::from_utf8_lossy(&stop.stderr);
    assert!(!stop.status.success() && why.contains("cut short"), "{}: {why}", stop.status);
    std::fs::remove_file(&fifo).unwrap();
    std::fs::remove_file(&read).unwrap();
}

/// A stop the environment can't take within ten seconds is killed and
/// fails, the journal cut short. Here the journal's FIFO stays full, so
/// the server never gets to take the request.
#[test]
fn a_killed_stop_fails() {
    use std::os::fd::AsRawFd;
    let fifo = format!("{}/killed-stop-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (name, pipe, _) = recording_to_a_fifo(&fifo);
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) } as usize;
    (&pipe).write_all(&vec![0; size]).unwrap();
    let stop = pbox_command().args(["stop", &name]).output().unwrap();
    let why = String::from_utf8_lossy(&stop.stderr);
    assert!(!stop.status.success() && why.contains("cut short"), "{}: {why}", stop.status);
    assert!(why.contains("within 10 s"), "{why}");
    std::fs::remove_file(&fifo).unwrap();
}

/// A killed stop still fails as cut short when another `pbox ps` or start
/// swept the dead server's socket first. The test removes the socket once
/// the stop holds its server's pidfd, so the race lands every time.
#[test]
fn a_killed_stop_fails_its_socket_swept() {
    use std::os::fd::AsRawFd;
    let fifo = format!("{}/swept-stop-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (name, pipe, _) = recording_to_a_fifo(&fifo);
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) } as usize;
    (&pipe).write_all(&vec![0; size]).unwrap();
    let stop = pbox_command().args(["stop", &name]).stderr(Stdio::piped()).spawn().unwrap();
    let fds = format!("/proc/{}/fd", stop.id());
    tests_common::wait_for("the stop to hold its server's pidfd", || {
        let fds = std::fs::read_dir(&fds).into_iter().flatten().flatten();
        let mut links = fds.filter_map(|fd| std::fs::read_link(fd.path()).ok());
        links.find(|link| link == std::path::Path::new("anon_inode:[pidfd]"))
    });
    let socket = tests_common::data().join(format!("run/{}.sock", &*name));
    std::fs::remove_file(socket.with_extension("json")).unwrap();
    std::fs::remove_file(&socket).unwrap();
    let stop = stop.wait_with_output().unwrap();
    let why = String::from_utf8_lossy(&stop.stderr);
    assert!(!stop.status.success() && why.contains("cut short"), "{}: {why}", stop.status);
    std::fs::remove_file(&fifo).unwrap();
}

/// A stop's name is free at once (the server's teardown after it exits:
/// `teardown.rs`).
#[test]
fn a_stopped_name_is_free_at_once() {
    let name = format!("teardown-{}", std::process::id());
    busybox(Some(&name)).stop().unwrap();
    busybox(Some(&name)).stop().unwrap();
}

/// A name with only a socket left, its server dead and its record gone,
/// is free to start.
#[test]
fn a_dead_socket_leaves_its_name_free() {
    let name = format!("dead-socket-{}", std::process::id());
    let run = tests_common::data().join("run");
    std::fs::create_dir_all(&run).unwrap();
    drop(std::os::unix::net::UnixListener::bind(run.join(format!("{name}.sock"))).unwrap());
    busybox(Some(&name)).stop().unwrap();
}

/// A start that fails once its journal is open leaves a FIFO journal, the
/// caller's, where it was. Here the console's file is a directory.
#[test]
fn a_failed_start_leaves_a_fifo_journal() {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let name = format!("failed-start-{}", std::process::id());
    let fifo = format!("{}/{name}.pbox", env!("CARGO_TARGET_TMPDIR"));
    mkfifo(&fifo);
    // Both ends held, so pbox's open finds a reader.
    let mut ends = std::fs::File::options();
    let _pipe = ends.read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&fifo).unwrap();
    let console = tests_common::data().join(format!("run/{name}.console"));
    std::fs::create_dir_all(&console).unwrap();
    let busybox = reference("busybox");
    let run = pbox_command()
        .args(["create", "--name", &name, "--console", "--journal", &fifo, &busybox])
        .output();
    let run = run.unwrap();
    let why = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success() && why.contains("didn't start"), "{why}");
    assert!(run.stdout.is_empty());
    let kind = std::fs::symlink_metadata(&fifo).map(|m| m.file_type().is_fifo());
    assert!(matches!(kind, Ok(true)), "{kind:?}");
    std::fs::remove_dir(&console).unwrap();
    std::fs::remove_file(&fifo).unwrap();
}

/// A busybox environment journaling to the FIFO `fifo`, at its first wait
/// for a command, and the journal so far. We hold both ends, not blocking,
/// so pbox's open finds a reader.
fn recording_to_a_fifo(fifo: &str) -> (Stopping, std::fs::File, Vec<u8>) {
    use std::os::unix::fs::OpenOptionsExt;
    mkfifo(fifo);
    let mut ends = std::fs::File::options();
    let pipe = ends.read(true).write(true).custom_flags(libc::O_NONBLOCK).open(fifo).unwrap();
    let name = Stopping::start(&["create", "--journal", fifo, &reference("busybox")]);
    let journal = until_waiting(|journal| drain(&pipe, journal));
    (name, pipe, journal)
}

/// Fill the empty FIFO `pipe` but for room for the POLL response (32
/// bytes) journaled before a stop is taken; returns the bytes written.
fn fill_but_a_wait(pipe: &std::fs::File) -> usize {
    use std::os::fd::AsRawFd;
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) } as usize;
    let mut writer = pipe;
    writer.write_all(&vec![0; size - 38]).unwrap();
    size - 38
}

fn mkfifo(path: &str) {
    let _ = std::fs::remove_file(path);
    let path = std::ffi::CString::new(path).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

/// Wait for init's first empty CONTROL read. A pause in the writing
/// could just mean the VMM was preempted.
fn until_waiting(mut read: impl FnMut(&mut Vec<u8>)) -> Vec<u8> {
    let mut journal = Vec::new();
    let waiting = |journal: &[u8]| {
        picobox_runtime::journal::parse(journal).is_ok_and(|(_, events)| {
            events_of(events).iter().any(|(result, _)| *result == -libc::EAGAIN as i64)
        })
    };
    tests_common::wait_for("the journal to reach the first wait for a command", || {
        read(&mut journal);
        waiting(&journal).then_some(())
    });
    journal
}

/// What `pipe` (not blocking) holds now, into `into`.
fn drain(mut pipe: &std::fs::File, into: &mut Vec<u8>) {
    let mut buf = [0; 1 << 16];
    while let Ok(n) = io::Read::read(&mut pipe, &mut buf) {
        into.extend(&buf[..n]);
    }
}

#[test]
fn a_lost_name_does_not_leave_a_server() {
    let name = format!("lost-name-{}", std::process::id());
    let lost = |args: &[&str]| {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        pbox_command().args(args).stdout(writer).output().unwrap()
    };
    let run = lost(&["create", "--name", &name, &reference("busybox")]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("Broken pipe"));
    assert!(!pbox_command().args(["stop", &name]).output().unwrap().status.success());

    let (source, journal) = recorded("lost-reply");
    let socket = tests_common::data().join(format!("run/{}.sock", source.0));
    for (action, request) in
        [("branch", &b"b\x04\0\0\0\x01\0\0\0"[..]), ("snapshot", &b"n\0\0\0\0"[..])]
    {
        // The next exec waits for the failed socket handoff. Losing CLI
        // stdout happens later, once the CLI already owns the copy.
        let before = branches_of(&journal);
        let mut client = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        client.shutdown(std::net::Shutdown::Read).unwrap();
        client.write_all(request).unwrap();
        drop(client);
        pbox(&["exec", &source, "true"]);
        assert_eq!(branches_of(&journal), before);
        let result = lost(&[action, &source]);
        let _alone = sweeps_alone();
        let servers = picobox::list(tests_common::data()).unwrap();
        for server in servers {
            if server.parent.is_some_and(|p| p.name == source.0) {
                let leaked = Stopping(server.name);
                panic!("{action} left {} running", leaked.0);
            }
        }
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Broken pipe"));
    }
    drop(source);
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(journal).unwrap();
}
