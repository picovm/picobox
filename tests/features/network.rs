//! The network through real servers: the internet's (example.com, DNS,
//! PyPI) and one on the host, its answers journaled and replayed.

use host::Exit;
use host::journal::{self, Header, Record, Replay};
use kernook_tests::{Captured, Outcome, image, reference, vm};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::thread;
use std::time::Duration;

/// The network brings the host's time into a run (each answer carries it,
/// and the wall clock moves to it), and with it which socket is ready
/// first: two runs of a program that uses it can differ, as Chromium's
/// dump-dom did (it asks Google's servers, and its threads read /proc in
/// another order when the DNS answers came in another). What repeats is a
/// run and its replay, which `vm` compares.
#[test]
fn replay_repeats_the_network() {
    let lookup = "import socket, time
socket.getaddrinfo('example.com', 80)
print(time.time_ns())";
    vm(image(&reference("python")), &["python3", "-c", lookup]);
}

/// The network: fetching from a server on the host with busybox's wget
/// and Python's urllib (the server answers late, so the guest waits for
/// its socket; the guest reaches wherever the host does); DNS
/// lookups with musl and glibc (over the internet, through the resolvers
/// the kernel names), and `pip install`
/// from PyPI over HTTPS. Each run is
/// recorded, and replays the same offline, once the server is gone.
#[test]
fn network() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let urllib = format!(
        "import urllib.request; print(urllib.request.urlopen('{url}').read().decode(), end='')"
    );
    // A thread blocked on a connection that never answers (no timeout)
    // doesn't stop another that spins on sched_yield.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let spin = format!(
        "import os, socket, threading
s = socket.create_connection(('127.0.0.1', {}))
threading.Thread(target=s.recv, args=(1,), daemon=True).start()
for _ in range(1000): os.sched_yield()
print('spun')",
        silent.local_addr().unwrap().port()
    );
    // With a timeout, Python polls with one: the socket is ready long
    // before it, and the program must see that, not the timeout.
    // The clock: the image's creation at first, then, once the network
    // answers, the host's time (recorded, so the replay says the same).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let clock = format!(
        "import time, urllib.request
