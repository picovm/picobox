//! `pbox exec`: commands in an environment, their options, terminal and
//! signals, and the environment's own sockets and fds.

use super::*;

/// A live environment's clock catches up to the host's when a command
/// comes, as real time passes between an agent's steps.
#[test]
fn commands_bring_the_time() {
    let name = format!("clock-{}", std::process::id());
    let _env = Stopping::run(&["--name", &name, &reference("busybox")]);
    let date: u64 = pbox(&["exec", &name, "date", "+%s"]).trim().parse().unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap().as_secs();
    assert!(date + 5 >= now && date <= now, "date {date}, host {now}");
}

/// A client killed while writing its request leaves it cut short: the
/// environment drops it, not taking the next client's bytes as its rest.
#[test]
fn a_request_cut_short_is_dropped() {
    let id = format!("cut-{}", std::process::id());
    let _env = Stopping::run(&["--name", &id, &reference("busybox")]);
    let socket = tests_common::data().join(format!("run/{id}.sock"));
    let request = b"\n2\necho\ncut\n0\n";
    let mut cut = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    let len = (request.len() as u64).to_le_bytes();
    cut.write_all(&[&b"x"[..], &len, &request[..7]].concat()).unwrap();
    drop(cut);
    let exec = |args: &[&str]| exec_within(10, &id, args);
    let after = exec(&["echo", "ok"]);
    // Taken as the rest, the cut request's garbage may never read its
    // stdin again, and a stop taken then would wait for good.
    let mut stop = tests_common::command("timeout");
    stop.args(["10", pbox_exe(), "stop", &id]);
    if !stop.status().unwrap().success() {
        Command::new("pkill")
            .args(["-KILL", "-f", "--", &format!("--name {id} ")])
            .status()
            .unwrap();
        let _ = std::fs::remove_file(&socket);
    }
    assert_eq!((after.status.code(), &after.stdout[..]), (Some(0), &b"ok\n"[..]));
}

/// Each guest socket is two host fds: under a soft limit of 1024
/// (systemd's default), a guest's 600 UDP sockets all open, and the next
/// command runs.
#[test]
fn many_sockets_under_a_low_fd_limit() {
    use std::os::unix::process::CommandExt;
    let id = format!("fds-{}", std::process::id());
    let mut run = detached(&["--name", &id, &reference("python")]);
    let _env = Stopping(id.clone());
    let soft_limit = || {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        limit.rlim_cur = 1024;
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
        Ok(())
    };
    unsafe { run.pre_exec(soft_limit) };
    served(&mut run);
    let script = "import os, socket, time
held = []
try:
    for _ in range(600):
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u.connect(('8.8.8.8', 53))
        held.append(u)
except OSError as e:
    print(e)
print(len(held), flush=True)
if os.fork() == 0:
    time.sleep(1000)";
    let exec = |args: &[&str]| exec_within(20, &id, args);
    let opened = exec(&["python3", "-c", script]);
    let after = exec(&["true"]);
    let mut stop = tests_common::command("timeout");
    stop.args(["10", pbox_exe(), "stop", &id]);
    if !stop.status().unwrap().success() {
        let pattern = format!("--name {id} ");
        Command::new("pkill").args(["-KILL", "-f", "--", &pattern]).status().unwrap();
        let _ = std::fs::remove_file(tests_common::data().join(format!("run/{id}.sock")));
    }
    assert_eq!(String::from_utf8_lossy(&opened.stdout), "600\n");
    assert_eq!(after.status.code(), Some(0), "{}", String::from_utf8_lossy(&after.stderr));
}

