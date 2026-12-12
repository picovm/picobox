//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine. What a
//! program gets again reads as zero, whatever the host did with it.

use host::journal::{self, Header, Record, Replay};
use host::{Exit, Live, Ran, Run, Source, Vm};
use kernook_tests::{Captured, boot, image, record, reference, replay, test_run, vm};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

/// The kernel heap reuses what it frees: making and removing a thousand
/// files and directories again and again, after a first round, leaves the
/// free memory (sysinfo's) where it was; a size class's free list that
/// lost its blocks, or gave them to another class, grew the heap every
/// round. Prints the KiB lost, then what the first round took (the
/// heap's growth, which shows the measure sees it).
#[test]
fn the_heap_reuses_what_it_frees() {
    let script = "import os
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4
def make(n):
    for i in range(n):
        os.mkdir(f'/tmp/d{i}')
        open(f'/tmp/d{i}/f', 'w').close()
def remove(n):
    for i in range(n):
        os.remove(f'/tmp/d{i}/f')
        os.rmdir(f'/tmp/d{i}')
z = free()
make(1000); remove(1000)
a = free()
for _ in range(3):
    make(1000); remove(1000)
print(a - free(), z - a)";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let kib: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(kib[1] > 256, "the first round took {} KiB: the measure sees nothing", kib[1]);
    assert!(kib[0] < kib[1] / 4, "the heap grew {} KiB in three rounds", kib[0]);
}

/// Children of a parent ignoring SIGCHLD are reaped as they end (a
/// daemon forking per request never waits): a thousand forks, again and
/// again after a first round, leave the free memory (sysinfo's) where it
/// was; a zombie kept each one's process. The parent knows its children
/// have ended when a pipe they held reads EOF. Prints the KiB lost.
#[test]
fn children_of_a_parent_ignoring_sigchld_are_reaped() {
    let script = "import os, signal
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4
def forks(n):
    r, w = os.pipe()
    for _ in range(n):
        if os.fork() == 0:
            os._exit(0)
    os.close(w)
    os.read(r, 1)
    os.close(r)
forks(1000)
a = free()
for _ in range(3):
    forks(1000)
print(a - free())";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 1024, "the kernel kept {kib} KiB for 3,000 ended children");
}

/// A socket bound and closed leaves nothing bound (a daemon binding a
/// socket file or a port per request): 1,000 Unix sockets bound at new
/// paths (removed after) and 1,000 at port 0, closed, again and again
/// after a first round, leave the free memory (sysinfo's) where it was;
/// the bound sockets' table kept each one's entry and its socket's block.
/// Prints the KiB lost.
#[test]
fn a_closed_socket_unbinds() {
    let script = "import os, socket
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4
n = 0
def binds(k):
    global n
    for _ in range(k):
        n += 1
        with socket.socket(socket.AF_UNIX) as u:
            u.bind(f'/tmp/s{n}')
        os.remove(f'/tmp/s{n}')
        with socket.socket() as t:
            t.bind(('127.0.0.1', 0))
binds(1000)
a = free()
for _ in range(3):
    binds(1000)
print(a - free())";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 256, "the kernel kept {kib} KiB for 6,000 closed sockets");
}

/// An epoll set never waited on doesn't keep the files closed in it (an
/// event loop that adds and closes connections before its first wait):
/// sets of 1,000 files each added, then all closed, then one more added,
/// again and again after a first round, leave the free memory (sysinfo's)
/// where it was; a set kept each closed file's entry until a wait. Prints
/// the KiB lost.
#[test]
fn an_epoll_set_lets_closed_files_go() {
    let script = "import os, select
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4
sets = []
def adds(k):
    for _ in range(k):
        e = select.epoll()
        fds = [os.open('/dev/null', os.O_RDONLY) for _ in range(1000)]
        for fd in fds:
            e.register(fd, select.EPOLLIN)
        for fd in fds:
            os.close(fd)
        fd = os.open('/dev/null', os.O_RDONLY)
        e.register(fd, select.EPOLLIN)
        os.close(fd)
        sets.append(e)
adds(1)
a = free()
for _ in range(3):
    adds(4)
print(a - free())";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 256, "the kernel kept {kib} KiB for 12 sets' closed files");
}

/// /proc's files take no slot in the table of files the run made (an
/// htop-like reader of /proc for days): 20,000 reads of /proc/self/stat
/// and then a file made, again after a first round, leave the free memory
/// (sysinfo's) where it was; each read's inodes took numbers that the
/// make then grew the table over, 8 bytes each. Prints the KiB lost.
#[test]
fn proc_reads_take_no_file_slots() {
    let script = "import os
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4
def reads(k):
    for _ in range(k):
        with open('/proc/self/stat') as f:
            f.read()
    open('/tmp/f', 'w').close()
    os.remove('/tmp/f')
reads(1000)
a = free()
for _ in range(3):
    reads(20000)
print(a - free())";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 256, "the kernel kept {kib} KiB for 60,000 reads of /proc");
}

