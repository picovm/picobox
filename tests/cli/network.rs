//! Environments' servers: their processes, sockets and files, and each
//! environment's own address.

use super::*;

/// A server is in a process group of its own, not its starter's: a Ctrl-C
/// or a hangup to the starter's group (a shell's job, its terminal gone)
/// doesn't reach it, and the environment serves on.
#[test]
fn a_server_is_not_in_its_starters_group() {
    use std::os::unix::process::CommandExt;
    // Forked: `--end-with`'s server is its starter's process.
    let mut run = pbox_command();
    run.args(["run", "-d", &reference("busybox")]).process_group(0).stdout(Stdio::piped());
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

/// A killed server can't remove its socket or record: `pbox ps` doesn't
/// list it and removes them, leaving nothing in run/.
#[test]
fn a_killed_servers_socket_is_removed() {
    let _alone = sweeps_alone();
    let name = format!("killed-{}", std::process::id());
    let ours = ["run", "-d", "--name", &name];
    let _env = Stopping::start(&[&ours[..], &[&reference("busybox")]].concat());
    // The server: the one process with this command line.
    let mut servers = std::fs::read_dir("/proc").unwrap().flatten().filter(|proc| {
        let cmdline = std::fs::read(proc.path().join("cmdline")).unwrap_or_default();
        let argv: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        argv.windows(ours.len()).any(|w| w.iter().zip(ours).all(|(a, b)| *a == b.as_bytes()))
    });
    let pid = servers.next().expect("its server").file_name().into_string().unwrap();
    assert!(servers.next().is_none(), "one server");
    Command::new("kill").args(["-KILL", &pid]).status().unwrap();
    // Gone, or a zombie: its files closed.
    let stat = || std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    while stat().rsplit_once(") ").is_some_and(|(_, rest)| !rest.starts_with('Z')) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let run = picobox_tests::data().join("run");
    let socket = run.join(format!("{name}.sock"));
    assert!(socket.exists(), "the killed server removed its socket after all");
    let record = run.join(format!("{name}.json"));
    assert!(record.exists(), "the killed server removed its record after all");
    // `pbox ps` doesn't list it, and removes its record (and socket).
    let ps = pbox(&["ps", "--json"]);
    assert!(!ps.contains(&format!("\"{name}\"")), "listed: {ps}");
    assert!(!record.exists(), "pbox ps left its record");
    let exec = pbox_command().args(["exec", &name, "true"]).output().unwrap();
    let why = String::from_utf8_lossy(&exec.stderr);
    assert!(!exec.status.success() && why.contains("no such environment"), "{why}");
    let left = std::fs::read_dir(&run).unwrap().flatten();
    let left: Vec<_> =
        left.filter(|e| e.file_name().to_string_lossy().starts_with(&name)).collect();
    assert!(left.is_empty(), "left in run/: {left:?}");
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
    let checkpoint = pbox(&["checkpoint", name, "kept"]).trim().to_owned();
    pbox(&["stop", name]);
    pbox(&["stop", branch]);
    let mode = |file: &str| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
    let branched = format!("{journal}.{branch}");
    let modes = [&journal, &branched, &checkpoint].map(|f| mode(f));
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(modes, [0o600; 3]);
}

/// An environment's servers are reached from the host only at its
/// `--publish` address, and at none with `--no-publish`. Two on one port
/// each reach only their own; a guest's connect never reaches another's,
/// not even at docker0's address. An address outside 127/8, in
/// 127.0.0.0/24, or in use is refused, and is free again after a stop.
#[test]
fn inbound_only_at_an_environments_own_addr() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let pid = std::process::id();
    // In 127.1/16: 127.0.81.1 and up are environments' without `--publish`.
    let (a_at, b_at) =
        (format!("127.1.{}.1", pid % 200 + 20), format!("127.1.{}.2", pid % 200 + 20));
    let start = |name: &str, addr: Option<&str>| {
        let id = format!("{name}-{pid}");
        let addr = addr.map_or(vec!["--no-publish"], |a| vec!["--publish", a]);
        let image = reference("python");
        let args = [&["run", "-d", "--name", &id][..], &addr, &[&image]].concat();
        let out = pbox_command().args(args).output().unwrap();
        (id, out.status.success(), String::from_utf8(out.stderr).unwrap())
    };
    let exec = |id: &str, args: &[&str]| {
        let mut timeout = picobox_tests::command("timeout");
        timeout.args(["30", pbox_exe(), "exec", id]).args(args);
        String::from_utf8(timeout.output().unwrap().stdout).unwrap()
    };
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
    let (none, ..) = start("inbound-none", None);
    let (a, a_ok, _) = start("inbound-a", Some(&a_at));
    let (b, b_ok, _) = start("inbound-b", Some(&b_at));
    let _envs = [&none, &a, &b].map(|id| Stopping(id.clone()));
    let refused = [&a_at, "127.0.0.9", "10.0.0.1", "nonsense"].map(|addr| {
        let (id, ok, why) = start("inbound-refused", Some(addr));
        pbox(&["rm", "-f", &id]);
        (ok, why.contains(addr))
    });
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
    // docker0's address (Docker's default 172.17.0.1, unless the host moved it).
    let ip =
        std::process::Command::new("ip").args(["-4", "-o", "addr", "show", "docker0"]).output();
    let ip = String::from_utf8(ip.unwrap().stdout).unwrap();
    let bridge = ip.split_whitespace().skip_while(|w| *w != "inet").nth(1).unwrap();
    let bridge = bridge.split('/').next().unwrap();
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
        pbox(&["rm", "-f", id]);
    }
    assert!(a_ok && b_ok);
    assert_eq!(refused, [(false, true); 4]);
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
    let mut exec = picobox_tests::command("timeout");
    exec.args(["30", pbox_exe(), "exec", env, "sh", "-c", background, "sh"]);
    assert!(exec.arg(&server).status().unwrap().success(), "the server in {env} didn't start");
}