/// `pbox run -d` lets go of the fds its caller left open, or a launcher's
/// lock would stay held as long as the environment lives. The check reads
/// the server's fd table, not the lock, which anything else could hold.
#[test]
fn an_environment_drops_inherited_fds() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    let id = format!("inherited-{}", std::process::id());
    let file = format!("{}/{id}", env!("CARGO_TARGET_TMPDIR"));
    std::fs::File::create(&file).unwrap();
    let mut run = detached(&["--name", &id, &reference("busybox")]);
    let _env = Stopping(id.clone());
    const INHERITED: i32 = 77; // not one a launcher's shell picks (10 up)
    // Opened in pbox's process alone, so no fork of ours has it.
    let path = std::ffi::CString::new(file.as_str()).unwrap();
    let open = move || match unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) } {
        -1 => Err(io::Error::last_os_error()),
        fd => match unsafe { libc::dup2(fd, INHERITED) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        },
    };
    unsafe { run.pre_exec(open) };
    served(&mut run);
    let [server] = tests_common::pids_with(&["--name", &id])[..] else { panic!("its server") };
    let inode = |m: &std::fs::Metadata| (m.dev(), m.ino());
    let ours = inode(&std::fs::metadata(&file).unwrap());
    let fds = std::fs::read_dir(format!("/proc/{server}/fd")).map(|fds| {
        let open = fds.filter_map(|fd| std::fs::metadata(fd.ok()?.path()).ok());
        open.filter(|m| inode(m) == ours).count()
    });
    std::fs::remove_file(&file).unwrap();
    assert_eq!(fds.unwrap(), 0, "the environment holds the caller's file");
}

