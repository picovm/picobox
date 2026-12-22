//! Environments' servers: their processes, sockets and files, and each
//! environment's own address.

use super::*;

/// A server is in a process group of its own, not its starter's: a Ctrl-C
/// or a hangup to the starter's group (a shell's job, its terminal gone)
/// doesn't reach it, and the environment serves on.
#[test]
fn a_server_is_not_in_its_starters_group() {
    use std::os::unix::process::CommandExt;
    let mut run = pbox_command();
    run.args(["create", &reference("busybox")]).process_group(0).stdout(Stdio::piped());
    let mut starter = run.spawn().unwrap();
    let group = starter.id() as i32;
    let mut name = String::new();
    io::Read::read_to_string(&mut starter.stdout.take().unwrap(), &mut name).unwrap();
    let env = Stopping(name.trim().to_owned());
    let server = record(&env)["pid"].as_i64().unwrap() as i32;
    assert_ne!(unsafe { libc::getpgid(server) }, group, "in its starter's group");
    for signal in [libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::kill(-group, signal) };
    }
    starter.wait().unwrap();
    assert_eq!(pbox(&["exec", &env, "echo", "up"]), "up\n");
}

/// Journals and checkpoints are the owner's alone (0600), whatever the
/// umask: they hold all input, passwords too.
#[test]
fn journals_and_checkpoints_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = format!("{}/private-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    std::fs::create_dir_all(&dir).unwrap();
    let journal = format!("{dir}/journal");
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &reference("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "true"]);
    let branch = Stopping::start(&["branch", name]);
    let branch: &str = &branch;
    let checkpoint = pbox(&["save", name, "kept"]).trim().to_owned();
    let mode = |file: &str| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
    let branched = branch_path(&journal, branch);
    let modes = [&journal, &branched, &checkpoint].map(|f| mode(f));
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(modes, [0o600; 3]);
}

/// An environment's servers are reached from the host only at its
/// own address (its record's), and at none with `--no-publish`. Two on one
/// port each reach only their own; a guest's connect never reaches
/// another's, not even at docker0's address. An address is free again
/// after a stop.
#[test]
fn inbound_only_at_an_environments_own_addr() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let pid = std::process::id();
    let start = |name: &str, publish: bool| {
        let id = format!("{name}-{pid}");
        let flags: &[&str] = if publish { &[] } else { &["--no-publish"] };
        let image = reference("python");
        let args = [&["create", "--name", &id][..], flags, &[&image]].concat();
        let out = pbox_command().args(args).output().unwrap();
        (id, out.status.success(), String::from_utf8(out.stderr).unwrap())
    };
    let exec =
        |id: &str, args: &[&str]| String::from_utf8(exec_within(30, id, args).stdout).unwrap();
    let fetch = |at: &str, wait: bool| {
        loop {
            match std::net::TcpStream::connect((at, port)) {
                Ok(mut conn) => {
                    let mut name = String::new();
                    io::Read::read_to_string(&mut conn, &mut name).unwrap();
                    return name;
                }
                Err(_) if wait => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(e) => return e.kind().to_string(),
            }
        }
    };
    let (none, ..) = start("inbound-none", false);
    let (a, a_ok, _) = start("inbound-a", true);
    let (b, b_ok, _) = start("inbound-b", true);
    let _envs = [&none, &a, &b].map(|id| Stopping(id.clone()));
    assert!(a_ok && b_ok);
    let [a_at, b_at] = [&a, &b].map(|id| record(id)["addr"].as_str().unwrap().to_owned());
    serve_in(&none, port, &none);
    serve_in(&b, port, &b);
    // The guest's own server answers inside; nothing of it on the host.
    let inside = exec(
        &none,
        &[
            "python3",
            "-c",
            &format!(
                "import socket; print(socket.create_connection(('127.0.0.1', {port})).recv(99).decode())"
            ),
        ],
    );
    // The host's address a guest dials (docker0's, where the host has it).
    let bridge = tests_common::host_address();
    let reach = format!(
        "import socket
for at in ('127.0.0.1', '{b_at}', '{bridge}'):
    try: print(socket.create_connection((at, {port}), timeout=5).recv(100))
    except OSError as e: print(type(e).__name__)"
    );
    let from_a = exec(&a, &["python3", "-c", &reach]);
    serve_in(&a, port, &a);
    let (at_a, at_b) = (fetch(&a_at, true), fetch(&b_at, true));
    let at_localhost = fetch("127.0.0.1", false);
    let held = |at: &str| std::net::UdpSocket::bind((at, 65535)).is_err();
    let held_live = held(&a_at);
    pbox(&["stop", &a]);
    let held_stopped = held(&a_at);
    for id in [&none, &b] {
        pbox(&["stop", id]);
    }
    assert_eq!(inside.trim(), none);
    assert_eq!(at_localhost, "connection refused");
    assert_eq!(from_a, "ConnectionRefusedError\n".repeat(3));
    assert_eq!((at_a, at_b), (a, b));
    assert_eq!((held_live, held_stopped), (true, false), "{a_at} held, then free");
}

/// A Python server in environment `env`, in the background, on `port`:
/// it sends each connection `reply` and closes it.
fn serve_in(env: &str, port: u16, reply: &str) {
    let server = format!(
        "import socket
l = socket.create_server(('', {port}))
while True:
    c, _ = l.accept(); c.sendall(b'{reply}'); c.close()"
    );
    let background = "python3 -c \"$1\" >/dev/null 2>&1 &";
    // Bounded, so a wedged guest fails the test instead of hanging it.
    let started = exec_within(30, env, &["sh", "-c", background, "sh", &server]);
    assert!(started.status.success(), "the server in {env} didn't start");
}

