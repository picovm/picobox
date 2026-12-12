//! Runs the test programs (tests/syscalls/programs/src/bin/, built for their own
//! target: `kernook_tests::guest`) in the VM and natively.
//!
//! In the VM, a program runs as /prog on an image that also holds FIXTURE
//! under /; natively, it runs in a directory holding FIXTURE. Programs use
//! relative paths, so both see the same files.

use host::{Exit, Mmap};
use kernook_tests::{BUILD, Content, Outcome, image_of, vm, vm_log, vm_trace};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{PoisonError, RwLock};
use std::thread;
use std::{fs, os::unix};

/// Path of a test program, e.g. `program("files")`.
fn program(name: &str) -> String {
    kernook_tests::guest(name).to_str().unwrap().to_owned()
}

/// inner.txt comes first, so that the image has its two directories only
/// as its parents (as a layer without directory entries has them).
const FIXTURE: &[(&str, Content)] = &[
    ("data/sub/inner.txt", Content::File(b"inner\n", 0o600)),
    ("data/hello.txt", Content::File(b"hello world\n", 0o644)),
    ("data/link", Content::Symlink("hello.txt")),
    // dirs.rs's: a directory of names to remove, add, and rename over.
    ("lower/sub/inner", Content::File(b"sub/inner\n", 0o644)),
    ("lower/abcdefgh1", Content::File(b"abcdefgh1\n", 0o644)),
    ("lower/b", Content::File(b"b\n", 0o644)),
    ("lower/d", Content::File(b"d\n", 0o644)),
    ("lower/f", Content::File(b"f\n", 0o644)),
    ("lower/link", Content::Symlink("b")),
    // copyup.rs's: 64 pages and some.
    ("data/big", Content::File(&[b'x'; 64 * 4096 + 100], 0o644)),
    ("data/big2", Content::File(&[b'x'; 64 * 4096 + 100], 0o644)),
    // copyup.rs's: one file, two names.
    ("data/one", Content::File(b"one\n", 0o644)),
    ("data/two", Content::Link("data/one")),
];

fn run_in_vm(program: &str) -> Outcome {
    run_in_vm_with(program, &[])
}

fn run_in_vm_with(program: &str, args: &[&str]) -> Outcome {
    vm(&image(program), &[&["/prog"], args].concat())
}

/// An image with `program` as /prog and FIXTURE.
fn image(program: &str) -> Vec<Mmap> {
    let name = program.rsplit('/').next().unwrap();
    let bytes = fs::read(program).unwrap();
    let mut files = vec![("prog", Content::File(&bytes, 0o755))];
    files.extend(FIXTURE.iter().copied());
    image_of(name, &files)
}

fn run_natively(program: &str) -> Outcome {
    run_natively_with(program, &[])
}

fn run_natively_with(program: &str, args: &[&str]) -> Outcome {
    let name = program.rsplit('/').next().unwrap();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fixture-{name}-{BUILD}"));
    let _ = fs::remove_dir_all(&dir); // left by a failed run
    for (path, f) in FIXTURE {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match f {
            Content::File(data, mode) => {
                fs::write(&path, data).unwrap();
                fs::set_permissions(&path, unix::fs::PermissionsExt::from_mode(*mode)).unwrap();
            }
            Content::Symlink(target) => unix::fs::symlink(target, &path).unwrap(),
            Content::Link(target) => fs::hard_link(dir.join(target), &path).unwrap(),
            _ => unreachable!("the fixture has files, symlinks, and links"),
        }
    }
    let outcome = native(Command::new(program).args(args).current_dir(&dir));
    fs::remove_dir_all(&dir).unwrap();
    outcome
}

