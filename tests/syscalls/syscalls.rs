//! Runs the test programs (tests/syscalls/programs/src/bin/, built for their own
//! target: `picobox_tests::guest`) in the VM, against what they give natively.
//!
//! In the VM, a program runs as /prog on an image that also holds FIXTURE
//! under /; natively, it runs in a directory holding FIXTURE. Programs use
//! relative paths, so both see the same files.

use picobox_host::journal::{Header, Record};
use picobox_host::{Exit, Input, Layer, Live, Source, Tracing};
use picobox_tests::{BUILD, Captured, Content, Outcome, image_of, replay, run_on, test_run};
use picobox_tests::{vm, vm_console, vm_instructions, vm_trace};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use std::{fs, os::unix};

/// Path of a test program, e.g. `program("files")`.
fn program(name: &str) -> String {
    picobox_tests::guest(name).to_str().unwrap().to_owned()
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
    // dirs.rs's: a directory to move away from its parent, with one under it.
    ("moving/dir/sub/f", Content::File(b"f\n", 0o644)),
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
    vm(image(program), &[&["/prog"], args].concat())
}

/// An image with `program` as /prog and FIXTURE.
fn image(program: &str) -> &'static [Layer] {
    image_named(program, program.rsplit('/').next().unwrap())
}

/// `image`, under `name`: built once a process, then shared, so tests of
/// one program running at once never write its files while another maps
/// them (an mmap of a file another build has just truncated is EINVAL).
fn image_named(program: &str, name: &str) -> &'static [Layer] {
    static BUILT: Mutex<BTreeMap<String, &'static OnceLock<Vec<Layer>>>> =
        Mutex::new(BTreeMap::new());
    let once = {
        let mut built = BUILT.lock().unwrap();
        *built.entry(name.into()).or_insert_with(|| Box::leak(Box::default()))
    };
    once.get_or_init(|| {
        let bytes = fs::read(program).unwrap();
        let mut files = vec![("prog", Content::File(&bytes, 0o755))];
        files.extend(FIXTURE.iter().copied());
        image_of(name, &files)
    })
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

/// What `program` gives natively, as syscalls/expected/<name>.out keeps it
/// (its exit's line, then its output), so the tests run nothing on the
/// host beside the VMs, but epoll and inet against live servers (neither
/// depends on the fd table's size, as select.rs does).
fn expected(program: &str) -> Outcome {
    let name = program.rsplit('/').next().unwrap();
    let kept = fs::read_to_string(Path::new(EXPECTED).join(format!("{name}.out")));
    let kept = kept.unwrap_or_else(|e| panic!("{program}: {e} (see expected_is_the_hosts)"));
    let (exit, output) = kept.split_once('\n').unwrap();
    let code = exit.strip_prefix("exit ").unwrap().parse().unwrap();
    Outcome { output: output.into(), exit: Exit::Code(code) }
}

const EXPECTED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/syscalls/expected");

/// The expected outputs are still the host's: each program, run natively
/// now, gives its file's, but for the order of its listings (`by_name`:
/// the host's file system's) and, on a 5-level host, the lines of the
/// end of 4-level paging's user space (`comparable`). `./test.sh host`, in test.sh's full run; a
/// binary of its own, so no VM's fds are beside the native runs
/// (manychannels' 16,000 made select.rs's fd table that large). With
/// PBOX_BLESS=1 it writes the files instead (a new program's: an empty
/// file first).
#[test]
#[ignore]
fn expected_is_the_hosts() {
    let bless = std::env::var_os("PBOX_BLESS").is_some();
    for file in fs::read_dir(EXPECTED).unwrap() {
        let path = file.unwrap().path();
        let program = program(path.file_stem().unwrap().to_str().unwrap());
        let now = run_natively(&program);
        if bless {
            let Exit::Code(code) = now.exit else { unreachable!("native() gives a code") };
            fs::write(&path, format!("exit {code}\n{}", now.output)).unwrap();
            continue;
        }
        let kept = expected(&program);
        let kept = (by_name(&comparable(&kept.output)), kept.exit);
        let now = (by_name(&comparable(&now.output)), now.exit);
        assert_eq!(kept, now, "{program}: expected vs. host");
    }
}

/// `output`, but on a host with 5-level paging without the lines of an
/// address at or past 1 << 47 - 4096, the end of 4-level paging's user
/// space, which 5-level's goes on past: mmap's MAP_FIXED page at
/// 0x7ffffffff000 maps there, and tls's base at 1 << 47 is no EPERM. The
/// kept files are 4-level Linux's, as the guest is.
fn comparable(output: &str) -> String {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap();
    let flags = cpuinfo.lines().find(|l| l.starts_with("flags")).unwrap();
    let la57 = flags.split_whitespace().any(|f| f == "la57");
    let last_page = |l: &&str| l.starts_with("the last page: mapped ");
    let tls_base = |l: &&str| l.starts_with("0x100") && l.contains(" outside: ");
    let four_level_only = |l: &&str| la57 && (last_page(l) || tls_base(l));
    output.lines().filter(|l| !four_level_only(l)).map(|l| format!("{l}\n")).collect()
}

/// The program must behave in the VM exactly as it does natively.
/// No fault is absorbed in it (`mm::absorbing` logs a syscall's first page), but in those that
/// pass bad pointers on purpose: badptr, and mmap's Chromium probe.
fn assert_same_as_host(program: &str) {
    let env = [&format!("PATH={}", picobox_host::oci::DEFAULT_PATH)[..]];
    let (vm, log) = vm_console(image(program), &["/prog"], &env, "/", None);
    assert_eq!(vm, expected(program), "{program}: VM vs. host");
    let absorbed = log.contains("absorbed: ");
    let on_purpose = program.ends_with("/badptr") || program.ends_with("/mmap");
    assert_eq!(absorbed, on_purpose, "{program}'s log:\n{log}");
    // badptr's two reads of 512 GiB into a gap (at 1 << 44), of /dev/zero
    // and of a hole, are EFAULT, each its first fault logged.
    let huge = log.matches("fault at 0x1000000").count();
    assert_eq!(huge, 2 * program.ends_with("/badptr") as usize, "{program}'s log:\n{log}");
}