/// Each environment gets an address of its own
/// (127.0.81.1 and up), in its record: a server in each, on one port,
/// answers at its own.
#[test]
fn environments_get_addresses_of_their_own() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let image = reference("python");
    let envs = [(); 2].map(|_| Stopping::start(&["create", &image]));
    let addr = |name: &str| {
        let record = record(name);
        record["addr"].as_str().unwrap_or_else(|| panic!("no addr: {record}")).to_owned()
    };
    let at = envs.each_ref().map(|env| addr(env));
    assert_ne!(at[0], at[1]);
    for env in &envs {
        serve_in(env, port, env);
    }
    let answered = at.each_ref().map(|at| {
        let mut conn = tests_common::wait_for(&format!("a server at {at}:{port}"), || {
            std::net::TcpStream::connect((at.as_str(), port)).ok()
        });
        let mut name = String::new();
        io::Read::read_to_string(&mut conn, &mut name).unwrap();
        name
    });
    assert_eq!(answered, envs.each_ref().map(|env| env.to_string()));
}

/// A branch whose listener port the host can't take at the copy's address
/// still branches: the copy serves that port in the guest alone, and says
/// why on stderr and in its record.
#[test]
fn a_copy_whose_port_is_taken_serves_it_guest_only_and_says_why() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let env = Stopping::start(&["create", &reference("python")]);
    serve_in(&env, port, "guest");
    let ask = format!(
        "import socket, time
for _ in range(200):
    try: print(socket.create_connection(('127.0.0.1', {port}), timeout=10).recv(9).decode()); break
    except ConnectionRefusedError: time.sleep(0.05)"
    );
    assert_eq!(pbox(&["exec", &env, "python3", "-c", &ask]), "guest\n");
    // The port at every address a copy may be given (127.0.81.1 up to
    // 127.1.0.0, where its pid picks the first it tries), held by another
    // environment or not: one held now may be let go before the branch,
    // and the copy take it. A listener an address, so fds past 1024.
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    limit.rlim_cur = limit.rlim_max;
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    let first = u32::from(std::net::Ipv4Addr::new(127, 0, 81, 1));
    let past = u32::from(std::net::Ipv4Addr::new(127, 1, 0, 0));
    let taken: Vec<_> = (first..past)
        .filter_map(|n| std::net::TcpListener::bind((std::net::Ipv4Addr::from(n), port)).ok())
        .collect();
    let full = std::fs::File::options().write(true).open("/dev/full").unwrap();
    let result = pbox_command().args(["branch", &env]).stderr(full).output().unwrap();
    let named = Stopping(String::from_utf8(result.stdout).unwrap().trim().to_owned());
    assert!(result.status.success() && !named.is_empty());
    drop(named);
    let out = pbox_command().args(["branch", &env]).output().unwrap();
    let copy = Stopping(String::from_utf8(out.stdout).unwrap().trim().to_owned());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let copied = (!copy.is_empty()).then(|| record(&copy));
    let answered = pbox(&["exec", &copy, "python3", "-c", &ask]);
    drop(taken);
    assert!(out.status.success(), "{stderr}");
    let why = format!("port {port} isn't reachable in the copy: ");
    assert!(stderr.starts_with(&why), "{stderr}");
    let record = copied.expect("the copy's record");
    let unreachable = record["unreachable"][0].as_str().unwrap_or_default();
    assert!(unreachable.starts_with(&why), "{record}");
    assert_eq!(answered, "guest\n");
}

/// A foreground service is reachable at localhost until it exits.
#[test]
fn foreground_listener() {
    use std::io::{BufRead, BufReader, Read};
    use std::net::{TcpListener, TcpStream};
    let addr = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let script = "import socket,sys
s = socket.socket()
s.bind(('0.0.0.0', int(sys.argv[1])))
s.listen()
print('ready', flush=True)
s.accept()[0].sendall(b'hello')";
    let mut child = pbox_command()
        .args(["run", &reference("python"), "python3", "-c", script, &addr.port().to_string()])
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    let mut reply = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut reply).unwrap();
    assert_eq!(reply, "ready\n");
    let mut stream = TcpStream::connect(addr).unwrap();
    reply.clear();
    stream.read_to_string(&mut reply).unwrap();
    assert_eq!(reply, "hello");
    assert!(child.wait_with_output().unwrap().status.success());
}

#[test]
fn branches_inherit_publish_policy() {
    for publish in [false, true] {
        let dir =
            format!("{}/publish-{publish}-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
        std::fs::create_dir_all(&dir).unwrap();
        let journal = format!("{dir}/journal");
        let flags: &[&str] = if publish { &[] } else { &["--no-publish"] };
        let env = Stopping::run(&[flags, &["--journal", &journal, &reference("busybox")]].concat());
        let copy = Stopping::start(&["branch", &journal, "--at", "0"]);
        assert_eq!(record(&copy)["addr"].is_string(), publish);
        drop(copy);
        let snapshot = Stopping::start(&["snapshot", &env]);
        let file = pbox(&["save", &snapshot, "saved"]);
        let loaded = Stopping::start(&["load", file.trim()]);
        for source in [&*snapshot, file.trim(), &*loaded] {
            let copy = Stopping::start(&["branch", source]);
            assert_eq!(record(&copy)["addr"].is_string(), publish, "{source}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