/// `pbox exec`'s options, as mini-swe-agent passes them: `-w` the
/// command's directory, each `-e K=V` a variable of its environment, and
/// `-i` its stdin. Once the environment is stopped, its name is no
/// environment's.
#[test]
fn exec_options() {
    let name = format!("exec-{}", std::process::id());
    let _env = Stopping::run(&["--name", &name, &reference("busybox")]);
    let script = "pwd; echo \"$A,$B\"";
    // Ended after 20 s: a command whose output is lost never answers.
    let exec = |args: &[&str]| {
        let mut timeout = tests_common::command("timeout");
        timeout.args(["20", pbox_exe(), "exec"]).args(args);
        timeout
    };
    let shown = |args: &[&str]| String::from_utf8(exec(args).output().unwrap().stdout).unwrap();
    let options = ["-w", "/tmp", "-e", "A=1", "-e", "B=two words", &name, "sh", "-c", script];
    let set = shown(&options);
    let unset = shown(&[&name, "sh", "-c", script]);
    let mut cat = exec(&["-i", &name, "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    cat.stdin.take().unwrap().write_all(b"in\n").unwrap();
    let cat = cat.wait_with_output().unwrap();
    pbox(&["stop", &name]);
    // Its name, once it is gone, is no environment's.
    let gone = pbox_command().args(["exec", &name, "true"]).output().unwrap();
    assert_eq!((set.as_str(), unset.as_str()), ("/tmp\n1,two words\n", "/\n,\n"));
    assert_eq!(String::from_utf8(cat.stdout).unwrap(), "in\n");
    let why = String::from_utf8_lossy(&gone.stderr);
    assert!(!gone.status.success() && why.contains("no such environment"), "{why}");
}

/// `pbox exec -it` from a host pty of 30x100: the guest's terminal is
/// 24x80 all the same, what is typed reaches it (the local tty raw, the
/// guest's ICRNL turning `\r` into `\n`), the exit code comes back, the
/// host tty is restored, and the session replays.
#[test]
fn exec_on_a_terminal() {
    let (name, journal) = recorded("terminal");
    let name: &str = &name;
    let script = "tty; stty size; read line; echo \"got $line\"; exit 3";
    let terminal = Terminal::new(&["exec", "-it", name, "sh", "-c", script], [30, 100]);
    terminal.wait_for("24 80\r\n");
    terminal.type_in(b"hello\r");
    let (ended, shown, restored) = terminal.end();
    pbox(&["stop", name]);
    assert!(shown.starts_with("/dev/pts/"), "{shown:?}");
    assert!(shown.contains("\r\n24 80\r\nhello\r\ngot hello\r\n"), "{shown:?}");
    assert_eq!((ended.code(), restored), (Some(3), true));
    assert!(pbox(&["replay", &journal]).contains("got hello"));
}

/// A ^C typed on `pbox exec -it` (the byte 0x03, the local tty raw)
/// interrupts the command, as a terminal's ISIG does: its group gets
/// SIGINT, and the code is 128 + 2.
#[test]
fn a_typed_interrupt_ends_the_command() {
    let name = Stopping::run(&[&reference("busybox")]);
    let name: &str = &name;
    let script = "echo ready; exec sleep 100";
    let terminal = Terminal::new(&["exec", "-it", name, "sh", "-c", script], [24, 80]);
    terminal.wait_for("ready");
    terminal.type_in(b"\x03");
    let (ended, _, restored) = terminal.end();
    assert_eq!((ended.code(), restored), (Some(130), true));
}

/// A SIGTERM or SIGHUP to `pbox exec -it` restores the host tty before
/// it ends `pbox`, by that signal, as ssh's does.
#[test]
fn a_signalled_exec_restores_the_tty() {
    use std::os::unix::process::ExitStatusExt;
    let name = Stopping::run(&[&reference("busybox")]);
    let name: &str = &name;
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let script = "echo ready; exec sleep 100";
        let terminal = Terminal::new(&["exec", "-it", name, "sh", "-c", script], [24, 80]);
        terminal.wait_for("ready");
        // SAFETY: kill reads no memory.
        assert_eq!(unsafe { libc::kill(terminal.pbox.id() as i32, signal) }, 0);
        let (ended, _, restored) = terminal.end();
        assert_eq!((ended.signal(), restored), (Some(signal), true));
    }
}

/// Docker's cases: `-it` with stdin no tty fails, exit 1; `-t` alone runs
/// on a terminal with nothing typed, 24x80.
#[test]
fn exec_t_without_a_tty() {
    let name = Stopping::run(&[&reference("busybox")]);
    let name: &str = &name;
    let it = pbox_command().args(["exec", "-it", name, "true"]).output().unwrap();
    let t = pbox_command().args(["exec", "-t", name, "sh", "-c", "tty; stty size"]).output();
    let t = t.unwrap();
    let refused = String::from_utf8_lossy(&it.stderr);
    assert_eq!((refused.trim(), it.status.code()), ("the input device is not a TTY", Some(1)));
    let shown = String::from_utf8_lossy(&t.stdout);
    assert!(shown.starts_with("/dev/pts/") && shown.ends_with("\r\n24 80\r\n"), "{shown:?}");
    assert_eq!(t.status.code(), Some(0));
}

/// The background entrypoint's variables and a command's, each set once:
/// its own, the environment's it doesn't set (PATH_X sets no PATH), then
/// Docker's defaults, HOME its own user's.
#[test]
fn variables_are_set_once() {
    let script = "env > /tmp/part; mv /tmp/part /tmp/entry";
    let set = ["-e", "A=env", "-e", "PATH=/bin"];
    let env = Stopping::run(&[&set[..], &[&reference("busybox"), "sh", "-c", script]].concat());
    let sorted = |shown: Output| {
        assert!(shown.status.success(), "{shown:?}");
        let shown = String::from_utf8(shown.stdout).unwrap();
        let of_the_shell = |var: &&str| var.starts_with("SHLVL=") || var.starts_with("PWD=");
        let mut vars: Vec<_> = shown.lines().filter(|var| !of_the_shell(var)).collect();
        vars.sort();
        vars.join(" ")
    };
    let written = "until [ -e /tmp/entry ]; do sleep 0.01; done; cat /tmp/entry";
    let entry = sorted(exec_within(10, &env, &["sh", "-c", written]));
    assert_eq!(entry, "A=env HOME=/root HOSTNAME=picobox PATH=/bin");
    let mut command = pbox_command();
    command.args(["exec", "-u", "1000:1000", "-e", "A=own", "-e", "PATH_X=1", &env, "env"]);
    let command = sorted(command.output().unwrap());
    assert_eq!(command, "A=own HOME=/ HOSTNAME=picobox PATH=/bin PATH_X=1");
}

/// `pbox exec -t`'s command has a TERM, as tmux needs: as docker does,
/// `xterm` unless the environment or `-e` sets one, never the client's;
/// without `-t`, none.
#[test]
fn exec_t_term_as_docker() {
    let plain = Stopping::run(&[&reference("busybox")]);
    // A run's `-e` is the environment's, as an image's Env is.
    let own = Stopping::run(&["-e", "TERM=vt100", &reference("busybox")]);
    let term = |name: &str, options: &[&str]| {
        let mut exec = pbox_command();
        exec.env("TERM", "screen");
        let args = [&["exec"], options, &[name, "sh", "-c", "echo \"[$TERM]\""]].concat();
        String::from_utf8(exec.args(args).output().unwrap().stdout).unwrap()
    };
    assert_eq!(term(&plain, &["-t"]), "[xterm]\r\n");
    assert_eq!(term(&own, &["-t"]), "[vt100]\r\n");
    assert_eq!(term(&plain, &["-t", "-e", "TERM=foo"]), "[foo]\r\n");
    assert_eq!(term(&own, &["-t", "-e", "TERM=foo"]), "[foo]\r\n");
    assert_eq!(term(&plain, &[]), "[]\n");
}

/// All a terminal shows arrives, even what is still buffered when the
/// command ends: 1 MiB in one write, dd exiting right after.
#[test]
fn exec_t_shows_all_of_a_large_output() {
    let name = Stopping::run(&[&reference("busybox")]);
    let name: &str = &name;
    let dd = "exec dd if=/dev/zero bs=1048576 count=1 2>/dev/null";
    let shown = pbox_command().args(["exec", "-t", name, "sh", "-c", dd]).output().unwrap();
    let zeros = shown.stdout.iter().filter(|&&b| b == 0).count();
    assert_eq!((shown.stdout.len(), zeros), (1 << 20, 1 << 20));
}

/// `pbox` with a host pty's terminal end as its stdio, what the master
/// shows read as it comes, and the terminal's modes before it ran.
struct Terminal {
    master: std::fs::File,
    terminal: std::fs::File,
    before: [libc::tcflag_t; 3],
    pbox: Owned,
    shown: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    reader: std::thread::JoinHandle<()>,
}

impl Terminal {
    fn new(args: &[&str], [rows, cols]: [u16; 2]) -> Terminal {
        use std::os::fd::{AsRawFd, FromRawFd};
        let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        // Not openpty, whose fds another case's child would inherit, and the
        // terminal then stay open until that child ends.
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        let owned = |fd: i32| {
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: a new fd, owned by nothing else.
            unsafe { std::fs::File::from_raw_fd(fd) }
        };
        // SAFETY: these take no pointers but `size`, which is read.
        let (master, terminal) = unsafe {
            let master = owned(libc::posix_openpt(flags));
            assert_eq!(libc::unlockpt(master.as_raw_fd()), 0);
            let terminal = owned(libc::ioctl(master.as_raw_fd(), libc::TIOCGPTPEER, flags));
            assert_eq!(libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
            (master, terminal)
        };
        let before = modes(&terminal);
        let stdio = || Stdio::from(terminal.try_clone().unwrap());
        let mut pbox = pbox_command();
        pbox.args(args).stdin(stdio()).stdout(stdio()).stderr(stdio());
        let pbox = pbox.spawn().map(Owned::new).unwrap();
        let shown = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut from, into) = (master.try_clone().unwrap(), shown.clone());
        let reader = std::thread::spawn(move || {
            let mut buf = [0; 4096];
            // Its end: EIO, once no terminal end is open.
            while let Ok(n @ 1..) = io::Read::read(&mut from, &mut buf) {
                into.lock().unwrap().extend(&buf[..n]);
            }
        });
        Terminal { master, terminal, before, pbox, shown, reader }
    }

    fn wait_for(&self, text: &str) {
        tests_common::wait_for(&format!("{text:?} on the terminal"), || {
            let shown = self.shown.lock().unwrap();
            String::from_utf8_lossy(&shown).contains(text).then_some(())
        });
    }

    fn type_in(&self, bytes: &[u8]) {
        (&self.master).write_all(bytes).unwrap();
    }

    /// How it ended, what was shown, and whether the terminal's modes are
    /// as they were before.
    fn end(mut self) -> (std::process::ExitStatus, String, bool) {
        let ended = self.pbox.wait().unwrap();
        let restored = modes(&self.terminal) == self.before;
        // The last terminal end closed, the reader reads all to EIO.
        drop(self.terminal);
        self.reader.join().unwrap();
        let shown = String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned();
        (ended, shown, restored)
    }
}

/// A terminal's input, output and local modes.
fn modes(terminal: &std::fs::File) -> [libc::tcflag_t; 3] {
    use std::os::fd::AsRawFd;
    // SAFETY: a termios is integers alone; tcgetattr fills it.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes the termios `t` is.
    assert_eq!(unsafe { libc::tcgetattr(terminal.as_raw_fd(), &mut t) }, 0);
    [t.c_iflag, t.c_oflag, t.c_lflag]
}

/// pid 1 is our init (`/pbox-init`) and an orphan's parent; the image's
/// command runs in the background, its output dropped, and the environment
/// lives on after it ends, or when it doesn't exist.
#[test]
fn pid_1_is_our_init() {
    let name = format!("init-{}", std::process::id());
    let entrypoint = "echo out; echo err >&2; echo started > /tmp/e";
    let _env = Stopping::start(&[
        "run",
        "-d",
        "--name",
        &name,
        &reference("busybox"),
        "sh",
        "-c",
        entrypoint,
    ]);
    let script = "cat /proc/1/cmdline; echo; ps -o pid,args | grep -c '^ *1 /pbox-init'; \
        (sh -c 'sleep 0.2; grep PPid /proc/self/status' &) ; sleep 0.5; cat /tmp/e";
    let shown = pbox_command().args(["exec", &name, "sh", "-c", script]).output().unwrap();
    let out = String::from_utf8_lossy(&shown.stdout);
    assert_eq!(out, "/pbox-init\0\n1\nPPid:\t1\nstarted\n");
    assert_eq!((shown.stderr.as_slice(), shown.status.code()), (&b""[..], Some(0)));
    let none = Stopping::start(&["run", "-d", &reference("busybox"), "nosuch"]);
    let next = pbox_command().args(["exec", &none, "echo", "next"]).output().unwrap();
    assert_eq!((next.stdout.as_slice(), next.stderr.as_slice()), (&b"next\n"[..], &b""[..]));
}

/// A command whose client hung up is cancelled, its process group
/// killed, even one stuck for good (a thread waiting on a lock it holds),
/// which doesn't end the environment, as init still awaits CONTROL: the
/// next command runs, and finds nothing of it left.
#[test]
fn a_hung_up_command_is_cancelled() {
    let name = Stopping::run(&[&reference("python")]);
    let stuck = "import threading; l = threading.Lock(); l.acquire(); l.acquire()";
    let command = format!("sleep 1000 & python3 -c '{stuck}'");
    let client = pbox_command().args(["exec", &name, "sh", "-c", &command]).spawn();
    let client = client.map(Owned::new).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1000));
    drop(client); // killed, as by the harness's timeout
    let left = "cat /proc/[0-9]*/comm | grep -c '^sleep$'";
    let after = pbox_command().args(["exec", &name, "sh", "-c", left]).output().unwrap();
    let out = String::from_utf8_lossy(&after.stdout);
    assert_eq!((out.as_ref(), after.status.code()), ("0\n", Some(1))); // grep -c finding none
}