#[test]
fn enosys() {
    assert_same_as_host(&program("enosys"));
    // Called twice, logged once.
    let (_, log) = vm_console(image(&program("enosys")), &["/prog"], &[], "/", None);
    assert_eq!(log.matches("missing syscall 999").count(), 1, "{log}");
    assert_eq!(log.matches("missing /proc/no-such-file").count(), 1, "{log}");
    // An option not taken, set twice: logged once; one programs work
    // without (SO_REUSEADDR, 2), not at all.
    assert_eq!(log.matches("missing setsockopt(1, 13)\n").count(), 1, "{log}");
    assert!(!log.contains("missing setsockopt(1, 2)\n"), "{log}");
    // Past the 256 the kernel remembers, each is logged still.
    for nr in 1000..1257 {
        assert!(log.contains(&format!("missing syscall {nr}\n")), "syscall {nr}: {log}");
    }
    // Each line says only what isn't there: the error is the code's.
    for line in [
        "missing /dev/no-such-device",
        "missing socket(17, 3, 0)",
        "missing socket(2, 1, 1)",
        "missing ioctl 0x8927 on a socket",
        "missing ioctl 0xc020660b",
        "missing socketpair(2, 1)",
        "missing a datagram socket's bind (datagrams to it are lost)",
        "missing fallocate",
        "missing arch_prctl 0x9999",
        "missing arch_prctl 0x9998",
        "missing futex op 99",
        "missing a futex bitset 0x1 (taken as any)",
        "missing lseek's whence 99",
        "missing fcntl 9999",
        "missing fcntl 36", // F_OFD_GETLK
        "missing getpgid of a pid not a process (or a thread)",
        "missing prctl 47",
        "missing prctl 2", // PR_GET_PDEATHSIG
        "missing renameat2's flags 0x2",
        "missing faccessat2's flags 0x100", // AT_SYMLINK_NOFOLLOW
        "missing mknod of a device or a socket",
        "missing syscall 197", // removexattr
        "missing syscall 284", // eventfd
        "missing ptrace 2",    // PTRACE_PEEKDATA
        "missing rseq",
        "missing set_robust_list",
        "missing supplementary groups (not kept)",
        "missing CLONE_FILES for a new process",
        "missing clone3's set_tid",
        "missing clone3 flags 0x200000000", // CLONE_INTO_CGROUP
        "missing clone flags 0x20000",      // CLONE_NEWNS
        "missing clone flags 0x1000",       // CLONE_PIDFD
        "missing a child's exit signal 0 (SIGCHLD sent)",
        "missing mremap flags 0x4",             // MREMAP_DONTUNMAP
        "missing setsockopt(1, 20)",            // SO_RCVTIMEO
        "missing setsockopt(1, 21)",            // SO_SNDTIMEO
        "missing getsockopt(6, 2)",             // TCP_MAXSEG, never set
        "missing prlimit64 setting resource 4", // RLIMIT_CORE
        "missing int 0x80 from 64-bit code (SIGSEGV)",
    ] {
        assert!(log.lines().any(|l| l == line), "{line}: {log}");
    }
    assert!(!log.contains("faccessat2's flags 0x200"), "AT_EACCESS: {log}");
}

/// elfbounds.rs's executables that Linux won't map (a segment in the
/// kernel's half, an end that overflows, an interpreter larger than the
/// address space, a file of another type, another machine's, a shared
/// object whose program headers' address passes 2^64) end as on the host,
/// as a big-endian one runs as there; most were a kernel panic once.
#[test]
fn elfbounds() {
    assert_same_as_host(&program("elfbounds"));
}

/// reaped.rs's children of a parent ignoring SIGCHLD are reaped as on the
/// host, and the stop signals it sends, ignored, are logged.
#[test]
fn reaped() {
    assert_same_as_host(&program("reaped"));
    let (_, log) = vm_console(image(&program("reaped")), &["/prog"], &[], "/", None);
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
    let (out, log) = vm_trace(image(&program(name)), &["/prog"]);
    assert_eq!(out.exit, Exit::Code(0), "{log}");
    let marker = |l: &str| l.split(' ').nth(3) == Some("getppid");
    let lines: Vec<&str> = log.lines().filter(|l| l.contains(" = ")).collect();
    let marks: Vec<usize> = (0..lines.len()).filter(|&i| marker(lines[i])).collect();
    Some(lines[marks[0]..=marks[1]].iter().map(|l| l.to_string()).collect())
}

/// Tracing from outside changes nothing the guest sees: signals.rs (its trap
/// flag's #DB among them, which the VMM gives back to the guest while the
/// probes are armed) is recorded once plain and once traced, and the two
/// journals are the same bytes, the outputs too; the trace has a line for
/// each of its syscalls.
#[test]
fn a_trace_changes_nothing() {
    let image = image(&program("signals"));
    let header =
        Header { image: String::new(), run: test_run(&["/prog"], &[], "/"), counter: None };
    let record = |traced: bool| {
        let mut journal = Vec::new();
        let mut record =
            Record::new(Live::new(Captured::default()), &mut journal, &header).unwrap();
        let mut vm = picobox_host::boot(image, &header.run, false).unwrap();
        let mut trace = Vec::new();
        let ran = if traced {
            picobox_host::run_with(&mut vm, &mut record, Some((Tracing::Lines, &mut trace)), None)
        } else {
            picobox_host::run(&mut vm, &mut record)
        };
        let picobox_host::Ran::Exited(exit) = ran.unwrap() else { panic!("paused") };
        let output = record.finish().unwrap().source.output;
        (journal, output, exit, String::from_utf8(trace).unwrap())
    };
    let (plain, traced) = (record(false), record(true));
    assert_eq!((&plain.0, &plain.1, &plain.2), (&traced.0, &traced.1, &traced.2));
    let lines: Vec<&str> = traced.3.lines().collect();
    assert!(lines.len() > 100, "{}", traced.3);
    assert!(lines.iter().all(|l| l.contains(" = ")), "{}", traced.3);
}

/// A panic's report says where the guest is: stopped at `handle_syscall`
/// (a probe there), its registers (the rip that address), the rip named
/// as that function by pbox's own symbols, and the stack's top word (the
/// return address into `syscall_entry`).
#[test]
fn a_report_names_where_the_kernel_is() {
    let image = image(&program("hot"));
    let mut vm = picobox_host::boot(image, &test_run(&["/prog"], &[], "/"), false).unwrap();
    picobox_host::profile::probe(&vm, &[picobox_host::profile::HANDLE_SYSCALL]).unwrap();
    let mut host = Live::new(Captured::default());
    let at = picobox_host::profile::HANDLE_SYSCALL;
    assert_eq!(vm.run(&mut host).unwrap(), picobox_host::Ran::Probe(at));
    let report = picobox_host::profile::report(&vm).unwrap();
    assert!(report.contains(&format!("rip: {at:#x},")), "{report}");
    let named = format!("rip {at:#x} is in picobox_kernel::handle_syscall\n");
    assert!(report.contains(&named), "{report}");
    assert!(report.ends_with(" is in picobox_kernel::arch::syscall_entry\n"), "{report}");
}

/// A trace's line shows the result of its own thread's syscall, when the
/// kernel switches threads in it: pingpong.rs's two threads block on their
/// pipes in turn (fds 3 to 6: the main thread writes 3 bytes to 4 and reads
/// 5 from 5, the other reads 3 from 3 and writes 5 to 6), so each read
/// and write shows its own count, or "wait". Without the probe where the
/// kernel switches (`sched::reschedule`, kept out of line for it), a
/// blocked read's line took the next thread's result.
#[test]
fn a_trace_follows_thread_switches() {
    let (out, trace) = vm_trace(image(&program("pingpong")), &["/prog"]);
    assert_eq!(out.exit, Exit::Code(0), "{trace}");
    // Lines: position, time, thread, name, three arguments, "=", the result.
    let lines = trace.lines().map(|l| l.split(' ').collect::<Vec<_>>());
    let pipes = lines.filter(|w| w.len() > 8 && w[7] == "=" && ["read", "write"].contains(&w[3]));
    let pipes: Vec<Vec<&str>> =
        pipes.filter(|w| ["0x3", "0x4", "0x5", "0x6"].contains(&w[4])).collect();
    let count = |fd: &str| if ["0x3", "0x4"].contains(&fd) { "0x3" } else { "0x5" };
    let blocked = |w: &Vec<&str>| w[3] == "read" && w[8] == "wait";
    let wrong: Vec<&Vec<&str>> =
        pipes.iter().filter(|w| w[8] != count(w[4]) && !blocked(w)).collect();
    assert!(wrong.is_empty(), "results not their thread's: {wrong:?}\n{trace}");
    let main_thread = |w: &&Vec<&str>| ["0x4", "0x5"].contains(&w[4]);
    let (main, other): (Vec<_>, Vec<_>) = pipes.iter().partition(main_thread);
    assert!(main.iter().all(|w| w[2] == main[0][2]) && other.iter().all(|w| w[2] == other[0][2]));
    assert_ne!(main[0][2], other[0][2]);
    let switches = pipes.windows(2).filter(|p| p[0][2] != p[1][2]).count();
    let waits = pipes.iter().filter(|w| w[8] == "wait").count();
    assert!(switches >= 20 && waits >= 20, "{switches} switches, {waits} waits:\n{trace}");
    // The lines' time is the kernel's clock, read where its symbol is: it
    // only moves on, and moves.
    let times: Vec<u64> = pipes.iter().map(|w| w[1].parse().unwrap()).collect();
    let rising = times.windows(2).all(|t| t[0] <= t[1]);
    assert!(rising && times[0] < times[times.len() - 1], "{times:?}");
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
    // A line: position, time, tid, name, three arguments, "=", the result.
    let fields = lines.iter().map(|l| l.split(' ').collect::<Vec<_>>());
    let others = fields.filter(|f| f[2] != "0");
    let tries: Vec<String> = others.map(|f| format!("{} {} {}", f[2], f[3], f[8])).collect();
    // tid, then ppoll or futex, and its result.
    let expected = ["1 ppoll 0x0", "1 futex wait", "2 futex -110", "2 futex wait"];
    assert_eq!(tries, expected, "{lines:#?}");
}

