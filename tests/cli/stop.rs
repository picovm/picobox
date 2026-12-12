//! Stopping a run or an environment, and going on after a stop; a
//! journal recorded to a FIFO.

use super::*;

/// A step that never ends (a harness gave up on it) doesn't take the
/// environment hostage: `pbox stop` still ends it.
#[test]
fn stop_a_busy_environment() {
    let name = format!("busy-{}", std::process::id());
    let id = Stopping::start(&["run", "-d", "--name", &name, &reference("busybox")]);
    let endless = pbox_command()
        .args(["exec", &id, "sh", "-c", "cat /dev/zero > /dev/null"])
        .spawn()
        .map(Owned::new)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(endless); // killed, as by the harness's timeout
    // A stop that hangs ends in test.sh's timeout.
    let pattern = format!("--name {name} ");
    let found = Command::new("pgrep").args(["-f", "--", &pattern]).output().unwrap();
    let pid: i32 = String::from_utf8_lossy(&found.stdout).trim().parse().expect("its VM's pid");
    // SAFETY: pidfd_open takes no pointers.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    assert!(pidfd >= 0, "pidfd_open: {}", io::Error::last_os_error());
    pbox_command().args(["stop", &id]).status().unwrap();
    // At stop's answer the socket is gone; the process exits after, in
    // KVM's teardown (environments.md), given five seconds on a loaded host.
    let socket = picobox_host::store::data_dir().join(format!("run/{}.sock", id.0));
    assert!(!socket.exists(), "{} is left", socket.display());
    let mut exited = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, ours.
    let ready = unsafe { libc::poll(&mut exited, 1, 5000) };
    // SAFETY: our fd, not used after.
    unsafe { libc::close(pidfd) };
    assert_eq!(ready, 1, "its VM is left running");
}

/// A stop ends the environment at once, as `docker kill` does: an
/// entrypoint that ignores SIGTERM and spins on syscalls doesn't hold it.
#[test]
fn a_stop_waits_for_no_entrypoint() {
    let script = "trap '' TERM; while :; do echo > /dev/null; done";
    let name = Stopping::run(&[&reference("busybox"), "sh", "-c", script]);
    std::thread::sleep(std::time::Duration::from_millis(300)); // the trap set
    let mut stop = pbox_command().args(["stop", &name]).spawn().map(Owned::new).unwrap();
    let start = std::time::Instant::now();
    let stopped = loop {
        if let Some(status) = stop.try_wait().unwrap() {
            break status;
        }
        if start.elapsed().as_secs() >= 5 {
            pbox(&["rm", "-f", &name]);
            panic!("the stop waits on the entrypoint");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(stopped.success(), "pbox stop: {stopped}");
    let socket = picobox_host::store::data_dir().join(format!("run/{}.sock", name.0));
    assert!(!socket.exists(), "{} is left", socket.display());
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
    let pattern = format!("--name {name} ");
    let found = Command::new("pgrep").args(["-f", "--", &pattern]).output().unwrap();
    let pid: u32 = String::from_utf8_lossy(&found.stdout).trim().parse().unwrap();
    let exec =
        pbox_command().args(["exec", &id, "sh", "-c", LOOP.0]).stdout(Stdio::piped()).spawn();
    let exec = exec.map(Owned::new).unwrap();
    stop_and_go(pid);
    let out = exec.wait_with_output().unwrap();
    pbox(&["stop", &id]);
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
    let name = Stopping::start(&["run", "-d", "--journal", &fifo, &reference("busybox")]);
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

/// A killed stop still fails as cut short when another `pbox ls` or start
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
    let holds_a_pidfd = || {
        let fds = std::fs::read_dir(&fds).into_iter().flatten().flatten();
        let mut links = fds.filter_map(|fd| std::fs::read_link(fd.path()).ok());
        links.any(|link| link == std::path::Path::new("anon_inode:[pidfd]"))
    };
    while !holds_a_pidfd() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let socket = picobox_host::store::data_dir().join(format!("run/{}.sock", &*name));
    std::fs::remove_file(socket.with_extension("json")).unwrap();
    std::fs::remove_file(&socket).unwrap();
    let stop = stop.wait_with_output().unwrap();
    let why = String::from_utf8_lossy(&stop.stderr);
    assert!(!stop.status.success() && why.contains("cut short"), "{}: {why}", stop.status);
    std::fs::remove_file(&fifo).unwrap();
}

/// A stop answers once the journal is whole, before the VM's slow
/// teardown (closing a KVM VM waits for RCU): when it returns, the server
/// still maps the VM's RAM (over 1 GiB), which the teardown unmaps last.
/// The name is free at once.
#[test]
fn stop_answers_before_the_teardown() {
    use std::os::fd::AsRawFd;
    let name = format!("teardown-{}", std::process::id());
    let env = start(&["--name", &name, &reference("busybox")]);
    let _env = Stopping(name.clone());
    // The server, as `Env::stop` finds it; the connection, empty, it ignores.
    let s = std::os::unix::net::UnixStream::connect(&env.socket).unwrap();
    let mut server: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let opt = (&raw mut server).cast();
    let fd = s.as_raw_fd();
    let got = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, opt, &mut len) };
    assert_eq!(got, 0, "{}", std::io::Error::last_os_error());
    drop(s);
    env.stop().unwrap();
    // Gone (its process exited too), it reads as empty.
    let maps = std::fs::read_to_string(format!("/proc/{}/maps", server.pid)).unwrap_or_default();
    let size = |line: &str| {
        let range = line.split_whitespace().next().unwrap();
        let (from, to) = range.split_once('-').unwrap();
        u64::from_str_radix(to, 16).unwrap() - u64::from_str_radix(from, 16).unwrap()
    };
    let ram = maps.lines().any(|line| size(line) >= 1 << 30);
    assert!(ram, "the VM was gone when the stop returned:\n{maps}");
    start(&["--name", &name, &reference("busybox")]).stop().unwrap();
}

