//! Forking a VM (`Vm::save`, then `Snapshot::resume` in the child): a
//! copy in a new process, its guest memory the host's copy-on-write copy.
//! Its own binary, and its tests one at a time (`FORKING`), so that no
//! other test's threads are running when the process forks.

use host::{Exit, Run};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use worldline_tests::{
    Captured, Content, PINNED_CPUID, boot, config, guest, image, image_of, reference,
};

/// Held by each test: a fork copies only its own thread.
static FORKING: Mutex<()> = Mutex::new(());

/// One test at a time, even after another failed.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    FORKING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A shell writes a line to a file, and 200 MiB (on the disk, past the
/// image), and the VM forks while it waits for the next line: each copy
/// then appends its own to that file and to one from the image (written
/// in place), writes 300 MiB more (on its own disk), and sees only its
/// own, so guest memory, the disk, and the vCPU went over, and the copies
/// are apart.
#[test]
fn fork() {
    let _one = one_at_a_time();
    let busybox = image(&reference("busybox"));
    let script = "read a; echo $a > /tmp/f; dd if=/dev/zero of=/tmp/big bs=1M count=200; \
        read b; echo $b >> /tmp/f; echo $b >> /etc/passwd; \
        dd if=/dev/zero of=/tmp/more bs=1M count=300; cat /tmp/f; tail -1 /etc/passwd; \
        wc -c < /tmp/big";
    let cmd = ["sh", "-c", script];
    let mut vm = boot(busybox, &cmd, &["PATH=/bin"], "/", true);
    let mut host = Captured::lines(&["before\n"]);
    assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);

    let (mut from_child, mut to_parent) = UnixStream::pair().unwrap();
    let start = Instant::now();
    let state = vm.save().unwrap();
    let child = unsafe { libc::fork() } == 0;
    if child {
        vm = vm.snapshot(state).resume().unwrap(); // a KVM VM of its own
    }
    let forked = start.elapsed();
    let branch = if child { "child" } else { "parent" };
    host.input.push_back(Some(format!("{branch}\n").into_bytes()));
    host.output.clear();
    let exit = vm.run(&mut host).unwrap();
    if child {
        let _ = to_parent.write_all(&host.output);
        unsafe { libc::_exit(0) }; // not back into the test harness
    }
    drop(to_parent);
    let mut theirs = Vec::new();
    from_child.read_to_end(&mut theirs).unwrap();
    println!("fork: {forked:?}");
    assert_eq!(exit, Exit::Code(0));
    let out = |b: &str| format!("before\n{b}\n{b}\n209715200\n");
    assert_eq!(String::from_utf8_lossy(&host.output), out("parent"));
    assert_eq!(String::from_utf8_lossy(&theirs), out("child"));
}

/// A copy's host connections stay the original's: in the copy the
/// guest's socket is reset (ECONNRESET, 104), and the original goes on
/// with it.
#[test]
fn fork_resets_connections() {
    let _one = one_at_a_time();
    let echo = TcpListener::bind("127.0.0.1:0").unwrap();
    let script = format!(
        "import socket
s = socket.create_connection(('127.0.0.1', {}))
input()
try: s.sendall(b'x'); print(s.recv(10))
except OSError as e: print(e.errno)",
        echo.local_addr().unwrap().port()
    );
    let python = reference("python");
    let cmd = ["python3", "-c", &script].map(String::from).to_vec();
    let run = Run { stdin: true, ..config(&python).run(cmd) };
    let mut vm = host::boot(image(&python), &run, true).unwrap();
    let mut host = Captured::lines(&[]);
    assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);
    let (mut conn, _) = echo.accept().unwrap();

    let (mut from_child, mut to_parent) = UnixStream::pair().unwrap();
    let state = vm.save().unwrap();
    let pid = unsafe { libc::fork() };
    host.input.push_back(Some(b"go\n".to_vec()));
    if pid == 0 {
        let mut vm = vm.snapshot(state).resume().unwrap();
        assert_eq!(vm.run(&mut host).unwrap(), Exit::Code(0));
        let _ = to_parent.write_all(&host.output);
        unsafe { libc::_exit(0) };
    }
    drop(to_parent);
    // A copy still on the original's connection would wait for its echo.
    from_child.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let mut theirs = Vec::new();
    if let Err(e) = from_child.read_to_end(&mut theirs) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
        panic!("the copy didn't answer: {e}");
    }
    assert_eq!(String::from_utf8_lossy(&theirs), "104\n");
    let echoing = std::thread::spawn(move || {
        let mut buf = [0; 1];
        conn.read_exact(&mut buf).unwrap();
        conn.write_all(&buf).unwrap();
    });
    assert_eq!(vm.run(&mut host).unwrap(), Exit::Code(0));
    echoing.join().unwrap();
    assert_eq!(String::from_utf8_lossy(&host.output), "b'x'\n");
}

/// A copy's vCPU is a new one, given the pinned CPUID too: the cpuid
/// program, forked at its read of stdin, prints the same table in the copy.
#[test]
fn fork_keeps_the_pinned_cpuid() {
    let _one = one_at_a_time();
    let program = std::fs::read(guest("cpuid")).unwrap();
    let image = image_of("cpuid-fork", &[("prog", Content::File(&program, 0o755))]);
    let mut vm = boot(&image, &["/prog"], &[], "/", true);
    let mut host = Captured::lines(&[]);
    assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);

    let (mut from_child, mut to_parent) = UnixStream::pair().unwrap();
    let state = vm.save().unwrap();
    if unsafe { libc::fork() } == 0 {
        let mut vm = vm.snapshot(state).resume().unwrap();
        let _ = vm.run(&mut host);
        let _ = to_parent.write_all(&host.output);
        unsafe { libc::_exit(0) };
    }
    drop(to_parent);
    let mut theirs = Vec::new();
    from_child.read_to_end(&mut theirs).unwrap();
    assert_eq!(String::from_utf8_lossy(&theirs), PINNED_CPUID);
}