/// The program must behave in the VM exactly as it does natively.
/// No fault is absorbed in it (`mm::absorbing` logs a syscall's first page), but in those that
/// pass bad pointers on purpose: badptr, and mmap's Chromium probe.
fn assert_same_as_host(program: &str) {
    let env = [&format!("PATH={}", host::store::DEFAULT_PATH)[..]];
    let (vm, log) = vm_log(&image(program), &["/prog"], &env, "/", None);
    assert_eq!(vm, run_natively(program), "{program}: VM vs. host");
    let absorbed = log.contains("absorbed: ");
    let on_purpose = program.ends_with("/badptr") || program.ends_with("/mmap");
    assert_eq!(absorbed, on_purpose, "{program}'s log:\n{log}");
    // badptr's read of 1 GiB into a gap (at 1 << 44) goes on to its end
    // (EFAULT), its 262,144 faults logged once, the first.
    let huge = log.matches("fault at 0x1000000").count();
    assert_eq!(huge, program.ends_with("/badptr") as usize, "{program}'s log:\n{log}");
}

#[test]
fn enosys() {
    assert_same_as_host(&program("enosys"));
    // Called twice, logged once.
    let (_, log) = vm_log(&image(&program("enosys")), &["/prog"], &[], "/", None);
    assert_eq!(log.matches("missing syscall 999").count(), 1, "{log}");
    assert_eq!(log.matches("missing /proc/no-such-file").count(), 1, "{log}");
    // Each line says only what isn't there: the error is the code's.
    for line in [
        "missing /dev/no-such-device",
        "missing socket(17, 3, 0)",
        "missing socketpair(2, 1)",
        "missing a datagram socket's bind (datagrams to it are lost)",
        "missing fallocate",
        "missing arch_prctl 0x9999",
        "missing futex op 99",
        "missing lseek's whence 99",
        "missing fcntl 9999",
        "missing fcntl 36", // F_OFD_GETLK
        "missing getpgid of a pid not a process (or a thread)",
        "missing prctl 47",
        "missing prctl 2", // PR_GET_PDEATHSIG
        "missing MAP_FIXED_NOREPLACE",
        "missing renameat2's flags 0x2",
        "missing mknod of a file not a FIFO",
        "missing syscall 197", // removexattr
        "missing syscall 284", // eventfd
        "missing syscall 125", // capget
        "missing supplementary groups (not kept)",
        "missing CLONE_FILES for a new process",
        "missing clone3's set_tid",
        "missing clone3 flags 0x200000000", // CLONE_INTO_CGROUP
        "missing clone flags 0x20000",      // CLONE_NEWNS
        "missing clone flags 0x1000",       // CLONE_PIDFD
        "missing a child's exit signal 0 (SIGCHLD sent)",
    ] {
        assert!(log.lines().any(|l| l == line), "{line}: {log}");
    }
}

/// reaped.rs's children of a parent ignoring SIGCHLD are reaped as on the
/// host, and the stop signals it sends, ignored, are logged.
#[test]
fn reaped() {
    assert_same_as_host(&program("reaped"));
    let (_, log) = vm_log(&image(&program("reaped")), &["/prog"], &[], "/", None);
    for sig in [19, 20, 21, 22] {
        let line = format!("missing signal {sig}'s stop (ignored)");
        assert!(log.lines().any(|l| l == line), "{line}: {log}");
    }
}

/// `name`'s traced syscalls from its first getppid (the marker) to its
/// second, both included, as its debug build traces them, the program
/// first checked against the host; none in release, which counts nothing.
fn marked(name: &str) -> Option<Vec<String>> {
    assert_same_as_host(&program(name));
    if !cfg!(debug_assertions) {
        return None;
    }
    let (out, log) = vm_trace(&image(&program(name)), &["/prog"]);
    assert_eq!(out.exit, Exit::Code(0), "{log}");
    let marker = |l: &str| l.split(' ').nth(2) == Some("110"); // getppid
    let lines: Vec<&str> = log.lines().filter(|l| l.contains(" = ")).collect();
    let marks: Vec<usize> = (0..lines.len()).filter(|&i| marker(lines[i])).collect();
    Some(lines[marks[0]..=marks[1]].iter().map(|l| l.to_string()).collect())
}