/// A message init drops (a client's SIGNAL of the wrong length) while a
/// STDIN message waits for room in the command's pipe leaves that stdin
/// as it came: the dropped bytes don't overwrite it.
#[test]
fn a_dropped_message_leaves_waiting_stdin_whole() {
    use picobox_abi::control::{HEAD, SIGNAL, STDIN, head, payload_len};
    use std::io::Read;
    let name = Stopping::run(&[&reference("busybox")]);
    let socket = tests_common::data().join(format!("run/{}.sock", name.0));
    // Its head and payload, as it goes.
    let exec = tests_common::exec_message(&["sh", "-c", "sleep 2; tr -d a | wc -c"]);
    let message = |kind: u8, payload: &[u8]| [&head(kind, payload.len())[..], payload].concat();
    let stdin = vec![b'a'; 64 << 10];
    // The first fills the pipe; the second waits, as the SIGNAL comes.
    let request = [
        exec,
        message(STDIN, &stdin),
        message(STDIN, &stdin),
        message(SIGNAL, &vec![b'b'; 60 << 10]),
        message(STDIN, &[]),
    ];
    let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    s.write_all(&request.concat()).unwrap();
    let mut out = Vec::new();
    loop {
        let mut head = [0u8; HEAD];
        s.read_exact(&mut head).unwrap();
        let mut payload = vec![0; payload_len(&head)];
        s.read_exact(&mut payload).unwrap();
        match head[0] {
            b'o' => out.extend(payload),
            b'e' => break,
            _ => {}
        }
    }
    assert_eq!(String::from_utf8_lossy(&out).trim(), "0", "bytes not the client's");
}