/// A tree's directories and files are freed with it, though each holds its
/// parent and a directory its added names: a tree of 1,500
/// directories two deep with a file in each, made and removed; 1,000 files
/// and directories renamed from one directory to another, then removed;
/// and a walk of the image's /usr, whose directories nothing holds after.
/// After a first round, three more leave the free memory (sysinfo's) where
/// it was: a cycle of parent and child, or a directory kept unchanged,
/// grew it every round. Prints the KiB lost, then what the first round took.
#[test]
fn a_tree_is_freed_with_its_parents() {
    let script = "import os, shutil
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4
def tree():
    for i in range(750):
        os.makedirs(f'/tmp/t/a{i}/b')
        open(f'/tmp/t/a{i}/b/f', 'w').close()
    shutil.rmtree('/tmp/t')
def moved():
    os.mkdir('/tmp/x'); os.mkdir('/tmp/y')
    for i in range(500):
        open(f'/tmp/x/f{i}', 'w').close()
        os.rename(f'/tmp/x/f{i}', f'/tmp/y/f{i}')
        os.mkdir(f'/tmp/x/d{i}')
        os.rename(f'/tmp/x/d{i}', f'/tmp/y/d{i}')
    shutil.rmtree('/tmp/x'); shutil.rmtree('/tmp/y')
def walk():
    for _ in os.walk('/usr'):
        pass
z = free()
tree(); moved(); walk()
a = free()
for _ in range(3):
    tree(); moved(); walk()
print(a - free(), z - a)";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let kib: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(kib[1] > 256, "the first round took {} KiB: the measure sees nothing", kib[1]);
    assert!(kib[0] < kib[1] / 4, "memory fell {} KiB in three rounds", kib[0]);
}

/// A name can't be made in a removed directory (ENOENT, as Linux's): a
/// file made in a removed cwd would hold the directory as its parent, and
/// the directory it among its names, and neither would ever be freed.
/// After 200 rounds of a directory made, entered, and removed, and a file
/// asked for in it, 2,000 more leave the free memory (sysinfo's) where it
/// was. Prints how many of the 2,000 files were refused, then the KiB lost.
#[test]
fn a_removed_directory_takes_no_names() {
    let script = "import os
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4
def rounds(n):
    refused = 0
    for i in range(n):
        os.mkdir('/tmp/r')
        os.chdir('/tmp/r')
        os.rmdir('/tmp/r')
        try:
            open('f', 'w').close()
        except FileNotFoundError:
            refused += 1
        os.chdir('/')
    return refused
rounds(200)
a = free()
print(rounds(2000), a - free())";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let words: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert_eq!(words[0], 2000, "files made in a removed directory");
    assert!(words[1] < 64, "{} KiB lost in 2,000 rounds", words[1]);
}

/// An image directory changed, then held by nothing, keeps its change:
/// a name removed from it is still gone after a walk of /usr/share has
/// made and freed hundreds of directories since (more than the 16 last
/// made that are held a while), as it is kept at its first change (an earlier
/// A3; without, its inode was freed and made again as the image has it,
/// and a debug build's check of what a freed inode loses panics).
#[test]
fn a_changed_directory_is_kept() {
    let script = "import os
d = '/usr/local/lib/python3.15/json'
n = sorted(os.listdir(d))[0]
os.remove(os.path.join(d, n))
for _ in os.walk('/usr/share'):
    pass
print(n in os.listdir(d))";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    assert_eq!(out.output, "False\n");
}

/// A process's pages and page tables are freed when it ends, wherever in
/// the program's half they are: 200 children, each writing a page at the
/// bottom of it (entry 0 of every upper table), on each side of a leaf
/// table's boundary (entry 511 of one, 0 of the next), and in the top
/// table's last entry, with the stack, leave the free memory (sysinfo's)
/// where it was. Prints the pages lost, then what a child held while
/// alive (which shows the measure sees one).
#[test]
fn an_ended_process_is_freed() {
    let script = "import ctypes, os
libc = ctypes.CDLL(None)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
PROT_RW, MAP_PRIVATE_ANONYMOUS_FIXED = 3, 0x32
free = lambda: os.sysconf('SC_AVPHYS_PAGES')
def child(w):
    for at in (0x10000, 0x1ff000, 0x200000, 0x7fff_0000_0000):
        ctypes.memset(libc.mmap(at, 4096, PROT_RW, MAP_PRIVATE_ANONYMOUS_FIXED, -1, 0), 1, 1)
    os.write(w, b'.')
    os.read(0, 1)
    os._exit(0)
def run():
    r, w = os.pipe()
    stdin, go = os.pipe()
    before = free()
    pid = os.fork()
    if pid == 0:
        os.dup2(stdin, 0)
        child(w)
    os.close(w)
    os.read(r, 1)
    held = before - free()
    os.write(go, b'.')
    os.waitpid(pid, 0)
    for fd in (r, stdin, go):
        os.close(fd)
    return held
run()
z = free()
held = max(run() for _ in range(200))
print(z - free(), held)";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let pages: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(pages[1] >= 8, "a child held {} pages: the measure sees nothing", pages[1]);
    assert!(pages[0] < 50, "200 children lost {} pages", pages[0]);
}