/// The hot syscalls and page faults allocate nothing in the kernel, once
/// warm: hot.rs's, between its two getppid calls, each syscall's line in
/// the trace with its debug build's count, the page faults before it
/// included (none counted in release).
#[test]
fn hot_paths_allocate_nothing() {
    let Some(lines) = marked("hot") else { return };
    let between = &lines[1..lines.len() - 1];
    assert!(between.len() > 19 * 10, "{lines:#?}");
    let allocating: Vec<&String> = between.iter().filter(|l| !l.ends_with(" allocs 0")).collect();
    assert!(allocating.is_empty(), "{allocating:#?}");
}

/// A wait past its deadline ends once, with its result, and isn't tried
/// again on the scheduler's later passes: timedout.rs's poll (0 ready) and
/// futex wait (ETIMEDOUT), each thread's tries in the trace (then each
/// waits for good).
#[test]
fn a_timed_out_wait_ends_once() {
    let Some(lines) = marked("timedout") else { return };
    // A line: time, tid, number, three arguments, "=", the result.
    let fields = lines.iter().map(|l| l.split(' ').collect::<Vec<_>>());
    let others = fields.filter(|f| f[1] != "1");
    let tries: Vec<String> = others.map(|f| format!("{} {} {}", f[1], f[2], f[7])).collect();
    // tid, then ppoll (271) or futex (202), and its result.
    let expected = ["2 271 0x0", "2 202 wait", "3 202 -110", "3 202 wait"];
    assert_eq!(tries, expected, "{lines:#?}");
}

/// An alarm due fires at the first syscall past it, even in a run of
/// syscalls that never block, where the exit path tests what is due
/// itself (`sched::syscall_done`): alarmdue.rs's 100 us alarm, then
/// clock reads of 1 us each until its handler's getpid.
#[test]
fn an_alarm_fires_when_due() {
    let Some(lines) = marked("alarmdue") else { return };
    let nr = |l: &String| l.split(' ').nth(2).unwrap().to_owned();
    let from = lines.iter().position(|l| nr(l) == "38").unwrap(); // setitimer
    let to = lines.iter().position(|l| nr(l) == "39").unwrap(); // getpid, in the handler
    let reads = lines[from..to].iter().filter(|l| nr(l) == "228").count();
    assert_eq!(reads, 100, "{lines:#?}");
}

/// A change wakes the threads waiting on what changed, not every blocked
/// one (the wake mask): wakes.rs's one pipe write, and one pipe's write
/// end closed, each make one of its four blocked readers read again, and
/// its sleeper, beside a thread changing a pipe of its own, tries twice,
/// to sleep and at its time.
#[test]
fn a_change_wakes_its_waiters() {
    let Some(lines) = marked("wakes") else { return };
    let tries = |nr: &str| {
        let others = lines.iter().filter(|l| l.split(' ').nth(1) != Some("1"));
        others.filter(|l| l.split(' ').nth(2) == Some(nr)).count()
    };
    assert_eq!((tries("0"), tries("35")), (2, 2), "{lines:#?}"); // read, nanosleep
}

/// What a try found not ready is forgotten once the try is over, run
/// again (`signal::deliver` resets it) or ended (`sched::syscall_done`):
/// staleawait.rs's epoll_wait and two polls, each waking only for what
/// it waits on.
#[test]
fn a_try_over_forgets_its_waits() {
    let Some(lines) = marked("staleawait") else { return };
    let others = lines.iter().filter(|l| l.split(' ').nth(1) != Some("1"));
    let waits = others.filter(|l| matches!(l.split(' ').nth(2), Some("232" | "7"))).count();
    // A's removal, C's write; the first poll; the second, F's
    assert_eq!(waits, 5, "{lines:#?}");
}

