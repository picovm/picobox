//! Branching a VM (`Vm::save_cpu`, then `VmState::resume` in a forked
//! child): a copy in a new process, its guest memory the host's
//! copy-on-write copy.
//! Its own binary, and its tests one at a time (`FORKING`), so that no
//! other test's threads are running when the process forks.

use picobox_host::{Exit, Ran, Vm};
use picobox_tests::{
    Captured, Content, PINNED_CPUID, boot, config, guest, image, image_of, reference,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Held by each test: a fork copies only its own thread.
static FORKING: Mutex<()> = Mutex::new(());

/// One test at a time, even after another failed.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    FORKING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `vm` saved and branched: the copy, a forked process, resumes it (a KVM
/// VM of its own), runs it with `input` added to `host`'s until it stops,
/// sends what it wrote to the socket returned, and exits with the guest's
/// exit code (255 if it didn't exit); the original gets back `vm`, the
/// copy's pid, and that socket.
fn branch(
    mut vm: Vm,
    host: &mut picobox_host::Live<Captured>,
    input: &str,
) -> (Vm, libc::pid_t, UnixStream) {
    let (from_copy, mut to_original) = UnixStream::pair().unwrap();
    let state = vm.save_cpu().unwrap();
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let mut vm = vm.into_state(state).resume().unwrap();
        host.net = picobox_host::Net::default(); // the original's sockets are not the copy's
        host.source.input.push_back(Some(input.as_bytes().to_vec()));
        let code = match picobox_host::run(&mut vm, host) {
            Ok(Ran::Exited(Exit::Code(code))) => code.into(),
            _ => 255,
        };
        let _ = to_original.write_all(&host.source.output);
        unsafe { libc::_exit(code) }; // not back into the test harness, nor a panic
    }
    (vm, pid, from_copy)
}

/// A shell writes a line to a file, and 200 MiB (on the disk, past the
/// image), and the VM branches while it waits for the next line: each copy
/// then appends its own to that file and to one from the image (written
/// in place), writes 300 MiB more (on its own disk), and sees only its
/// own, so guest memory, the disk, and the vCPU went over, and the copies
/// are apart.
#[test]
fn branches_are_apart() {
    let _one = one_at_a_time();
    let busybox = image(&reference("busybox"));
    let script = "read a; echo $a > /tmp/f; dd if=/dev/zero of=/tmp/big bs=1M count=200; \
        read b; echo $b >> /tmp/f; echo $b >> /etc/passwd; \
        dd if=/dev/zero of=/tmp/more bs=1M count=300; cat /tmp/f; tail -1 /etc/passwd; \
        wc -c < /tmp/big";
    let cmd = ["sh", "-c", script];
    let mut vm = boot(busybox, &cmd, &["PATH=/bin"], "/");
    let mut host = Captured::lines(&["before\n"]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);

    host.source.output.clear();
    let start = Instant::now();
    let (mut vm, _, mut from_copy) = branch(vm, &mut host, "child\n");
    let branched = start.elapsed();
    host.source.input.push_back(Some(b"parent\n".to_vec()));
    let exit = picobox_host::run(&mut vm, &mut host).unwrap();
    let mut theirs = Vec::new();
    from_copy.read_to_end(&mut theirs).unwrap();
    println!("branch: {branched:?}");
    assert_eq!(exit, Ran::Exited(Exit::Code(0)));
    let out = |b: &str| format!("before\n{b}\n{b}\n209715200\n");
    assert_eq!(String::from_utf8_lossy(&host.source.output), out("parent"));
    assert_eq!(String::from_utf8_lossy(&theirs), out("child"));
}