/// A name holding '/' is refused before anything is made: its socket and
/// record would be outside run/ (`../x`), or nowhere one can make (`/x`).
#[test]
fn a_name_with_a_slash_is_refused() {
    let data = picobox_host::store::data_dir();
    let outside = format!("../slashed-{}", std::process::id());
    for name in [&*outside, "/slashed"] {
        let run =
            pbox_command().args(["run", "-d", "--name", name, &reference("busybox")]).output();
        let run = run.unwrap();
        let why = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success() && why.contains("'/'"), "{name}: {why}");
    }
    let made = data.join(format!("slashed-{}.json", std::process::id()));
    assert!(!made.exists(), "a record outside run/: {}", made.display());
}

/// A busybox environment journaling to the FIFO `fifo`, at its first wait
/// for a command, and the journal so far. We hold both ends, not blocking,
/// so pbox's open finds a reader.
fn recording_to_a_fifo(fifo: &str) -> (Stopping, std::fs::File, Vec<u8>) {
    use std::os::unix::fs::OpenOptionsExt;
    mkfifo(fifo);
    let mut ends = std::fs::File::options();
    let pipe = ends.read(true).write(true).custom_flags(libc::O_NONBLOCK).open(fifo).unwrap();
    let name = Stopping::start(&["run", "-d", "--journal", fifo, &reference("busybox")]);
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

/// The journal `read` gives once it reaches the environment's first wait
/// for a command: init has found CONTROL empty (-EAGAIN) twice, before its
/// first wait and after the entrypoint's exit. A count of events, not a
/// pause in the writing, which a preempted VMM thread can fake.
fn until_waiting(mut read: impl FnMut(&mut Vec<u8>)) -> Vec<u8> {
    let mut journal = Vec::new();
    let none_yet = -libc::EAGAIN as i64;
    let reads_before_the_wait = 2;
    let waiting = |journal: &[u8]| {
        picobox_host::journal::parse(journal).is_ok_and(|(_, events)| {
            let responses = events_of(events);
            let empty_reads = responses.iter().filter(|(result, _)| *result == none_yet).count();
            empty_reads >= reads_before_the_wait
        })
    };
    while !waiting(&journal) {
        std::thread::sleep(std::time::Duration::from_millis(10));
        read(&mut journal);
    }
    journal
}

/// What `pipe` (not blocking) holds now, into `into`.
fn drain(mut pipe: &std::fs::File, into: &mut Vec<u8>) {
    let mut buf = [0; 1 << 16];
    while let Ok(n) = io::Read::read(&mut pipe, &mut buf) {
        into.extend(&buf[..n]);
    }
}