/// Threads with one deadline wake in one order, their slots', the run's as
/// the replay's (`run_in_vm` compares them), and a deadline gone with its
/// wait wakes nothing: deadlines.rs's four sleepers, and its poller's
/// second poll, tried only to wait and at its time though the first's
/// deadline passed between (each try in the trace, in debug). In the VM
/// only: the order is the run's.
#[test]
fn deadlines_wake_in_order_and_once() {
    let out = run_in_vm(&program("deadlines"));
    let expected = "woke 0123, polls [1, 0]\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
    if !cfg!(debug_assertions) {
        return;
    }
    let (_, trace) = vm_trace(image(&program("deadlines")), &["/prog"]);
    // A line: position, time, tid, name, three arguments, "=", the result.
    let tries = |name: &str| -> Vec<String> {
        let lines = trace.lines().map(|l| l.split(' ').collect::<Vec<_>>());
        lines.filter(|f| f.len() > 8 && f[3] == name).map(|f| f[8].to_owned()).collect()
    };
    assert_eq!(tries("ppoll"), ["wait", "0x1", "wait", "0x0"], "{trace}");
    // Each sleeper's: to wait, then at its time; the four interleaved.
    let mut sleeps = tries("clock_nanosleep");
    sleeps.sort();
    assert_eq!(sleeps, [["0x0"; 4], ["wait"; 4]].concat(), "{trace}");
}

/// A wait is woken by its own event and no other: unrelated.rs's epoll_wait
/// on a listener and accept on another, each tried once more, only when
/// connected to, not at a child's exit, a thread's exit, or another
/// process's signal (each woke every blocked thread once).
#[test]
fn a_wait_wakes_for_its_own_event() {
    let Some(lines) = marked("unrelated") else { return };
    let fields = lines.iter().map(|l| l.split(' ').collect::<Vec<_>>());
    let waiters = fields.filter(|f| ["1", "2"].contains(&f[2]));
    let tries: Vec<String> = waiters.map(|f| format!("{} {} {}", f[2], f[3], f[8])).collect();
    // tid, then epoll_pwait or accept4, and its result; then each parks
    // on a futex.
    let expected = ["1 epoll_pwait 0x1", "1 futex wait", "2 accept4 0x8", "2 futex wait"];
    assert_eq!(tries, expected, "{lines:#?}");
}

/// An alarm due fires at the first syscall past it, even in a run of
/// syscalls that never block, where the exit path tests what is due
/// itself (`sched::syscall_done`): alarmdue.rs's 100 us alarm, then
/// clock reads, each a syscall of `time::CHARGE` (10 us), until its handler's getpid: 10.
#[test]
fn an_alarm_fires_when_due() {
    let Some(lines) = marked("alarmdue") else { return };
    let name = |l: &String| l.split(' ').nth(3).unwrap().to_owned();
    let from = lines.iter().position(|l| name(l) == "setitimer").unwrap();
    let to = lines.iter().position(|l| name(l) == "getpid").unwrap(); // in the handler
    let reads = lines[from..to].iter().filter(|l| name(l) == "clock_gettime").count();
    assert_eq!(reads, 10, "{lines:#?}");
}

/// A yield with nothing else to run lets 1 ms of virtual time pass, not
/// up to the next deadline: yields.rs yields about 2,000 times under a 2 s
/// alarm (stress-ng's link stressor made one bogo-op under its one-day
/// alarm when a lone yield jumped to it).
#[test]
fn a_lone_yield_lets_a_millisecond_pass() {
    let out = run_in_vm(&program("yields"));
    let yields: u64 = out.output.trim().parse().unwrap();
    assert!((1_900..=2_100).contains(&yields), "{yields} yields before the alarm");
}

/// A change wakes the threads waiting on what changed, not every blocked
/// one (the wake mask): wakes.rs's one pipe write, and one pipe's write
/// end closed, each make one of its four blocked readers read again, and
/// its sleeper, beside a thread changing a pipe of its own, tries twice,
/// to sleep and at its time.
#[test]
fn a_change_wakes_its_waiters() {
    let Some(lines) = marked("wakes") else { return };
    let tries = |name: &str| {
        let others = lines.iter().filter(|l| l.split(' ').nth(2) != Some("0"));
        others.filter(|l| l.split(' ').nth(3) == Some(name)).count()
    };
    assert_eq!((tries("read"), tries("nanosleep")), (2, 2), "{lines:#?}");
}