/// A copy's host connections stay the original's: in the copy the
/// guest's socket is reset (ECONNRESET, 104), and the original goes on
/// with it. A datagram socket has no connection to lose: in the copy, a
/// resolver's retry gets an answer (its first send went nowhere); a
/// connect still going on fails in the copy, reset; and an EPOLLET reader
/// that left bytes unread hears of the reset at once, and once, in the
/// copy, where the original's next wait has nothing new.
#[test]
fn branch_resets_connections() {
    let _one = one_at_a_time();
    let host = picobox_tests::host_address();
    let echo = TcpListener::bind((host, 0)).unwrap();
    let udp = std::net::UdpSocket::bind((host, 0)).unwrap();
    // A listener whose backlog a held connection fills: a connect to it
    // goes on for good (the host drops its SYNs).
    let full = std::net::TcpListener::bind((host, 0)).unwrap();
    assert_eq!(unsafe { libc::listen(std::os::fd::AsRawFd::as_raw_fd(&full), 0) }, 0);
    let _held = std::net::TcpStream::connect(full.local_addr().unwrap()).unwrap();
    let talker = TcpListener::bind((host, 0)).unwrap();
    let talker_port = talker.local_addr().unwrap().port();
    let talking = std::thread::spawn(move || {
        let (mut conn, _) = talker.accept().unwrap();
        conn.write_all(b"yz").unwrap();
        conn
    });
    let script = format!(
        "import select, socket
s = socket.create_connection(('{host}', {}))
u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.settimeout(1)
to = ('{host}', {})
u.sendto(b'a', to); u.recv(10)
c = socket.socket(); c.setblocking(False); c.connect_ex(('{host}', {}))
e = socket.create_connection(('{host}', {}))
ep = select.epoll(); ep.register(e, select.EPOLLIN | select.EPOLLET)
ep.poll(5); e.recv(1)
input()
print(ep.poll(0.1) == [(e.fileno(), select.EPOLLIN)], ep.poll(0))
print(select.select([], [c], [], 1)[1] == [c], c.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR))
try: s.sendall(b'x'); print(s.recv(10))
except OSError as e: print(e.errno)
for _ in range(3):
    u.sendto(b'b', to)
    try: print(u.recv(10)); break
    except TimeoutError: pass",
        echo.local_addr().unwrap().port(),
        udp.local_addr().unwrap().port(),
        full.local_addr().unwrap().port(),
        talker_port
    );
    // Echoes datagrams, the copy's too, for as long as the test runs.
    std::thread::spawn(move || {
        let mut buf = [0; 16];
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            udp.send_to(&buf[..n], from).unwrap();
        }
    });
    let python = reference("python");
    let cmd = ["python3", "-c", &script].map(String::from).to_vec();
    let run = config(&python).run(cmd);
    let mut vm = picobox_host::boot(image(&python), &run, true).unwrap();
    let mut host = Captured::lines(&[]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    let (mut conn, _) = echo.accept().unwrap();

    let (mut vm, pid, mut from_copy) = branch(vm, &mut host, "go\n");
    host.source.input.push_back(Some(b"go\n".to_vec()));
    // A copy still on the original's connection would wait for its echo.
    from_copy.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let mut theirs = Vec::new();
    if let Err(e) = from_copy.read_to_end(&mut theirs) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
        panic!("the copy didn't answer: {e}");
    }
    assert_eq!(String::from_utf8_lossy(&theirs), "True []\nTrue 104\n104\nb'b'\n");
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "the copy: {status:#x}");
    let echoing = std::thread::spawn(move || {
        let mut buf = [0; 1];
        conn.read_exact(&mut buf).unwrap();
        conn.write_all(&buf).unwrap();
    });
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Exited(Exit::Code(0)));
    echoing.join().unwrap();
    drop(talking.join().unwrap());
    assert_eq!(String::from_utf8_lossy(&host.source.output), "False []\nFalse 0\nb'x'\nb'b'\n");
}

/// A copy's vCPU is a new one, given the pinned CPUID too: the cpuid
/// program, branched at its read of stdin, prints the same table in the copy.
#[test]
fn branch_keeps_the_pinned_cpuid() {
    let _one = one_at_a_time();
    let program = std::fs::read(guest("cpuid")).unwrap();
    let image = image_of("cpuid-branch", &[("prog", Content::File(&program, 0o755))]);
    let mut vm = boot(&image, &["/prog"], &[], "/");
    let mut host = Captured::lines(&[]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);

    let (_, _, mut from_copy) = branch(vm, &mut host, "");
    let mut theirs = Vec::new();
    from_copy.read_to_end(&mut theirs).unwrap();
    assert_eq!(String::from_utf8_lossy(&theirs), PINNED_CPUID);
}