/// Without `--publish`, each environment gets an address of its own
/// (127.0.81.1 and up), in its record: a server in each, on one port,
/// answers at its own.
#[test]
fn environments_get_addresses_of_their_own() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let image = reference("python");
    let envs = [(); 2].map(|_| Stopping::start(&["run", "-d", &image]));
    let addr = |name: &str| {
        let record = record(name);
        record["addr"].as_str().unwrap_or_else(|| panic!("no addr: {record}")).to_owned()
    };
    let at = envs.each_ref().map(|env| addr(env));
    assert_ne!(at[0], at[1]);
    for env in &envs {
        serve_in(env, port, env);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let answered = at.each_ref().map(|at| {
        loop {
            match std::net::TcpStream::connect((at.as_str(), port)) {
                Ok(mut conn) => {
                    let mut name = String::new();
                    io::Read::read_to_string(&mut conn, &mut name).unwrap();
                    break name;
                }
                Err(e) if std::time::Instant::now() > deadline => panic!("{at}:{port}: {e}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
    });
    assert_eq!(answered, envs.each_ref().map(|env| env.to_string()));
}

/// A branch whose listener port the host can't take at the copy's address
/// still branches: the copy serves that port in the guest alone, and says
/// why on stderr and in its record.
#[test]
fn a_copy_whose_port_is_taken_serves_it_guest_only_and_says_why() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let env = Stopping::start(&["run", "-d", &reference("python")]);
    serve_in(&env, port, "guest");
    let ask = format!(
        "import socket, time
for _ in range(200):
    try: print(socket.create_connection(('127.0.0.1', {port}), timeout=10).recv(9).decode()); break
    except ConnectionRefusedError: time.sleep(0.05)"
    );
    assert_eq!(pbox(&["exec", &env, "python3", "-c", &ask]), "guest\n");
    // Every address from it on, held by another environment or not: one
    // held now may be let go before the branch, and the copy take it.
    let first = u32::from(std::net::Ipv4Addr::new(127, 0, 81, 1));
    let taken: Vec<_> = (first..first + 1024)
        .filter_map(|n| std::net::TcpListener::bind((std::net::Ipv4Addr::from(n), port)).ok())
        .collect();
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