/// A file from the image deleted while open, then written through its fd
/// (copied up) and closed, is freed with its frames: the change after its
/// last name went once kept it for the slot that table of inodes holds,
/// with nothing left to let it go. Prints the KiB lost, then what the
/// write took while open (which shows the measure sees it).
#[test]
fn a_file_deleted_then_written_is_freed() {
    let script = "import os
free = lambda: os.sysconf('SC_AVPHYS_PAGES') * 4
before = free()
fd = os.open('/etc/passwd', os.O_RDWR)
os.unlink('/etc/passwd')
os.write(fd, b'x' * (16 << 20))
held = before - free()
os.close(fd)
print(before - free(), held)";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    let kib: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(kib[1] >= 16 << 10, "the write took {} KiB: the measure sees nothing", kib[1]);
    assert!(kib[0] < 1 << 10, "{} KiB lost", kib[0]);
}

/// One file page mapped 70,000 times (more than a u16 counts), then
/// 4,999 of them unmapped: the page stays the file's, and a file written
/// next gets frames of its own. With 16-bit counts this one wrapped,
/// reached zero while mapped, and was freed and reused.
#[test]
fn a_page_mapped_many_times_stays() {
    let script = "import ctypes, os
libc = ctypes.CDLL(None)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
fd = os.open('/tmp/p', os.O_RDWR | os.O_CREAT)
os.write(fd, b'k' * 4096)
base = 1 << 44
PROT_RW, MAP_SHARED_FIXED = 3, 0x11
for i in range(70000):
    ctypes.string_at(libc.mmap(base + i * 8192, 4096, PROT_RW, MAP_SHARED_FIXED, fd, 0), 1)
for i in range(1, 5000):
    libc.munmap(base + i * 8192, 4096)
open('/tmp/q', 'wb').write(b'x' * (16 << 20))
print(ctypes.string_at(base, 1))";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    assert_eq!(out.output, "b'k'\n");
}

/// A step fills 256 MiB and exits; the next maps 256 MiB, made of the
/// frames it freed (given back lazily, so the host may still hold the
/// old data), and finds no trace of it.
#[test]
fn reused_memory_reads_zero() {
    let python = image(&reference("python"));
    let env = ["PATH=/usr/local/bin:/usr/bin:/bin"];
    let mut vm = boot(python, &["sh"], &env, "/");
    let fill = "python3 -c \"bytearray(b'x' * (256 << 20))\"\n";
    let check = "python3 -c \"import mmap; print(mmap.mmap(-1, 256 << 20).find(b'x'))\"\n";
    let mut host = Captured::lines(&[fill, check]);
    while !host.source.input.is_empty() {
        assert_eq!(host::run(&mut vm, &mut host).unwrap(), Ran::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.output), "-1\n");
}

/// A shell waiting for its first command holds little: less than one 2 MiB
/// host page, which where the kernel and its heap start, or at the top of
/// RAM where its pages start, would hold alone. (Usually about 470 KiB;
/// over 1 MiB, now and then, under a full test run.) However many files
/// its image has: here busybox's and 300,000 empty ones, whose inodes'
/// table (2.4 MB, `fs::INODES`) the host backs only where it holds one.
#[test]
fn an_idle_shell_is_small() {
    use kernook_tests::{Content, layer_of, with_meta};
    let names: Vec<String> = (0..300_000).map(|i| format!("many/{i}")).collect();
    let files: Vec<_> = names.iter().map(|n| (&n[..], Content::File(b"", 0o644))).collect();
    let (_, mut layers) =
        host::store::image(&host::store::data_dir(), &reference("busybox")).unwrap();
    layers.pop(); // its metadata, for one with the files too
    layers.push(layer_of("many", &files));
    let mut vm = boot(&with_meta("many", layers), &["sh"], &["PATH=/bin"], "/");
    assert_eq!(host::run(&mut vm, &mut Captured::lines(&[])).unwrap(), Ran::Paused);
    let held = resident(&vm) >> 10;
    // Flaky under heavy load (a known gap): when it fails, say where.
    assert!(held < 2 << 10, "the host holds {held} KiB:\n{}", smaps(&vm));
}