/// A futex wait an ignored signal made look again, ending in EAGAIN, is
/// over: a wake after it finds no waiter, where it would end the syscall
/// (its registers past it) a second time.
#[test]
fn a_futex_wait_ended_by_eagain_is_over() {
    let out = run_in_vm(&program("futexsig"));
    let expected = "the waiter got EAGAIN: true\nthe wake found no waiter: true\n\
        and the waiter's next syscall ran: true\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// A slot is a new thread's only once nothing refers to it: slots.rs's
/// waiters ended while parked (exit_group, SIGKILL) leave the futex's
/// list, so a new thread in the slot wakes in its turn; one ended while
/// queued (by an exec) isn't reused while the queue holds it, so two
/// yielders take turns. In the VM only: the order is the run's.
#[test]
fn a_freed_slot_is_nobody_elses() {
    let out = run_in_vm(&program("slots"));
    let expected = "a waiter ended by exit_group: woke 1, (early, late) (1, 0)\n\
        a waiter ended by SIGKILL: woke 1, (early, late) (1, 0)\n\
        after a queued thread's exec: turns Ok(\"abab\")\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// No sequence of syscalls panics the kernel: fuzz.rs's batches from a
/// fixed seed, on the debug kernel (its overflow checks). Each fault the
/// kernel absorbed is where fuzz.rs's draws point (its arena, or a number
/// taken as an address: below 1 << 41, or in the page at a power of two),
/// never a wild access of the kernel's own. Longer runs by hand:
/// `NOOK_FUZZ="<seed> <batches>" cargo test --test syscalls fuzz_by_hand
/// -- --ignored`. A failure names the last "batch seed" printed;
/// `NOOK_FUZZ="<it> 1 <calls>"` runs that batch alone up to a call, and
/// `fuzz <it> 1 <calls> print`, on the host, prints the calls it makes.
#[test]
fn fuzz() {
    fuzz_from("1 300");
}

#[test]
#[ignore]
fn fuzz_by_hand() {
    fuzz_from(&std::env::var("NOOK_FUZZ").expect("NOOK_FUZZ=\"<seed> <batches>\""));
}

fn fuzz_from(args: &str) {
    if !cfg!(debug_assertions) {
        return;
    }
    let args: Vec<&str> = ["/prog"].into_iter().chain(args.split(' ')).collect();
    let (out, log) = vm_log(&image(&program("fuzz")), &args, &[], "/", None);
    let last = out.output.lines().rfind(|l| l.starts_with("batch seed"));
    assert_eq!(out.exit, Exit::Code(0), "after {last:?}:\n{log}");
    // fuzz.rs's ARENA, its pages through its gap's end.
    let arena = 0x1000_0000_0000..0x1000_0000_0000 + 16 * 4096;
    for line in log.lines().filter(|l| l.starts_with("absorbed: ")) {
        let at = u64::from_str_radix(line.rsplit("0x").next().unwrap(), 16).unwrap();
        let drawn = at < 1 << 41 || at - (1 << at.ilog2()) < 4096 || arena.contains(&at);
        assert!(drawn, "a wild access: {line}");
    }
}

/// A fault absorbed while the kernel copies a program's bytes into the
/// hypercall buffer (a write to stdout) is logged as the syscall returns,
/// not through that buffer in the middle of the copy: the run goes on.
/// And a write from a buffer into a gap writes it all, the gap as zeros,
/// then is EFAULT, where Linux writes none (a known difference from Linux).
#[test]
fn a_fault_absorbed_mid_copy_out() {
    // An image of its own: badptr's test makes one of that name at once.
    let bytes = fs::read(program("badptr")).unwrap();
    let image = image_of("badptr-in-vm", &[("prog", Content::File(&bytes, 0o755))]);
    let (out, log) = vm_log(&image, &["/prog", "in-vm"], &[], "/", None);
    assert_eq!(out.exit, Exit::Code(0), "{log}");
    let expected = "stdout from a buffer into a gap: EFAULT true\n\
        a pipe from a buffer into a gap: EFAULT true, it holds 5000\n";
    assert!(out.output.ends_with(expected), "{out:?}");
    assert_eq!(log.matches("absorbed: syscall 1's fault").count(), 2, "{log}");
}

#[test]
fn undefined_instruction_panics_kernel() {
    assert_eq!(run_in_vm(&program("udf")).exit, Exit::KernelPanic);
}

/// Every thread blocked for good ends the stuck processes, not the VM's
/// kernel: the children first (one whose first thread has exited too),
/// then pid 1 (exit 137, as killed).
#[test]
fn every_thread_stuck_ends_the_run() {
    let out = run_in_vm(&program("stuck"));
    assert_eq!((out.output.as_str(), out.exit), ("stuck\n", Exit::Code(137)));
}

/// pid 1 is spared a fatal signal, also one blocked when sent; a fault
/// ends it (exit 139, as killed by SIGSEGV).
#[test]
fn pid_1_spared_but_a_fault() {
    let out = run_in_vm(&program("init"));
    let expected = "pid 1: spared SIGTERM\nspared it blocked, then unblocked\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(139)));
}

/// rdtsc rises, with steps that vary, unlike back-to-back reads of a real
/// TSC (so not compared with the host), and rdtscp reads the same clock, on
/// CPU 0: see timer.rs.
#[test]
fn timer() {
    let out = run_in_vm(&program("timer"));
    let expected = "advances: true\nsteps vary: true\n\
        rdtscp between rdtsc's reads: true\nrdtscp's CPU: 0\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// Only Intel's KVM can trap RDRAND (AMD has no intercept for it).
#[test]
fn rdrand_panics_kernel() {
    if !fs::read_to_string("/proc/cpuinfo").unwrap().contains("GenuineIntel") {
        return;
    }
    assert_eq!(run_in_vm(&program("rdrand")).exit, Exit::KernelPanic);
}

/// The guest's CPU is the VMM's pinned one (its arch.rs), whatever the
/// host's: this table is what glibc, OpenSSL, and numpy choose their code
/// by, so a journal replays the same on another machine.
#[test]
fn cpuid_is_pinned() {
    let out = run_in_vm(&program("cpuid"));
    assert_eq!((out.output.as_str(), out.exit), (kernook_tests::PINNED_CPUID, Exit::Code(0)));
}

/// Programs whose output and exit must be the same in the VM as natively.
macro_rules! same_as_host {
    ($($name:ident)*) => {$(
        #[test]
        fn $name() {
            assert_same_as_host(&program(stringify!($name)));
        }
    )*};
}

same_as_host!(bounds regs bigwrite files tls writes mmap fork exec threads clone3 avx select signals unix badptr ignored bitset spin procpid waitmask pipehup pty netlink);

/// epoll.rs, given a host server's port: each connection answered once
/// the program has written 8 bytes to it, after the epoll_ctl that adds
/// it to a set another thread waits on.
#[test]
fn epoll() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port().to_string();
    thread::spawn(move || {
        for conn in server.incoming() {
            let mut conn = conn.unwrap();
            conn.read_exact(&mut [0; 8]).unwrap();
            conn.write_all(b"x").unwrap();
        }
    });
    let program = program("epoll");
    let (vm, host) = (run_in_vm_with(&program, &[&port]), run_natively_with(&program, &[&port]));
    assert_eq!(vm, host, "{program}: VM vs. host");
}

/// inet.rs, given a host server's port, a listener that never accepts
/// (its backlog takes the connections), and a port closed.
#[test]
fn inet() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port().to_string();
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let ports = [&*port, &closed.to_string()];
    let program = program("inet");
    let (vm, host) = (run_in_vm_with(&program, &ports), run_natively_with(&program, &ports));
    assert_eq!(vm, host, "{program}: VM vs. host");
}

/// manychannels.rs's run in the VM holds some 16,000 host fds in this
/// process: a program started natively beside it would inherit an fd table
/// that large (select.rs's n past the table reads it), so it runs alone.
static FDS: RwLock<()> = RwLock::new(());

/// Only in the VM: natively nothing is refused (Linux has no such limit).
/// The 811 refusals are logged once.
#[test]
fn manychannels() {
    let (out, log) = {
        let _alone = FDS.write().unwrap_or_else(PoisonError::into_inner);
        vm_log(&image(&program("manychannels")), &["/prog"], &[], "/", None)
    };
    assert_eq!(log.matches("missing more than 8189 host channels at once").count(), 1, "{log}");
    let mut expected: String =
        (0..8).map(|i| format!("process {i}: 0 connects EADDRNOTAVAIL\n")).collect();
    expected += "process 8: 811 connects EADDRNOTAVAIL\n\
        9 polls of 1000 sockets each at once found [0, 0, 0, 0, 0, 0, 0, 0, 0]\n\
        then a connect: 0\n";
    assert_eq!((out.output.as_str(), out.exit), (expected.as_str(), Exit::Code(0)));
}

/// dirs.rs runs in the VM as natively, but for the order of its listings
/// (each run of "listed" lines): the host's is its file system's, the
/// VM's by name.
#[test]
fn dirs() {
    let (vm, host) = (run_in_vm(&program("dirs")), run_natively(&program("dirs")));
    let by_name = |output: &str| {
        let mut lines: Vec<String> = output.lines().map(String::from).collect();
        let listed = |l: &String| l.starts_with("listed ");
        for run in lines.chunk_by_mut(|a, b| listed(a) && listed(b)) {
            run.sort();
        }
        lines
    };
    assert_eq!(vm.output.lines().collect::<Vec<_>>(), by_name(&vm.output), "in name order");
    assert_eq!((by_name(&vm.output), vm.exit), (by_name(&host.output), host.exit), "VM vs. host");
}

/// Files from the image changed in place (copyup.rs), as on the host; and
/// one opened to write, read, and mapped shared, then truncated to nothing
/// (a shell's `> file`), takes no frames, one cut to 5000 bytes two, and a
/// page of one, mapped shared and made writable by `mprotect`, written,
/// one: a file is copied at its first change, and then only what a
/// truncate keeps. Counted by the trace's frames at getppid's lines, in its
/// debug build.
#[test]
fn copyup() {
    assert_same_as_host(&program("copyup"));
    if !cfg!(debug_assertions) {
        return;
    }
    let (out, log) = vm_trace(&image(&program("copyup")), &["/prog", "frames"]);
    assert_eq!(out.exit, Exit::Code(0), "{log}");
    let marked = log.lines().filter(|l| l.split(' ').nth(2) == Some("110")); // getppid
    let frames = marked.map(|l| {
        let count = l.split(" frames ").nth(1).unwrap().split(' ').next().unwrap();
        count.parse::<u64>().unwrap()
    });
    let [start, read, emptied, cut, warm, written] = frames.collect::<Vec<_>>()[..] else {
        panic!("{log}")
    };
    let taken = (read - start, emptied - read, cut - emptied, written - warm);
    assert_eq!(taken, (0, 0, 2, 1), "frames taken: read, emptied, cut, written");
}

/// An image with its own /dev/shm, an absolute symlink, boots and runs:
/// our layer's /dev hides it (`import::ours`).
#[test]
fn boots_with_its_own_dev_shm() {
    let bytes = fs::read(program("regs")).unwrap();
    let files = [
        ("prog", Content::File(&bytes, 0o755)),
        ("dev/shm", Content::Symlink("/tmp")),
        ("tmp/README", Content::File(b"tmp\n", 0o644)),
    ];
    let out = vm(&image_of("dev-symlink", &files), &["/prog"]);
    assert_eq!(out.exit, Exit::Code(0), "{out:?}");
}

/// Run `cmd` on the host, its stdin an empty pipe. Its stderr is a pipe,
/// whatever the test's is (a socket, a log file, closed): files.rs opens
/// /dev/stderr, which on Linux is fd 2's file opened again. It dumps no
/// core: avx, badptr, and signals end children with faults, and the
/// host's dumper (systemd-coredump) took 1-3 s for each, most of their
/// run; they print a status without its core bit. The limit is 1 byte,
/// not 0: a core_pattern that pipes to a dumper, as systemd's does, is
/// skipped at 1 only (core(5)).
fn native(cmd: &mut Command) -> Outcome {
    use std::os::unix::process::CommandExt;
    let no_core = || {
        let one_byte = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
        match unsafe { libc::setrlimit(libc::RLIMIT_CORE, &one_byte) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    let _beside = FDS.read().unwrap_or_else(PoisonError::into_inner);
    let cmd = unsafe { cmd.pre_exec(no_core) };
    let cmd = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Its stdin closed at once, by wait_with_output.
    let result = cmd.spawn().unwrap().wait_with_output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome { output: String::from_utf8_lossy(&result.stdout).into(), exit: Exit::Code(code as u8) }
}