before = time.time()
urllib.request.urlopen('{url}').read()
print(before < {} <= time.time())",
        now.unwrap().as_secs()
    );
    // A connection the host never accepts (a listener whose backlog of 0
    // a connection fills drops the next SYN, as a firewall would): the
    // program's own connect timeout ends it, as requests' timeout tests
    // expect, not the host's two minutes of retries.
    let full = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    let any = libc::sockaddr_in {
        sin_family: libc::AF_INET as u16,
        sin_port: 0,
        sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes([127, 0, 0, 1]) },
        sin_zero: [0; 8],
    };
    let len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    assert_eq!(unsafe { libc::bind(full, (&raw const any).cast(), len) }, 0);
    assert_eq!(unsafe { libc::listen(full, 0) }, 0);
    let full = unsafe { TcpListener::from_raw_fd(full) };
    let _held = std::net::TcpStream::connect(full.local_addr().unwrap()).unwrap();
    let connect_timeout = format!(
        "import socket, select, errno
P = {}
s = socket.socket(); s.setblocking(False)
print(errno.errorcode[s.connect_ex(('127.0.0.1', P))])
try: s.getpeername()
except OSError as e: print(errno.errorcode[e.errno])
print(select.select([], [s], [], 0.5)[1] == [])
try: socket.create_connection(('127.0.0.1', P), timeout=0.5)
except OSError as e: print(e)",
        full.local_addr().unwrap().port()
    );
    let urllib_timeout = urllib.replace(&format!("('{url}')"), &format!("('{url}', timeout=5)"));
    // Both families: glibc sorts them, through a connected socket's name.
    let getaddrinfo = "import socket; print(sorted({a[4][0] for a in \
                       socket.getaddrinfo('one.one.one.one', 80)}))";
    let nslookup = "nslookup -type=a one.one.one.one | grep '^Address: 1\\.' | sort";
    let pip = "pip install -q --no-cache-dir --disable-pip-version-check \
               --root-user-action=ignore six==1.17.0 && \
               python3 -c 'import six; print(six.__version__)'";
    // A writev more than a socket takes at once: its short write must
    // stop it (the program writes the rest), not skip to the next buffer.
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    let writev = format!(
        "import os, socket
s = socket.create_connection(('127.0.0.1', {}))
bufs = [memoryview(b'a' * 100000), memoryview(b'b' * 100000)]
while bufs:
    n = os.writev(s.fileno(), bufs)
    while n:
        k = min(n, len(bufs[0])); bufs[0] = bufs[0][k:]; n -= k
        if not len(bufs[0]): bufs.pop(0)
s.shutdown(socket.SHUT_WR)
print(b''.join(iter(lambda: s.recv(100), b'')).decode())",
        sink.local_addr().unwrap().port()
    );
    let sinking = thread::spawn(move || {
        let (mut conn, _) = sink.accept().unwrap();
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        let want = [vec![b'a'; 100000], vec![b'b'; 100000]].concat();
        write!(conn, "{} {}", got.len(), got == want).unwrap();
    });
    // A receive takes all that is there, beyond what crosses the VMM at
    // once: tokio takes a short read as the socket drained, and waits for
    // an edge that never comes (uv's downloads timed out). The select on a
    // connection that stays silent lets real time pass, for the bytes to
    // come.
    let blast = TcpListener::bind("127.0.0.1:0").unwrap();
    let big_recv = format!(
        "import select, socket
s = socket.create_connection(('127.0.0.1', {}))
quiet = socket.create_connection(('127.0.0.1', {}))
select.select([quiet], [], [], 0.5)
print(len(s.recv(1 << 20)) > 65536)",
        blast.local_addr().unwrap().port(),
        silent.local_addr().unwrap().port()
    );
    let blasting = thread::spawn(move || {
        let (mut conn, _) = blast.accept().unwrap();
        let _ = conn.write_all(&vec![b'c'; 1 << 20]);
    });
    // Read dry, a socket's next bytes are a new edge for EPOLLET, even when
    // they come before the next epoll_wait (here during a loop that makes
    // no syscall): Linux reports them, and tokio waits for that.
    let echo = TcpListener::bind("127.0.0.1:0").unwrap();
    let edge = format!(
        "import select, socket
s = socket.create_connection(('127.0.0.1', {}))
s.setblocking(False)
ep = select.epoll()
ep.register(s, select.EPOLLIN | select.EPOLLET)
s.send(b'a')
print(ep.poll(5) == [(s.fileno(), select.EPOLLIN)], s.recv(10))
try: s.recv(10)
except BlockingIOError: pass
s.send(b'b')
sum(range(3000000))
print(ep.poll(5) == [(s.fileno(), select.EPOLLIN)], s.recv(10))",
        echo.local_addr().unwrap().port()
    );
    let echoing = thread::spawn(move || {
        let (mut conn, _) = echo.accept().unwrap();
        let mut buf = [0; 16];
        while let Ok(n @ 1..) = conn.read(&mut buf) {
            conn.write_all(&buf[..n]).unwrap();
        }
    });
    // A peek leaves the bytes for the next receive: wget reads a
    // response's head so, and lost the status line when it was taken.
    let hello = TcpListener::bind("127.0.0.1:0").unwrap();
    let peek = format!(
        "import socket
s = socket.create_connection(('127.0.0.1', {}))
print(s.recv(5, socket.MSG_PEEK), s.recv(5))",
        hello.local_addr().unwrap().port()
    );
    let greeting = thread::spawn(move || {
        let (mut conn, _) = hello.accept().unwrap();
        conn.write_all(b"hello").unwrap();
    });
    let runs = [
        ("busybox", vec!["wget", "-qO-", &url], "hello\n"),
        ("python", vec!["python3", "-c", &edge], "True b'a'\nTrue b'b'\n"),
        ("python", vec!["python3", "-c", &peek], "b'hello' b'hello'\n"),
        ("python", vec!["python3", "-c", &big_recv], "True\n"),
        ("python", vec!["python3", "-c", &writev], "200000 true\n"),
        ("python", vec!["python3", "-c", &urllib], "hello\n"),
        ("python", vec!["python3", "-c", &clock], "True\n"),
        ("python", vec!["python3", "-c", &urllib_timeout], "hello\n"),
        ("python", vec!["python3", "-c", &spin], "spun\n"),
        (
            "python",
            vec!["python3", "-c", &connect_timeout],
            "EINPROGRESS\nENOTCONN\nTrue\ntimed out\n",
        ),
        (
            "python",
            vec!["python3", "-c", getaddrinfo],
            "['1.0.0.1', '1.1.1.1', '2606:4700:4700::1001', '2606:4700:4700::1111']\n",
        ),
        ("busybox", vec!["sh", "-c", nslookup], "Address: 1.0.0.1\nAddress: 1.1.1.1\n"),
        ("python", vec!["sh", "-c", pip], "1.17.0\n"),
    ];
    let serving = thread::spawn(move || {
        for _ in 0..4 {
            let (mut conn, _) = server.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let n = conn.read(&mut buf).unwrap();
                request.extend(&buf[..n]);
            }
            thread::sleep(Duration::from_millis(50));
            conn.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 6\r\n\r\nhello\n").unwrap();
        }
    });
    // In parallel: each run waits on the network.
    let journals: Vec<(Vec<u8>, Outcome)> = thread::scope(|s| {
        let runs: Vec<_> = (runs.into_iter())
            .map(|(name, cmd, output)| {
                s.spawn(move || {
                    let want = Outcome { output: output.into(), exit: Exit::Code(0) };
                    let reference = reference(name);
                    image(&reference); // pulled first
                    let config = kernook_tests::config(&reference);
                    let run = config.run(cmd.iter().map(|s| s.to_string()).collect());
                    let header = Header { image: reference, run };
                    let mut journal = Vec::new();
                    let captured = Captured::default();
                    let record = Record::new(captured, &mut journal, &header).unwrap();
                    assert_eq!(run_net(&header, record, Record::finish), want);
                    (journal, want)
                })
            })
            .collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    serving.join().unwrap(); // the servers are gone
    sinking.join().unwrap();
    blasting.join().unwrap();
    echoing.join().unwrap();
    greeting.join().unwrap();
    thread::scope(|s| {
        for (journal, want) in &journals {
            s.spawn(move || {
                let (header, records) = journal::parse(journal).unwrap();
                let replay = Replay::new(Captured::default(), records);
                assert_eq!(&run_net(&header, replay, Replay::finish), want);
            });
        }
    });
}

/// Run `header`'s command, with the network, served by `host`, a journal
/// wrapping a `Captured`; `finish` unwraps it.
fn run_net<H: host::Host>(
    header: &Header,
    mut host: H,
    finish: impl FnOnce(H, &Exit) -> std::io::Result<Captured>,
) -> Outcome {
    let mut vm = host::boot(image(&header.image), &header.run, true).unwrap();
    let exit = vm.run(&mut host).unwrap();
    let captured = finish(host, &exit).unwrap();
    let log = String::from_utf8_lossy(&captured.log);
    print!("$ {}\n{log}", header.run.cmd.join(" "));
    Outcome { output: String::from_utf8_lossy(&captured.output).into(), exit }
}