/// A write far past a file's data (a byte at 1 TiB, whose page map's slots
/// up to it are 2 GiB) is ENOSPC, as a full tmpfs gives, and the program
/// goes on: the run doesn't end.
#[test]
fn a_write_far_past_a_files_data_is_enospc() {
    let script = "import os
fd = os.open('/tmp/sparse', os.O_CREAT | os.O_WRONLY)
try:
    os.pwrite(fd, b'x', 1 << 40)
except OSError as e:
    print(e.errno)
os.ftruncate(fd, 1 << 40)
try:
    os.pwrite(fd, b'x', (1 << 40) - 1)
except OSError as e:
    print(e.errno)
print(os.pwrite(fd, b'x', 4096))";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    assert_eq!((out.output.as_str(), out.exit), ("28\n28\n1\n", Exit::Code(0)));
}

/// More than 1 GiB is there to use (cargo building tokio needed it): a
/// program touches 1.25 GiB. Here, not in mmap.rs, so that it runs once
/// (not in debug too: its arithmetic is any size's), and the host's memory
/// isn't asked for 2.5 GiB at once.
#[test]
fn more_than_a_gib_is_there() {
    let out = vm(image(&reference("python")), &["python3", "-c", "b'x' * (5 << 28)"]);
    assert_eq!(out.exit, Exit::Code(0), "{}", out.output);
}

/// A test's stdin that, before its pause (or its end), waits idle once, as
/// a live environment's does between commands: that read finds nothing
/// yet, and stdin is a pipe a byte comes on `IDLE` after, so the WAIT for
/// it meets the host's give-back policy (`Live::give_back`, `POLICY` here)
/// on the way.
/// (`Captured`'s stdin alone is always there: it never waits.)
struct Idle {
    lines: Captured,
    pipe: [OwnedFd; 2],
    idled: bool,
}

/// How long `Idle`'s stdin waits for its byte, and the policy the tests
/// give back under: the WAIT starts at once, the margin is for load.
const IDLE: Duration = Duration::from_secs(3);
const POLICY: Option<Duration> = Some(Duration::from_secs(1));

impl Idle {
    fn lines(lines: &[&str], give_back: Option<Duration>) -> Live<Idle> {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
        let pipe = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let mut host = Live::new(Idle { lines: Captured::lines(lines).source, pipe, idled: false });
        host.give_back = give_back;
        host
    }
}

impl Source for Idle {
    fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()> {
        self.lines.output(channel, bytes)
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let pausing = self.lines.input.front().is_none_or(Option::is_none);
        if pausing && !std::mem::replace(&mut self.idled, true) {
            let mut writer = File::from(self.pipe[1].try_clone()?);
            std::thread::spawn(move || {
                std::thread::sleep(IDLE);
                let _ = writer.write_all(b"x");
            });
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.lines.stdin(buf)
    }
    /// Until it idles, always there, as `Captured`'s (a VM paused by
    /// another host goes on to wait for its stdin at once).
    fn stdin_fd(&self) -> i32 {
        if self.idled { self.pipe[0].as_raw_fd() } else { -1 }
    }
    /// No real time, as `Captured`'s.
    fn now(&mut self) -> io::Result<u64> {
        Ok(0)
    }
}

/// Files' new pages are RAM's, as a program's are: with 256 MiB of RAM a
/// 150 MiB file fits, mostly in 2 MiB host pages, and a program of 200 MiB
/// fits once it is deleted. Once the program has exited and the shell has
/// waited idle a while, their pages go back to the host, but those in
/// 2 MiB pages still partly in use (`frame::give_back`).
#[test]
fn files_are_in_ram() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 256 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = host::boot(busybox, &run, true).unwrap();
    let file = "dd if=/dev/zero of=/f bs=1M count=150 2>/dev/null && echo file
";
    let program = "dd if=/dev/zero of=/dev/null bs=200M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[file, "echo $?\n"]);
    while !host.source.input.is_empty() {
        assert_eq!(host::run(&mut vm, &mut host).unwrap(), Ran::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.output), "file\n0\n");
    assert!(resident(&vm) >> 20 > 150, "the file isn't in memory");
    let mut host = Idle::lines(&["rm /f\n", program], POLICY);
    while !host.source.lines.input.is_empty() {
        assert_eq!(host::run(&mut vm, &mut host).unwrap(), Ran::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.lines.output), "0\n");
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB");
}