/// What a try found not ready is forgotten once the try is over, run
/// again (`signal::deliver` resets it) or ended (`sched::syscall_done`):
/// staleawait.rs's epoll_wait and two polls, each waking only for what
/// it waits on.
#[test]
fn a_try_over_forgets_its_waits() {
    let Some(lines) = marked("staleawait") else { return };
    let others = lines.iter().filter(|l| l.split(' ').nth(2) != Some("0"));
    let waits = others.filter(|l| matches!(l.split(' ').nth(3), Some("epoll_wait" | "poll")));
    let waits = waits.count();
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

/// The scratch frame an absorbed fault maps is the kernel's for good, so
/// it comes from the end of RAM whose frames outlive programs: a program
/// that frees a page and then has a fault absorbed there leaves as many 2 MiB
/// pages all free (abi's `FREE_COUNTS`, what the host takes back) as one
/// whose write had none.
#[test]
fn the_scratch_page_holds_no_programs_page() {
    use picobox_abi::{FREE_COUNT_BYTES, FREE_COUNTS, HUGE_PAGE_FRAMES, HUGE_PAGE_SIZE};
    // The 2 MiB pages all free after a run, what it wrote (the absorbed
    // write's byte the scratch page's zero), and whether a fault was
    // absorbed.
    let all_free = |args: &[&str]| {
        let run = test_run(&[&["/prog"], args].concat(), &[], "/");
        let mut vm = picobox_host::boot(image(&program("freedfault")), &run, true).unwrap();
        let mut host = Live::new(Captured::default());
        let ran = picobox_host::run(&mut vm, &mut host).unwrap();
        assert_eq!(picobox_tests::exited(ran), Exit::Code(0));
        let len = (picobox_host::RAM_SIZE / HUGE_PAGE_SIZE * FREE_COUNT_BYTES) as usize;
        let bytes = &vm.guest_memory()[FREE_COUNTS.0 as usize..][..len];
        let (counts, _) = bytes.as_chunks::<2>();
        let free = counts.iter().filter(|&&c| u16::from_le_bytes(c) == HUGE_PAGE_FRAMES);
        let absorbed = String::from_utf8_lossy(&host.source.console).contains("absorbed: ");
        (free.count(), host.source.output, absorbed)
    };
    let (without, written, absorbed) = all_free(&[]);
    assert_eq!((written.as_slice(), absorbed, without > 0), (&b"x"[..], false, true));
    assert_eq!(all_free(&["fault"]), (without, vec![0], true));
}

/// A fault absorbed while the kernel copies a program's bytes into the
/// hypercall buffer (a write to stdout) is logged as the syscall returns,
/// not through that buffer in the middle of the copy: the run goes on.
/// And a write from a buffer into a gap writes the chunk it copied, the
/// gap as zeros, then is EFAULT, where Linux writes none (a known difference from Linux); a
/// huge one stops there, not sending every page of the gap as zeros.
#[test]
fn a_fault_absorbed_mid_copy_out() {
    // An image of its own: badptr's test makes one of that name at once.
    let bytes = fs::read(program("badptr")).unwrap();
    let image = image_of("badptr-in-vm", &[("prog", Content::File(&bytes, 0o755))]);
    let (out, log) = vm_console(&image, &["/prog", "in-vm"], &[], "/", None);
    assert_eq!(out.exit, Exit::Code(0), "{log}");
    assert!(out.output.len() < 1 << 20, "{} bytes out", out.output.len());
    let first = "stdout from a buffer into a gap: EFAULT true\n\
        a pipe from a buffer into a gap: EFAULT true, it holds 5000\n";
    let last = "\nstdout of 256 MiB from a buffer into a gap: EFAULT true\n";
    let (before, _) = out.output.rsplit_once(last).expect("the huge write's line");
    // Between them, one SEND of zeros (the mapped page's, then the gap's).
    let zeros = before.trim_end_matches('\0');
    assert!(zeros.ends_with(first), "{out:?}");
    let send = picobox_abi::MAX_SEND;
    assert_eq!(before.len() - zeros.len(), send, "{out:?}");
    assert_eq!(log.matches("absorbed: syscall 1's fault").count(), 3, "{log}");
}

/// A walk through /proc/self/fd/N of an object takes no inode number from
/// the files made after it: their numbers are as without it.
#[test]
fn an_object_walk_takes_no_inode_number() {
    // An image of its own: files's test makes one of that name at once.
    let bytes = fs::read(program("files")).unwrap();
    let image = image_of("files-inodes", &[("prog", Content::File(&bytes, 0o755))]);
    let out = vm(&image, &["/prog", "inodes"]);
    assert_eq!(out.output, "a pipe's /proc/self/fd/N takes 0 more\n", "{out:?}");
}

/// mincore over 96 TiB of mappings into a page is EFAULT at once (mmap's
/// own run checks it against the host): it had looked up each page's
/// mapping, then gone on writing past the vector, each page's fault
/// absorbed, for minutes; now some 28,000 guest instructions (counted,
/// not timed: the same however loaded the host).
#[test]
fn mincore_over_a_huge_range_is_quick() {
    // An image of its own: mmap's test makes one of that name at once.
    let bytes = fs::read(program("mmap")).unwrap();
    let image = image_of("mmap-mincore", &[("prog", Content::File(&bytes, 0o755))]);
    let (out, instructions) = vm_instructions(&image, &["/prog", "mincore"]);
    assert_eq!(out.output, "mincore over 96 TiB into a page: EFAULT true\n", "{out:?}");
    assert!(instructions < 10_000_000, "{instructions} guest instructions");
}

/// A pipe's, a socket's, and a master's numbers are their own, not where
/// the kernel's heap put them: the same after more of it was used (so a
/// journal doesn't depend on the heap's layout, and no kernel address
/// shows).
#[test]
fn an_objects_number_is_not_its_address() {
    // An image of its own: files's test makes one of that name at once.
    let bytes = fs::read(program("files")).unwrap();
    let image = image_of("files-objects", &[("prog", Content::File(&bytes, 0o755))]);
    let few = vm(&image, &["/prog", "objects", "0"]);
    let many = vm(&image, &["/prog", "objects", "300"]);
    assert_eq!(few, many);
}

/// sync answers 0 (stress-ng's io): VM only, as the host's waits for all
/// of the host's dirty pages (the files tier hung 300 s on it under load).
#[test]
fn sync_answers_zero() {
    let bytes = fs::read(program("files")).unwrap();
    let image = image_of("files-sync", &[("prog", Content::File(&bytes, 0o755))]);
    let out = vm(&image, &["/prog", "sync"]);
    assert_eq!(out.output, "sync 0\n", "{out:?}");
}

/// statx's NODUMP marks what is the image's unchanged: VM only, as
/// a host's files lack it.
#[test]
fn nodump_marks_the_unchanged() {
    let out = run_in_vm(&program("nodump"));
    let want = "an image file: nodump
one held open: nodump
removed while held: -
written: -
chmodded: -
made: -
an image directory: nodump
an image directory held open: nodump
a directory with a file made in it: -
a directory with a file removed: -
an image symlink: nodump
its target: nodump
";
    assert_eq!(out.output, want, "{out:?}");
}

/// eth0's answers to ifconf.rs's device ioctls, as a container on Docker's
/// network has them (its own run compares lo's with the host's): the
/// guest's address, its /16's netmask and broadcast address, index 2,
/// and flags up, broadcast, running, multicast.
#[test]
fn eth0_is_the_containers() {
    let out = run_in_vm_with(&program("ifconf"), &["eth0"]);
    let want = "sized: whole ifreqs true, at least two true
listed: the size true
first: lo
eth0: family 2, port 0, [172, 17, 0, 2], the rest zeros true
60 bytes: 40, 60 untouched, first lo
-1 bytes: 0
flags: 0, 0x1043, 32 untouched
broadcast: 0, (2, 0, [172, 17, 255, 255]), 18 untouched
netmask: 0, (2, 0, [255, 255, 0, 0]), 18 untouched
index: 0, 2, 30 untouched
an unknown name: ENODEV true
";
    assert_eq!(out.output, want, "{out:?}");
}

/// Our layer's /proc/stat and sysfs's CPU lists (xfce4-about's libgtop
/// and lscpu): btime fixed at 2026-01-01, and one CPU. procstat's own
/// run checks the lines' form against the host.
#[test]
fn proc_stat_and_cpus_are_fixed() {
    let out = run_in_vm_with(&program("procstat"), &["fixed"]);
    let want = "btime 1767225600
/sys/devices/system/cpu/possible: \"0\\n\"
/sys/devices/system/cpu/present: \"0\\n\"
/sys/devices/system/cpu/online: \"0\\n\"
";
    assert_eq!(out.output, want, "{out:?}");
}

/// pid 1 ends too, killed by SIGILL (exit 132): signals.rs has the rest.
#[test]
fn undefined_instruction_ends_the_program() {
    assert_eq!(run_in_vm(&program("udf")).exit, Exit::Code(132));
}

/// Under --preempt (a VM counting its branches) a thread that spins
/// without a syscall is stopped by the watchdog, and the thread beside it
/// runs: spinner.rs sees its flag set before its tries run out. Where it
/// was preempted is in the journal, and its replays land there: the same
/// output each time, every preemption taken.
#[test]
fn a_spinner_is_preempted_with_preempt_and_replays() {
    let image = image(&program("spinner"));
    let Ok(event) = picobox_host::preempt::event() else {
        return eprintln!("no conditional-branch event known for this CPU: not run");
    };
    let run = test_run(&["/prog"], &[], "/");
    let header = Header { image: String::new(), run, counter: Some(event) };
    let mut journal = Vec::new();
    let mut record = Record::new(Live::new(Captured::default()), &mut journal, &header).unwrap();
    let mut vm = picobox_host::boot_counted(image, &header, false).unwrap();
    let exit = picobox_tests::exited(picobox_host::run(&mut vm, &mut record).unwrap());
    let output = String::from_utf8(record.finish().unwrap().source.output).unwrap();
    let ran = "the thread ran while the spinner spun: true\n";
    assert_eq!((output.as_str(), exit), (ran, Exit::Code(0)));
    let (_, events) = picobox_host::journal::parse(&journal).unwrap();
    let preemption =
        |e: &picobox_host::journal::Event| matches!(e, picobox_host::journal::Event::Preemption(_));
    assert!(picobox_host::journal::events(events).any(|e| preemption(&e)));
    for _ in 0..3 {
        let (again, _) = replay(image, &journal, false);
        assert_eq!((again.output.as_str(), again.exit), (ran, Exit::Code(0)));
    }
}

/// A kick that comes as the kernel takes a preemption, before its yield
/// moves the clock (a host slow to run the vCPU's thread, the vector
/// taken and the watchdog's wait out again), leaves the preemption to be
/// settled back in user mode: the switch the kernel then makes is in the
/// journal, and the replay makes it too. Settled at the kick, it read as
/// no yield and was dropped, and a replay ran on in the thread the run
/// had left (spinner.rs: no preemption journaled, though the thread ran).
#[test]
fn a_kick_in_the_kernels_handler_leaves_the_preemption_to_settle() {
    let image = image(&program("spinner"));
    let Ok(event) = picobox_host::preempt::event() else {
        return eprintln!("no conditional-branch event known for this CPU: not run");
    };
    let run = test_run(&["/prog"], &[], "/");
    let header = Header { image: String::new(), run, counter: Some(event) };
    let mut journal = Vec::new();
    let record = Record::new(Live::new(Captured::default()), &mut journal, &header).unwrap();
    let still = Some(Duration::from_millis(50));
    let mut host =
        Settled { host: record, raised: 0, yielded: 0, clock: None, still, in_handler: true };
    let mut vm = picobox_host::boot_counted(image, &header, false).unwrap();
    let exit = picobox_tests::exited(picobox_host::run(&mut vm, &mut host).unwrap());
    let output = String::from_utf8(host.host.finish().unwrap().source.output).unwrap();
    let ran = "the thread ran while the spinner spun: true\n";
    assert_eq!((output.as_str(), exit), (ran, Exit::Code(0)));
    let (_, events) = picobox_host::journal::parse(&journal).unwrap();
    let preemption =
        |e: &picobox_host::journal::Event| matches!(e, picobox_host::journal::Event::Preemption(_));
    let preemptions = picobox_host::journal::events(events).filter(preemption).count();
    assert!(preemptions > 0, "the thread ran, but no preemption was journaled");
    let (again, _) = replay(image, &journal, false);
    assert_eq!((again.output.as_str(), again.exit), (ran, Exit::Code(0)));
}

/// A lone thread computing without a syscall is preempted under
/// --preempt, but with nothing else to run and none waiting on time the
/// kernel goes on at once, writing nothing the program can see: its
/// result and the time it read are those of a run without (lone.rs),
/// and its journal holds no preemption.
#[test]
fn a_lone_thread_preempted_sees_nothing_and_journals_nothing() {
    let Some((out, raised, yielded, preemptions)) = under_preempt("lone") else { return };
    assert!(raised > 0, "never preempted");
    assert_eq!((yielded, preemptions), (0, 0));
    let without = run_in_vm(&program("lone"));
    assert_eq!(out, without);
}

/// The watchdog stops only a program whose clock stands still: one
/// timing on rdtsc (tscspin.rs) or making syscalls the kernel answers
/// itself for seconds (getpids.rs) moves it, and is never preempted.
#[test]
fn a_program_moving_the_clock_isnt_preempted() {
    for program in ["tscspin", "getpids"] {
        let Some((_, raised, _, _)) = under_preempt(program) else { return };
        assert_eq!(raised, 0, "{program}");
    }
}

/// A preemption that stops a `rep movsb` partway (repspin.rs's copies,
/// 64 KiB each, nearly all its time) replays exactly: the replay's
/// breakpoint finds the instruction's start at the stop's count, and
/// steps its iterations to the stop's registers. Three replays, each
/// the run's output.
#[test]
fn a_preemption_partway_through_a_rep_replays() {
    let image = image(&program("repspin"));
    let Ok(event) = picobox_host::preempt::event() else {
        return eprintln!("no conditional-branch event known for this CPU: not run");
    };
    let run = test_run(&["/prog"], &[], "/");
    let header = Header { image: String::new(), run, counter: Some(event) };
    let mut journal = Vec::new();
    let mut record = Record::new(Live::new(Captured::default()), &mut journal, &header).unwrap();
    let mut vm = picobox_host::boot_counted(image, &header, false).unwrap();
    let exit = picobox_tests::exited(picobox_host::run(&mut vm, &mut record).unwrap());
    let output = String::from_utf8(record.finish().unwrap().source.output).unwrap();
    assert_eq!((output.as_str(), exit), ("copied 917504\n", Exit::Code(0)));
    const LEN: u64 = 64 << 10; // repspin.rs's copy
    const RCX: usize = 4;
    let (_, events) = picobox_host::journal::parse(&journal).unwrap();
    let stops: Vec<_> = picobox_host::journal::events(events)
        .filter_map(|e| match e {
            picobox_host::journal::Event::Preemption(stop) => Some(stop),
            _ => None,
        })
        .collect();
    let partway = stops.iter().filter(|stop| (1..LEN).contains(&stop.regs[RCX])).count();
    eprintln!("{} preemptions, {partway} partway through a rep movsb", stops.len());
    assert!(partway > 0, "no stop partway through a copy");
    for _ in 0..3 {
        let (again, _) = replay(image, &journal, false);
        assert_eq!((&again.output, again.exit), (&output, Exit::Code(0)));
    }
}

/// A program computing for less than the watchdog's second (brief.rs)
/// is never stopped. In release alone: brief.rs built for debug computes
/// for seconds. The second is wall time, so a host loaded enough to
/// stretch its quarter second past one (16 loops on its cores did) stops
/// it rightly: the check holds for a run that took less.
#[test]
#[cfg_attr(debug_assertions, ignore = "brief.rs in release")]
fn a_brief_computation_isnt_preempted() {
    let started = std::time::Instant::now();
    let Some((_, raised, _, _)) = under_preempt("brief") else { return };
    let took = started.elapsed();
    if took >= Duration::from_secs(1) {
        return eprintln!("brief.rs took {took:?}, the watchdog's second: not checked");
    }
    assert_eq!(raised, 0, "stopped in {took:?}");
}

/// A spinner beside a thread sleeping 10 s (sleeper.rs): at its first
/// preemption, with nothing else to run, the clock jumps to the sleeper's
/// deadline, and the sleeper wakes while the spinner still spins.
#[test]
fn a_preemption_with_only_a_sleeper_jumps_to_its_deadline() {
    let Some((out, _, yielded, _)) = under_preempt("sleeper") else { return };
    assert!(yielded > 0);
    assert_eq!(out.output, "the sleeper woke while the spinner spun: true\n");
}

/// A preemption partway through a rep whose copy faults its pages in as
/// it goes (repfault.rs, into a fresh mapping) replays exactly: stepping
/// to the stop's registers goes through the kernel's fault handler, which
/// leaves rcx as it was. The watchdog waits 50 ms here, to stop the
/// second of copying often.
#[test]
fn a_preemption_partway_through_a_faulting_rep_replays() {
    let image = image(&program("repfault"));
    let Ok(event) = picobox_host::preempt::event() else {
        return eprintln!("no conditional-branch event known for this CPU: not run");
    };
    let run = test_run(&["/prog"], &[], "/");
    let header = Header { image: String::new(), run, counter: Some(event) };
    let mut journal = Vec::new();
    let record = Record::new(Live::new(Captured::default()), &mut journal, &header).unwrap();
    let still = Some(Duration::from_millis(50));
    let mut host =
        Settled { host: record, raised: 0, yielded: 0, clock: None, still, in_handler: false };
    let mut vm = picobox_host::boot_counted(image, &header, false).unwrap();
    let exit = picobox_tests::exited(picobox_host::run(&mut vm, &mut host).unwrap());
    let output = String::from_utf8(host.host.finish().unwrap().source.output).unwrap();
    assert_eq!((output.as_str(), exit), ("copied 1835008\n", Exit::Code(0)));
    const LEN: u64 = 256 << 10; // repfault.rs's copy
    const RCX: usize = 4;
    let (_, events) = picobox_host::journal::parse(&journal).unwrap();
    let stops: Vec<_> = picobox_host::journal::events(events)
        .filter_map(|e| match e {
            picobox_host::journal::Event::Preemption(stop) => Some(stop),
            _ => None,
        })
        .collect();
    let partway = stops.iter().filter(|stop| (1..LEN).contains(&stop.regs[RCX])).count();
    eprintln!("{} preemptions, {partway} partway through a faulting rep movsb", stops.len());
    assert!(partway > 0, "no stop partway through a copy");
    for _ in 0..3 {
        let (again, _) = replay(image, &journal, false);
        assert_eq!((&again.output, again.exit), (&output, Exit::Code(0)));
    }
}

/// A trace and --preempt both stop the guest at breakpoints: together,
/// refused, not a trace that misses lines.
#[test]
fn a_trace_with_preempt_is_refused() {
    let Ok(event) = picobox_host::preempt::event() else { return };
    let image = image(&program("lone"));
    let header =
        Header { image: String::new(), run: test_run(&["/prog"], &[], "/"), counter: Some(event) };
    let mut vm = picobox_host::boot_counted(image, &header, false).unwrap();
    let mut trace = Vec::new();
    let traced = Some((Tracing::Lines, &mut trace as &mut dyn Write));
    let ran = picobox_host::run_with(&mut vm, &mut Live::new(Captured::default()), traced, None);
    assert_eq!(ran.unwrap_err().to_string(), "--trace with --preempt: not supported");
}

/// `program` recorded under --preempt (None where no branch event is
/// known): its outcome, the preemptions raised and those the kernel
/// yielded at, and the journal's preemption events.
fn under_preempt(program: &str) -> Option<(Outcome, usize, usize, usize)> {
    let image = image(&self::program(program));
    let Ok(event) = picobox_host::preempt::event() else {
        eprintln!("no conditional-branch event known for this CPU: not run");
        return None;
    };
    let run = test_run(&["/prog"], &[], "/");
    let header = Header { image: String::new(), run, counter: Some(event) };
    let mut journal = Vec::new();
    let record = Record::new(Live::new(Captured::default()), &mut journal, &header).unwrap();
    let mut host = Settled {
        host: record,
        raised: 0,
        yielded: 0,
        clock: None,
        still: None,
        in_handler: false,
    };
    let mut vm = picobox_host::boot_counted(image, &header, false).unwrap();
    let exit = picobox_tests::exited(picobox_host::run(&mut vm, &mut host).unwrap());
    let (raised, yielded) = (host.raised, host.yielded);
    let output = String::from_utf8(host.host.finish().unwrap().source.output).unwrap();
    let (_, events) = picobox_host::journal::parse(&journal).unwrap();
    let preemption =
        |e: &picobox_host::journal::Event| matches!(e, picobox_host::journal::Event::Preemption(_));
    let preemptions = picobox_host::journal::events(events).filter(preemption).count();
    Some((Outcome { output, exit }, raised, yielded, preemptions))
}

/// `host`, the preemptions raised and those the kernel yielded at (its
/// clock moved since: `clock`, the last raised one's) counted.
struct Settled<H> {
    host: H,
    raised: usize,
    yielded: usize,
    clock: Option<u64>,
    /// The watchdog's wait, if not its own.
    still: Option<Duration>,
    /// Kick as the kernel takes each preemption (`Preempts::kick_in_handler`).
    in_handler: bool,
}

impl<H: picobox_host::Host> picobox_host::Host for Settled<H> {
    fn output(&mut self, channel: picobox_abi::Channel, bytes: &[u8]) -> io::Result<()> {
        self.host.output(channel, bytes)
    }

    fn respond(
        &mut self,
        call: picobox_abi::Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<(picobox_abi::Response, usize, picobox_host::Then)> {
        self.host.respond(call, data, give_back)
    }
}

impl<H: picobox_host::Preempts> picobox_host::Preempts for Settled<H> {
    fn next_stop(&mut self) -> picobox_host::preempt::Next {
        self.host.next_stop()
    }

    fn preempted(&mut self, stop: &picobox_host::preempt::Stop, clock: u64) -> io::Result<()> {
        self.raised += 1;
        self.clock = Some(clock);
        self.host.preempted(stop, clock)
    }

    fn still(&self) -> Duration {
        self.still.unwrap_or(self.host.still())
    }

    fn kick_in_handler(&self) -> bool {
        self.in_handler
    }

    fn settle(&mut self, clock: u64) -> io::Result<()> {
        let raised = self.clock.take();
        self.yielded += raised.is_some_and(|then| then != clock) as usize;
        self.host.settle(clock)
    }
}

/// A timing loop on rdtsc beside a thread lets it run, without
/// --preempt: an emulated rdtsc counts toward the slice as a syscall does
/// (tscspin.rs). It hung before, the loop's 2^20 reads its own.
#[test]
fn a_timing_loop_on_rdtsc_lets_others_run() {
    let out = run_in_vm(&program("tscspin"));
    let expected = "the thread ran while the timing loop read: true\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// Without it, as before: the spinner keeps the vCPU until its tries run
/// out, and only then does the other thread get a turn.
#[test]
fn a_spinner_keeps_the_vcpu_without_preempt() {
    let out = run_in_vm(&program("spinner"));
    let expected = "the thread ran while the spinner spun: false\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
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

/// An orphan's end wakes pid 1, its new parent, while its old parent's
/// parent lives: orphans.rs's wait4 for any child returns it (its end
/// wakes only its parent, and pid 1 for the orphans it leaves).
#[test]
fn pid_1_reaps_an_orphan_at_once() {
    let out = run_in_vm(&program("orphans"));
    let expected = "reaped an orphan: true, its exit code 3\nA killed by 9\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// A terminal's last end removes only its own /dev/pts/N, and only if
/// the path still leads there: see ptydrop.rs.
#[test]
fn a_terminal_removes_only_its_own_name() {
    let out = run_in_vm(&program("ptydrop"));
    let expected = "/dev/ptmx over a file at its name: EEXIST true\nthe file kept: true\n\
        the master closed, /dev a file: /old/pts/0 kept true, rdev 0\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// /dev/ptmx opened with /dev/pts a link to it is ENOTDIR (20): see
/// ptmxlink.rs.
#[test]
fn ptmx_with_pts_a_link_to_it_is_enotdir() {
    let out = run_in_vm(&program("ptmxlink"));
    let expected = "/dev/ptmx, /dev/pts a link to it: -20\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// A chain of 20,000 socketpairs, each passed inside the next, drops
/// with its last close without overflowing the kernel's stack: see
/// scmchain.rs.
#[test]
fn a_deep_chain_of_passed_sockets_drops() {
    let out = run_in_vm(&program("scmchain"));
    let expected = "passed 20000 of 20000, all closed\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// A terminal's last end closed by close_range, by dup2 over it, or at
/// exec, with /dev/pts a link to /proc/self/fd. The walk its close makes
/// finds the fd closed (see ptyslot.rs).
#[test]
fn an_fd_being_closed_reads_as_closed() {
    let out = run_in_vm(&program("ptyslot"));
    let expected = "close_range: 0\ndup2 over it: true\nclosed at exec\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// A walk through /proc/self/fd/N to a file a call is using is ELOOP
/// (40), not a second borrow of it: see fdloop.rs.
#[test]
fn a_walk_to_a_file_in_use_is_eloop() {
    let out = run_in_vm(&program("fdloop"));
    let expected = "connect to itself: -40\nbind under itself: -40\n\
        datagram write to itself: -40\ndatagram sendto itself: -40\n\
        read dropping a master: 1\nshutdown freeing a master: 0\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// At most 40 symlinks in a path: against fixed text, not the host's
/// (see symlinks.rs).
#[test]
fn forty_symlinks_open_and_forty_one_are_eloop() {
    let out = run_in_vm(&program("symlinks"));
    let expected = "40 symlinks: opens\n41 symlinks: ELOOP\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// nofile.rs against the host; then, given an argument, its select whose
/// sets reach past FD_SETSIZE while an fd past it is open, EINVAL and
/// logged, where Linux reads the bigger sets: against fixed text. One test,
/// as two building one program's image at once race.
#[test]
fn nofile() {
    assert_same_as_host(&program("nofile"));
    let (out, log) = vm_console(image(&program("nofile")), &["/prog", "select"], &[], "/", None);
    assert!(out.output.ends_with("select past FD_SETSIZE: -22\n"), "{}", out.output);
    assert!(log.contains("missing select past fd 1024"), "{log}");
}

/// cloneparent.rs against the host; then, given an argument, as pid 1:
/// EINVAL, as Linux's: pid 1 has no parent to give, and a child with
/// none would panic the kernel as it ends (`signal::sigchld`).
#[test]
fn cloneparent() {
    assert_same_as_host(&program("cloneparent"));
    let out = run_in_vm_with(&program("cloneparent"), &["pid1"]);
    let expected = "CLONE_PARENT by pid 1: -22\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// epollnest.rs against the host; then, given an argument, what Linux's
/// epoll_ctl refuses (ELOOP) and ours accepts, against fixed text
/// (a known difference from Linux): a loop polled and waited on, never ready through itself
/// and returning; a chain ready through 5 levels, not past, logged; an
/// EPOLLET entry inside counted as a level one.
#[test]
fn epollnest() {
    assert_same_as_host(&program("epollnest"));
    let (out, log) = vm_console(image(&program("epollnest")), &["/prog", "past"], &[], "/", None);
    let past = "edge: outer 1, inner 1, then outer 1\n\
        a loop: [0, 0], poll 0, waits (0, 0, 0) (0, 0, 0)\n\
        a loop, b's pipe written: poll 1, waits 1 1\n\
        1 above the pipe's: added 0, ready 1\n\
        2 above the pipe's: added 0, ready 1\n\
        3 above the pipe's: added 0, ready 1\n\
        4 above the pipe's: added 0, ready 1\n\
        5 above the pipe's: added 0, ready 1\n\
        6 above the pipe's: added 0, ready 0\n\
        7 above the pipe's: added 0, ready 0\n";
    assert!(out.output.ends_with(past), "{}", out.output);
    assert_eq!(out.exit, Exit::Code(0));
    assert_eq!(log.matches("missing an epoll in epolls past 4 deep").count(), 1, "{log}");
}

/// A blocking pipe write past 1 MiB is short, against fixed text, not the
/// host's (see pipecap.rs).
#[test]
fn a_pipe_write_past_a_mib_is_short() {
    let out = run_in_vm(&program("pipecap"));
    let expected = "one blocking write of 1 MiB and a byte to a pipe: 65536\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// rdtsc rises, with steps that vary, unlike back-to-back reads of a real
/// TSC (so not compared with the host), and reads the monotonic clock (so a
/// TSC not trapped fails); rdtscp reads the same clock, on CPU 0, and
/// the program goes on past its 3 bytes: see timer.rs.
#[test]
fn timer() {
    let out = run_in_vm(&program("timer"));
    let expected = "advances: true\nsteps vary: true\n\
        rdtscp between rdtsc's reads: true\nrdtscp's CPU: 0\n\
        rdtscp leaves the carry flag: true\nthe monotonic clock: true\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
}

/// Only Intel's KVM can trap RDRAND (AMD has no intercept for it): the
/// program ends, SIGILL, and the log says so.
#[test]
fn rdrand_is_sigill() {
    if !fs::read_to_string("/proc/cpuinfo").unwrap().contains("GenuineIntel") {
        return;
    }
    let (out, log) = vm_console(image(&program("rdrand")), &["/prog"], &[], "/", None);
    assert_eq!(out.exit, Exit::Code(132), "{log}");
    assert!(log.contains("missing an undefined instruction (SIGILL)"), "{log}");
}

/// The guest's CPU is the VMM's pinned one (its arch.rs), whatever the
/// host's: this table is what glibc, OpenSSL, and numpy choose their code
/// by, so a journal replays the same on another machine.
#[test]
fn cpuid_is_pinned() {
    let out = run_in_vm(&program("cpuid"));
    assert_eq!((out.output.as_str(), out.exit), (picobox_tests::PINNED_CPUID, Exit::Code(0)));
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

same_as_host!(bounds busy sender childinfo wakeop regs faultctx bigwrite files locks paths tls writes mmap sharedmap fork exec threads clone3 avx select signals unix badptr ignored bitset spin procpid waitmask maskretry pipehup pty netlink ifconf msgtrunc reused fpe int3 deepdirs sigthread reparented sigshared backlog procstat meminfo ptyecho anyaddr groups splicekeeps pidwrap);

/// inotify.rs, against fixed text, not the host's: an inotify fd, never
/// ready, whose watches are refused as if out of them (ENOSPC, which the
/// log says), so callers fall back to polling; no watch to remove (EINVAL).
#[test]
fn inotify() {
    let (out, log) = vm_console(image(&program("inotify")), &["/prog"], &[], "/", None);
    let expected = "init1: nonblock true, cloexec true\nwatch: -28\nread: -11\n\
        poll: 0 0x0\nepoll: added 0, ready 0\nrm_watch: -22\nclose: 0\ninit: nonblock false\n";
    assert_eq!((out.output.as_str(), out.exit), (expected, Exit::Code(0)));
    assert!(log.contains("missing inotify watches (refused, ENOSPC)\n"), "{log}");
    assert!(!log.contains("absorbed: "), "{log}");
}

/// epoll.rs, given a host server's port and where the host is
/// (`host_address`, the same in the VM and natively: in the VM, 127.0.0.1
/// is the guest's own): each connection answered once
/// the program has written 8 bytes to it, after the epoll_ctl that adds
/// it to a set another thread waits on.
#[test]
fn epoll() {
    let host = picobox_tests::host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let port = server.local_addr().unwrap().port().to_string();
    thread::spawn(move || {
        for conn in server.incoming() {
            let mut conn = conn.unwrap();
            conn.read_exact(&mut [0; 8]).unwrap();
            conn.write_all(b"x").unwrap();
        }
    });
    let program = program("epoll");
    let host = host.to_string();
    let vm = run_in_vm_with(&program, &[&port, &host]);
    let native = run_natively_with(&program, &[&port, &host]);
    assert_eq!(vm, native, "{program}: VM vs. host");
}

/// inet.rs, given a host server's port, a listener that never accepts
/// (its backlog takes the connections), a port that refuses, and where the
/// host is (`host_address`, as for epoll.rs).
#[test]
fn inet() {
    let host = picobox_tests::host_address();
    let server = TcpListener::bind((host, 0)).unwrap();
    let port = server.local_addr().unwrap().port().to_string();
    let (_held, closed) = picobox_tests::refusing_port();
    let (port, closed) = (&*port, &*closed.to_string());
    let program = program("inet");
    let host = &*host.to_string();
    let vm = run_in_vm_with(&program, &[port, closed, host]);
    let native = run_natively_with(&program, &[port, closed, host]);
    assert_eq!(vm, native, "{program}: VM vs. host");
}

/// A host whose stdin never has anything yet (`Host::input`, a pipe never
/// written, its writer kept so it never reads as ended): a reader of it
/// awaits CONTROL in the idle wait's POLL.
struct NothingYet {
    captured: Captured,
    input: io::PipeReader,
    _writer: io::PipeWriter,
}

impl Source for NothingYet {
    fn output(&mut self, channel: picobox_abi::Channel, bytes: &[u8]) -> io::Result<()> {
        self.captured.output(channel, bytes)
    }
    fn stdin(&mut self, _: &mut [u8]) -> io::Result<Input> {
        Ok(Input::NoneYet)
    }
    fn stdin_fd(&self) -> Option<i32> {
        Some(self.input.as_raw_fd())
    }
    fn now(&mut self) -> io::Result<u64> {
        Ok(0)
    }
}

/// zeroread.rs with stdin never written in the VM (`NothingYet`, as a live
/// environment's between commands) and natively (an empty pipe).
#[test]
fn zeroread() {
    let header =
        Header { image: String::new(), run: test_run(&["/prog"], &[], "/"), counter: None };
    let image = image(&program("zeroread"));
    let (input, _writer) = io::pipe().unwrap();
    let host = NothingYet { captured: Captured::default(), input, _writer };
    let mut journal = Vec::new();
    let record = Record::new(Live::new(host), &mut journal, &header);
    let finish =
        |record: Record<Live<NothingYet>, _>, _: &Exit| record.finish().map(|h| h.source.captured);
    let (vm, _) = run_on(image, &header.run, true, record.unwrap(), finish);
    let host = expected(&program("zeroread"));
    assert_eq!((vm.output, vm.exit), (host.output, host.exit));
}

/// Only in the VM: natively nothing is refused (Linux has no such limit).
/// 810 refusals, not 9,000 less 8,191 (POLL_ROOM): CONTROL's entry takes one of the
/// POLL's places (a fact of the design), so a blocked stdin reader beside
/// every channel awaited still fits (it overran the POLL, a kernel panic,
/// when CONTROL's place wasn't counted). Logged once.
#[test]
fn manychannels() {
    let header =
        Header { image: String::new(), run: test_run(&["/prog"], &[], "/"), counter: None };
    let image = image(&program("manychannels"));
    let (input, _writer) = io::pipe().unwrap();
    let host = NothingYet { captured: Captured::default(), input, _writer };
    let mut journal = Vec::new();
    let record = Record::new(Live::new(host), &mut journal, &header);
    let finish =
        |record: Record<Live<NothingYet>, _>, _: &Exit| record.finish().map(|h| h.source.captured);
    let first = run_on(image, &header.run, true, record.unwrap(), finish);
    assert_eq!(first, replay(image, &journal, true), "a run and its replay differ");
    let (out, log) = first;
    assert_eq!(log.matches("missing more than 8190 host channels at once").count(), 1, "{log}");
    let mut expected: String =
        (0..8).map(|i| format!("process {i}: 0 sends EADDRNOTAVAIL\n")).collect();
    expected += "process 8: 810 sends EADDRNOTAVAIL\n\
        9 polls of 1000 sockets each at once found [0, 0, 0, 0, 0, 0, 0, 0, 0]\n\
        then a send: -22\n\
        the reader killed: 0x9\n";
    assert_eq!((out.output.as_str(), out.exit), (expected.as_str(), Exit::Code(0)));
}

/// dirs.rs runs in the VM as natively, but for the order of its listings
/// (each run of "listed" lines): the host's is its file system's, the
/// VM's by name.
#[test]
fn dirs() {
    let (vm, host) = (run_in_vm(&program("dirs")), expected(&program("dirs")));
    assert_eq!(vm.output.lines().collect::<Vec<_>>(), by_name(&vm.output), "in name order");
    assert_eq!((by_name(&vm.output), vm.exit), (by_name(&host.output), host.exit), "VM vs. host");
}

/// `output`'s lines, each run of "listed" lines (a directory's listing) in
/// name order.
fn by_name(output: &str) -> Vec<String> {
    let mut lines: Vec<String> = output.lines().map(String::from).collect();
    let listed = |l: &String| l.starts_with("listed ");
    for run in lines.chunk_by_mut(|a, b| listed(a) && listed(b)) {
        run.sort();
    }
    lines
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
    let (out, log) = vm_trace(image(&program("copyup")), &["/prog", "frames"]);
    assert_eq!(out.exit, Exit::Code(0), "{log}");
    let marked = log.lines().filter(|l| l.split(' ').nth(3) == Some("getppid"));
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

/// copyup.rs's `full`: a write through a shared mapping to a page of the
/// image, RAM too full to copy its file up, is the writer's SIGBUS, and
/// the image's page isn't freed with it (once it was, and then written
/// over by the next to use RAM).
#[test]
fn a_copy_up_that_fails_keeps_the_image() {
    let out = vm(image_named(&program("copyup"), "copyup-full"), &["/prog", "full"]);
    assert_eq!(out.exit, Exit::Code(0), "{out:?}");
    assert_eq!(out.output, "written with RAM full: status 0x7\nthen read: Ok(\"xxxx\")\n");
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
    let cmd = unsafe { cmd.pre_exec(no_core) };
    let cmd = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Its stdin closed at once, by wait_with_output.
    let result = cmd.spawn().unwrap().wait_with_output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome { output: String::from_utf8_lossy(&result.stdout).into(), exit: Exit::Code(code as u8) }
}