/// A program of 150 MiB ends, the shell waits idle past the host's policy
/// (1 s here), and its memory goes back to the host: what the host holds
/// and can't take back (`resident`) is under 64 MiB. That what goes back
/// is whole 2 MiB pages is the VMM's to say
/// (`release_only_whole_2_mib_pages`); whether the host keeps them huge
/// after is the host's (its memory pressure, khugepaged), which made a
/// check of AnonHugePages here fail under load.
#[test]
fn an_ended_programs_memory_goes_back() {
    let vm = give_back_in(256 << 20, POLICY);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// When to give back is the host's call: one whose policy is never
/// keeps the ended program's 150 MiB, idle as long.
#[test]
fn a_host_that_never_asks_keeps_the_memory() {
    let vm = give_back_in(256 << 20, None);
    let held = resident(&vm) >> 20;
    assert!(held > 150, "the host holds {held} MiB");
}

/// A VM of 256 GiB with little of it in use gives back as a small one does:
/// give-back counts each 2 MiB page's free frames in the free list's room,
/// which the lists' own frames ensure whatever the size
/// (`frame::ROOM_SUFFICES`).
#[test]
fn a_large_vm_gives_back() {
    let vm = give_back_in(256 << 30, POLICY);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// Each give-back counts from the last, the frames reused since too
/// (`frame::freed`): a second program of 150 MiB takes again the frames
/// the first's gave back, and its memory goes back too, though the free
/// count ends where the last give-back left it.
#[test]
fn a_second_programs_memory_goes_back_too() {
    let mut vm = give_back_in(256 << 20, POLICY);
    run_and_idle(&mut vm, POLICY);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A give-back is a response the journal records (a WAIT answered before
/// its timeout), so a recorded one replays at the same point: the same output, every
/// response taken, and the memory given back in the replay too.
#[test]
fn a_recorded_give_back_replays() {
    let busybox = image(&reference("busybox"));
    let run = test_run(&["sh"], &["PATH=/bin"], "/");
    let header = Header { image: String::new(), run: run.clone() };
    let program = "dd if=/dev/zero of=/dev/null bs=150M count=1 2>/dev/null; echo $?\n";
    let mut live = Idle::lines(&[program], POLICY);
    live.source.lines.input.pop_back(); // the end, not a pause: sh exits
    let mut journal = Vec::new();
    let mut record = Record::new(live, &mut journal, &header).unwrap();
    let mut vm = host::boot(busybox, &run, true).unwrap();
    assert_eq!(host::run(&mut vm, &mut record).unwrap(), Ran::Exited(Exit::Code(0)));
    let first = record.finish().unwrap().source.lines.output;
    assert_eq!(String::from_utf8_lossy(&first), "0\n");
    let (header, _) = journal::parse(&journal).unwrap();
    let mut replay = Replay::new(Captured::default(), &journal).unwrap();
    let mut vm = host::boot(busybox, &header.run, true).unwrap();
    assert_eq!(host::run(&mut vm, &mut replay).unwrap(), Ran::Exited(Exit::Code(0)));
    assert_eq!(replay.finish().unwrap().output, first);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the replay's host holds {held} MiB");
}

/// A shell on busybox with `ram` runs a program of 150 MiB, then waits
/// idle (`Idle`) under the host's policy `give_back`: the VM after.
fn give_back_in(ram: u64, give_back: Option<Duration>) -> Vm {
    let busybox = image(&reference("busybox"));
    let run = Run { ram, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = host::boot(busybox, &run, true).unwrap();
    run_and_idle(&mut vm, give_back);
    vm
}

/// The shell in `vm` runs a program of 150 MiB, then waits idle (`Idle`)
/// under the host's policy `give_back`.
fn run_and_idle(vm: &mut Vm, give_back: Option<Duration>) {
    let program = "dd if=/dev/zero of=/dev/null bs=150M count=1 2>/dev/null; echo $?\n";
    let mut host = Idle::lines(&[program, "echo $?\n"], give_back);
    while !host.source.lines.input.is_empty() {
        assert_eq!(host::run(vm, &mut host).unwrap(), Ran::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.lines.output), "0\n0\n");
}

/// A file from the image is never written where the image is (files.md's
/// I1): written in its middle, or through a shared mapping (a page read
/// first, so mapped from the image), it is copied whole into RAM's frames
/// first, so the host copies none of the image's pages, which it maps
/// read-only (in a read-only KVM slot: a write would end the run); deleted,
/// its copy's frames are freed, and read as zeros when they serve again.
#[test]
fn image_files_are_copied_not_written() {
    let python = image(&reference("python"));
    let env = ["PATH=/usr/local/bin:/usr/bin:/bin"];
    let mut vm = boot(python, &["sh"], &env, "/");
    let lib = "/usr/lib/x86_64-linux-gnu/libcrypto.so.3";
    let write = format!("dd if=/dev/urandom of={lib} bs=1M count=6 conv=notrunc 2>/dev/null\n");
    let map = "python3 -c \"import mmap; f = open('/etc/passwd', 'r+b'); \
        m = mmap.mmap(f.fileno(), 0); m[:4]; m[:4] = b'ROOT'; \
        print(open('/etc/passwd', 'rb').read(4))\"\n";
    let mut host = Captured::lines(&[&write, map]);
    while !host.source.input.is_empty() {
        assert_eq!(host::run(&mut vm, &mut host).unwrap(), Ran::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.output), "b'ROOT'\n");
    let copied = image_copies(&vm) >> 10;
    assert_eq!(copied, 0, "the host copied {copied} KiB of the image");
    let perms: Vec<String> = smaps(&vm)
        .lines()
        .filter_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            (words[0].contains('-') && words.len() == 6).then(|| words[1].to_owned())
        })
        .collect();
    assert!(!perms.is_empty() && perms.iter().all(|p| p == "r--p"), "the image mapped {perms:?}");
    let check = format!(
        "rm {lib}; python3 -c \"import mmap; m = mmap.mmap(-1, 64 << 20); \
        print(m[:].count(0) == len(m))\"\n"
    );
    let mut host = Captured::lines(&[&check]);
    assert_eq!(host::run(&mut vm, &mut host).unwrap(), Ran::Paused);
    assert_eq!(String::from_utf8_lossy(&host.source.output), "True\n");
}

/// A private mapping of an unchanged image file finds its pages in the
/// image from where it was when mapped (`mm::FileMap`), so after a write
/// to the file even a page it never read before reads the image's byte
/// (a known difference from Linux), at any offset in the file; one mapped after the
/// write reads the copy's. libcrypto is over 4 MiB.
#[test]
fn a_private_mapping_keeps_the_image() {
    let script = "import mmap, os
fd = os.open('/usr/lib/x86_64-linux-gnu/libcrypto.so.3', os.O_RDWR)
at = 4 << 20
old = os.pread(fd, 1, at)
before = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
before[:1]
tail = mmap.mmap(fd, 4096, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ, offset=at)
os.pwrite(fd, b'Z' if old != b'Z' else b'Y', at)
after = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
print(before[at:at + 1] == old, tail[:1] == old, after[at:at + 1] != old)";
    let out = vm(image(&reference("python")), &["python3", "-c", script]);
    assert_eq!(out.output, "True True True\n");
}

/// An image file with two names, written, gives its copy's frames back
/// when both go, its 4 MiB more free RAM (sysinfo's): once, though the second
/// name is first looked up after the first is gone (a node made again for
/// it would be the image's file, not the copy); and while mapped, only
/// when unmapped, reading as the copy until then. Its node, which the
/// names share, is kept for the run. The image's pages are never freed:
/// removed unwritten, a file gives nothing back. The files are small: the
/// layer is written for each run, and 96 MiB of them took 12 s of a loaded
/// host's disk.
#[test]
fn a_hard_linked_image_file_is_freed() {
    use kernook_tests::{Content::*, layer_of, vm_log, with_meta};
    const MIB: i64 = 4;
    let (_, mut layers) =
        host::store::image(&host::store::data_dir(), &reference("python")).unwrap();
    let big = vec![b'x'; (MIB as usize) << 20];
    let files = [
        ("a", File(&big, 0o644)),
        ("a2", Link("a")),
        ("m", File(&big, 0o644)),
        ("m2", Link("m")),
        ("u", File(&big, 0o644)),
    ];
    layers.pop(); // its metadata (the last): with_meta makes one with ours
    layers.push(layer_of("linked", &files));
    let script = "import mmap, os
def free():
    return os.sysconf('SC_AVPHYS_PAGES') * 4 >> 10
before = free()
os.remove('/u')
print(free() - before)
open('/a', 'r+b').write(b'y')
before = free()
os.remove('/a')
links = os.stat('/a2').st_nlink
copy = open('/a2', 'rb').read(1) == b'y'
os.remove('/a2')
print(links, copy, free() - before)
open('/m', 'r+b').write(b'y')
f = open('/m2', 'rb')
m = mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ)
m[:].count(b'x')
before = free()
os.remove('/m')
os.remove('/m2')
mapped = free() - before
same = m[:1] == b'y' and m[1:].count(b'x') == len(m) - 1
m.close()
f.close()
print(mapped, same, free() - before)";
    // Python's copies of the file (its slices) are mapped, and unmapped
    // when freed: under 32 MiB, glibc's moving threshold puts them in its
    // heap, kept, once one was unmapped.
    let env = [&format!("PATH={}", host::store::DEFAULT_PATH), "MALLOC_MMAP_THRESHOLD_=65536"];
    let image = with_meta("linked", layers);
    let out = vm_log(&image, &["python3", "-c", script], &env, "/", None).0;
    let words: Vec<&str> = out.output.split_whitespace().collect();
    assert_eq!(words.len(), 7, "{}", out.output);
    let (unwritten, links, copy, freed) = (words[0], words[1], words[2], words[3]);
    let (mapped, same, unmapped) = (words[4], words[5], words[6]);
    assert_eq!((links, copy, same), ("1", "True", "True"), "{}", out.output);
    let mib = |n: &str| n.parse::<i64>().unwrap();
    assert!(mib(unwritten).abs() <= 1, "freed {unwritten} MiB of an unwritten image file");
    let all = MIB - 1..=MIB + 1;
    assert!(all.contains(&mib(freed)), "freed {freed} MiB of {MIB}");
    assert!(mib(mapped).abs() <= 1, "freed {mapped} MiB while mapped");
    assert!(all.contains(&mib(unmapped)), "freed {unmapped} MiB of {MIB} once unmapped");
}

/// A guest write to the image ends the run, a VM exit, where the host
/// would have copied the page unseen: the image is in a read-only memory
/// slot, mapped read-only. The guest is a "kernel" of three instructions
/// that writes the image's first byte, through the boot page tables'
/// direct map, then halts (an exit too, but only once the write went in).
#[test]
fn a_write_to_the_image_ends_the_run() {
    let memory = 64 << 20;
    let mut code = vec![0x48, 0xb8]; // movabs rax, the image's first byte
    code.extend((kernook_abi::DIRECT_MAP + memory).to_le_bytes());
    code.extend([0xc6, 0x00, 0x01, 0xf4]); // mov byte [rax], 1; hlt
    let run = Run { ram: memory, ..test_run(&[], &[], "/") };
    let boot = run.boot_block(0, false); // the code reads no boot block
    let mut vm = Vm::new(&code, &host::image(image(&reference("busybox"))), &boot).unwrap();
    let exit = host::run(&mut vm, &mut host::Live::new(Captured::default()))
        .map(|_| ())
        .unwrap_err()
        .to_string();
    assert!(exit.starts_with("unexpected VM exit: MmioWrite"), "{exit}");
}

/// The kernel's half of the address space is mapped global (with CR4.PGE),
/// so a switch between processes keeps its TLB entries: a pipe's round
/// trip between two takes 24% fewer guest cycles.
#[test]
fn kernel_pages_are_global() {
    use kernook_abi::*;
    const GLOBAL: u64 = 1 << 8;
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    let vm = boot(image(&reference("busybox")), &["true"], &[], "/");
    let ram = place(&vm).start;
    let table = |phys: u64| unsafe {
        std::slice::from_raw_parts((ram + phys as usize) as *const u64, TABLE_ENTRIES)
    };
    let pml4 = table(BOOT_PAGE_TABLES);
    let pages: Vec<u64> = (pml4[TABLE_ENTRIES / 2..].iter().filter(|e| *e & PRESENT != 0))
        .flat_map(|e| table(e & ADDR_MASK).iter().filter(|e| *e & PRESENT != 0).copied())
        .collect();
    assert!(!pages.is_empty() && pages.iter().all(|e| e & GLOBAL != 0));
}

/// Guest RAM starts on a 2 MiB boundary in the host, so KVM can map its
/// 2 MiB host pages as such: unaligned, a pip install of setuptools took
/// 20,454 EPT faults where it takes 6,397, and a program touching 300 MiB
/// ran 35% longer.
#[test]
fn ram_is_aligned_for_2_mib_pages() {
    let vm = boot(image(&reference("busybox")), &["true"], &[], "/");
    assert_eq!(place(&vm).start % (2 << 20), 0);
}

/// Each of the image's files starts on a 2 MiB boundary of guest memory,
/// mapped with MADV_HUGEPAGE, so the host maps the page cache's 2 MiB
/// pieces of a layer past the first whole, and KVM then maps them so too:
/// a copy of 1.7 GB from the image faulted 74% less, in 36% less time.
/// The layer is read from disk afresh (its cache dropped) as the guest
/// reads its file.
#[test]
fn a_second_layer_is_mapped_in_2_mib_pages() {
    use kernook_tests::{BUILD, Content, layer_of, root, with_meta};
    let (_, mut layers) =
        host::store::image(&host::store::data_dir(), &reference("busybox")).unwrap();
    layers.pop(); // its metadata, for one with the file too
    let big = vec![b'x'; 8 << 20];
    layers.push(layer_of("aligned", &[("big", Content::File(&big, 0o644))]));
    let image = with_meta("aligned", layers);
    let path = root().join("target/images").join(BUILD).join("aligned.layer");
    let file = File::open(path).unwrap();
    file.sync_all().unwrap();
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    let mut vm = boot(&image, &["sh"], &["PATH=/bin"], "/");
    let mut host = Captured::lines(&["cat /big >/dev/null\n"]);
    assert_eq!(host::run(&mut vm, &mut host).unwrap(), Ran::Paused);
    let huge = kb(&smaps(&vm), "FilePmdMapped") >> 10;
    assert!(huge >= 4, "the host maps {huge} MiB of the image in 2 MiB pages");
}

/// A VM's memory is mappings of its own, so smaps (`resident`) counts its
/// pages alone: the tail that rounds it up to 2 MiB, writable, merged with
/// the next VM's RAM, mapped just past it, and an idle shell beside a
/// busybox VM held 4,112 KiB, its neighbour's kernel too.
#[test]
fn a_vms_mappings_are_its_own() {
    let image = image(&reference("busybox"));
    let vms: Vec<_> = (0..2).map(|_| boot(image, &["true"], &[], "/")).collect();
    vms.iter().for_each(mappings_are_its_own);
}

/// Nor does RAM's head merge with the next VM's memory, which Linux
/// places just below it, while that is still one writable mapping (before
/// its image goes in): a VM was seen with its low 12 MiB merged with the
/// next VM's 2 GiB of RAM and its image. Here a page mapped as that is.
#[test]
fn the_next_vms_memory_is_not_its_own() {
    let vm = boot(image(&reference("busybox")), &["true"], &[], "/");
    let below = place(&vm).start - 4096;
    let prot = libc::PROT_READ | libc::PROT_WRITE;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    let fixed = flags | libc::MAP_FIXED_NOREPLACE;
    let at = unsafe { libc::mmap(below as _, 4096, prot, fixed, -1, 0) };
    assert_eq!(at as usize, below, "{}", std::io::Error::last_os_error());
    mappings_are_its_own(&vm);
    unsafe { libc::munmap(at, 4096) };
}

/// Where `vm`'s guest memory (RAM, then the image) is in this process.
fn place(vm: &Vm) -> std::ops::Range<usize> {
    let memory = vm.guest_memory().as_ptr_range();
    memory.start as usize..memory.end as usize
}

/// Every mapping smaps gives for `vm` lies in its memory.
fn mappings_are_its_own(vm: &Vm) {
    let memory = place(vm);
    for line in smaps(vm).lines() {
        let Some((from, to)) = line.split_whitespace().next().unwrap().split_once('-') else {
            continue;
        };
        let range =
            usize::from_str_radix(from, 16).unwrap()..usize::from_str_radix(to, 16).unwrap();
        assert!(memory.start <= range.start && range.end <= memory.end, "{line} in {memory:x?}");
    }
}

/// How much of `vm`'s guest RAM and disk the host holds now and can't take
/// back, in bytes: its own pages (anonymous: not the image's pages in the
/// page cache, shared, but its copies of those it wrote), less what was
/// freed lazily. Each is several mappings (huge pages or not, the image or
/// not): all of them count.
pub fn resident(vm: &Vm) -> usize {
    let smaps = smaps(vm);
    (kb(&smaps, "Anonymous") - kb(&smaps, "LazyFree")) << 10
}

/// The host's copies of the image's pages `vm` wrote, in bytes: anonymous
/// memory in its mappings of the image's files (smaps' header lines with
/// a path).
fn image_copies(vm: &Vm) -> usize {
    let smaps = smaps(vm);
    let mut file = false;
    let mut kb = 0;
    for line in smaps.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words[0].contains('-') {
            file = words.len() == 6;
        } else if file && words[0] == "Anonymous:" {
            kb += words[1].parse::<usize>().unwrap();
        }
    }
    kb << 10
}

/// The sum of `field` (in kB) over the mappings in `smaps`.
pub fn kb(smaps: &str, field: &str) -> usize {
    let values = smaps.lines().filter_map(|l| l.strip_prefix(field)?.strip_prefix(':'));
    values.map(|v| v.trim().trim_end_matches(" kB").parse::<usize>().unwrap()).sum()
}

/// /proc/self/smaps' lines for `vm`'s guest RAM and disk: each of their
/// mappings, and what the host holds of it.
pub fn smaps(vm: &Vm) -> String {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let memory = place(vm);
    let parse = |hex| usize::from_str_radix(hex, 16).unwrap();
    let mut out = String::new();
    let mut inside = false;
    for line in smaps.lines() {
        let range = line.split_whitespace().next().and_then(|r| r.split_once('-'));
        // Only a mapping's first line has a '-' in its first word.
        if let Some((from, to)) = range {
            inside = parse(from) < memory.end && parse(to) > memory.start;
        }
        if inside {
            out += line;
            out.push('\n');
        }
    }
    out
}

/// The kernel's log takes nothing from the run: a journal recorded with no
/// log replays the same at every level. Fifteen hundred distinct paths
/// missing under /proc (each a `missing` line, once) and then a file
/// written until the 64 MiB are full: the pages it got (`dd`'s count) are
/// what the heap left, and were fewer by 36 when the log kept each line in
/// a set on the heap.
#[test]
fn the_log_is_no_part_of_a_run() {
    let script = "i=0; while [ $i -lt 1500 ]; do cat /proc/nothing$i 2>/dev/null; i=$((i+1)); done
dd if=/dev/zero of=/f bs=4k count=100000 2>&1";
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 64 << 20, ..test_run(&["sh", "-c", script], &["PATH=/bin"], "/") };
    let header = host::journal::Header { image: String::new(), run };
    let (first, journal) = record(busybox, &header, Captured::default(), false);
    assert!(first.0.output.contains("records out"), "{}", first.0.output);
    for log in [false, true] {
        let again = replay(busybox, &journal, log).0;
        assert_eq!(first.0, again, "replayed with the log at {log:?}");
    }
}
