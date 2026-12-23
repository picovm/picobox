//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine. What a
//! program gets again reads as zero, whatever the host did with it.
//!
//! A leak case repeats its work after a first round and checks the free
//! memory (MemFree less Slab) stays where it was, printing the KiB lost.

use picobox_runtime::BootConfig;
use picobox_vmm::{Exit, RunOutcome, Vm};
use tests_common::{
    Captured, Outcome, PATH, boot, data, image, place, python, record, reference, replay, smaps,
    test_run, vm_header,
};

/// Python's `free()`: the free memory in KiB (MemFree less Slab) that the
/// leak cases measure.
const FREE: &str = "def free():
    m = dict(l.split()[:2] for l in open('/proc/meminfo'))
    return int(m['MemFree:']) - int(m['Slab:'])
";

/// A timed-out poll can leave a stale waiter after its thread is gone.
#[test]
fn a_pipe_outlives_its_waiter() {
    let out = python(
        "import os, select
r, w = os.pipe()
pid = os.fork()
if not pid:
    p = select.poll()
    p.register(r, select.POLLIN)
    assert not p.poll(1)
    os._exit(0)
assert os.waitpid(pid, 0)[1] == 0
os.write(w, b'x')
assert os.read(r, 1) == b'x'",
    );
    assert_eq!(out.exit, Exit::Code(0), "{}", out.output);
}

/// A closed high fd must not add a MiB of empty slots to every child.
#[test]
fn fork_skips_trailing_closed_fds() {
    let script = "import os, resource
resource.setrlimit(resource.RLIMIT_NOFILE, (65536, 65536))
os.dup2(1, 1024)
os.dup2(1, 65535)
os.close(65535)
before = free()
pid = os.fork()
if not pid:
    os.write(1024, b'inherited')
    os._exit(0)
assert os.waitpid(pid, 0)[1] == 0
print(before - free())";
    let out = python(&format!("{FREE}{script}"));
    assert_eq!(out.exit, Exit::Code(0));
    let used: i64 = out.output.strip_prefix("inherited").unwrap().trim().parse().unwrap();
    assert!(used < 512, "fork took {used} KiB");
}

/// The kernel heap reuses what it frees: a thousand files and directories
/// made and removed, again and again. Also prints what the first round
/// took, which shows the measure sees it.
#[test]
fn the_heap_reuses_what_it_frees() {
    let script = "import os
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
    let out = python(&format!("{FREE}{script}"));
    let kib: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(kib[1] > 256, "the first round took {} KiB: the measure sees nothing", kib[1]);
    assert!(kib[0] < kib[1] / 4, "the heap grew {} KiB in three rounds", kib[0]);
}

/// Children of a parent ignoring SIGCHLD are reaped as they end (a
/// daemon forking per request never waits): a thousand forks, again and
/// again. The parent knows its children have ended when a pipe they held
/// reads EOF.
#[test]
fn children_of_a_parent_ignoring_sigchld_are_reaped() {
    let script = "import os, signal
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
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
    let out = python(&format!("{FREE}{script}"));
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 1024, "the kernel kept {kib} KiB for 3,000 ended children");
}

/// A socket bound and closed leaves nothing bound (a daemon binding a
/// socket file or a port per request): 1,000 Unix sockets bound at new
/// paths and 1,000 at port 0, closed, again and again.
#[test]
fn a_closed_socket_unbinds() {
    let script = "import os, socket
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
    let out = python(&format!("{FREE}{script}"));
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 256, "the kernel kept {kib} KiB for 6,000 closed sockets");
}

/// A pipe read empty again after a write past its 64 KiB (one up to 1 MiB
/// goes in whole) gives back the room it took: 16 pipes so, kept open,
/// hold only their 64 KiB each.
#[test]
fn a_pipe_gives_back_a_large_write() {
    let script = "import os
data = b'x' * (1 << 20)
def burst():
    r, w = os.pipe()
    os.write(w, data)
    got = 0
    while got < len(data):
        got += len(os.read(r, 1 << 16))
    return r, w
burst()
a = free()
pipes = [burst() for _ in range(16)]
print(a - free())";
    let out = python(&format!("{FREE}{script}"));
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 4096, "16 pipes once 1 MiB full kept {kib} KiB");
}

/// Threads allocating keep few mappings: glibc gives each its arena, a
/// PROT_NONE reservation made writable a chunk at a time by mprotect, and
/// the chunks join as one mapping, as on Linux. Eight threads allocate and
/// free 100 KB blocks for a while. Prints /proc/self/maps's lines before
/// and after.
#[test]
fn threads_allocating_keep_few_mappings() {
    let script = "import threading
def maps():
    return len(open('/proc/self/maps').readlines())
def work():
    kept = []
    for i in range(3000):
        kept.append(bytearray(100_000))
        if len(kept) == 64:
            kept.clear()
before = maps()
threads = [threading.Thread(target=work) for _ in range(8)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print(before, maps())";
    let out = python(script);
    let lines: Vec<usize> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(lines[1] < lines[0] + 64, "{} mappings, {} before the threads", lines[1], lines[0]);
}

/// An epoll set never waited on doesn't keep the files closed in it (an
/// event loop that adds and closes connections before its first wait):
/// sets of 1,000 files each added, then all closed, then one more added,
/// again and again.
#[test]
fn an_epoll_set_lets_closed_files_go() {
    let script = "import os, select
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
    let out = python(&format!("{FREE}{script}"));
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 256, "the kernel kept {kib} KiB for 12 sets' closed files");
}

/// /proc's files take no slot in the table of files the run made (an
/// htop-like reader of /proc for days): 20,000 reads of /proc/self/stat
/// and then a file made, again and again.
#[test]
fn proc_reads_take_no_file_slots() {
    let script = "import os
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
    let out = python(&format!("{FREE}{script}"));
    let kib: i64 = out.output.trim().parse().unwrap();
    assert!(kib < 256, "the kernel kept {kib} KiB for 60,000 reads of /proc");
}

/// A tree's directories and files are freed with it, though each holds its
/// parent: a tree made and removed, files renamed across directories then
/// removed, and a walk of the image's /usr. Also prints what the first
/// round took.
#[test]
fn a_tree_is_freed_with_its_parents() {
    let script = "import os, shutil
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
    let out = python(&format!("{FREE}{script}"));
    let kib: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(kib[1] > 256, "the first round took {} KiB: the measure sees nothing", kib[1]);
    assert!(kib[0] < kib[1] / 4, "memory fell {} KiB in three rounds", kib[0]);
}

/// A name can't be made in a removed directory (ENOENT, as Linux's), or
/// the file and directory would hold each other and never be freed. Also
/// prints how many of the 2,000 files were refused.
#[test]
fn a_removed_directory_takes_no_names() {
    let script = "import os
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
    let out = python(&format!("{FREE}{script}"));
    let words: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert_eq!(words[0], 2000, "files made in a removed directory");
    assert!(words[1] < 64, "{} KiB lost in 2,000 rounds", words[1]);
}

/// An image directory changed, then held by nothing, keeps its change:
/// a name removed from it is still gone after a walk of /usr/share has
/// made and freed hundreds of directories since, as it is kept from its
/// first change.
#[test]
fn a_changed_directory_is_kept() {
    let script = "import os
d = '/usr/local/lib/python3.15/json'
n = sorted(os.listdir(d))[0]
os.remove(os.path.join(d, n))
for _ in os.walk('/usr/share'):
    pass
print(n in os.listdir(d))";
    let out = python(script);
    assert_eq!(out.output, "False\n");
}

/// A process's pages and page tables are freed when it ends, wherever in
/// the program's half they are: 200 children, each writing pages at the
/// bottom, across a leaf table's boundary, and in the top table's last
/// entry, leave the free memory (sysinfo's) where it was. Prints the pages
/// lost, then what a child held while alive.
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
    let out = python(script);
    let pages: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(pages[1] >= 8, "a child held {} pages: the measure sees nothing", pages[1]);
    assert!(pages[0] < 50, "200 children lost {} pages", pages[0]);
}

/// A file from the image deleted while open, then written through its fd
/// (copied to RAM) and closed, is freed with its frames. Also prints what
/// the write took while open.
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
    let out = python(script);
    let kib: Vec<i64> = out.output.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert!(kib[1] >= 16 << 10, "the write took {} KiB: the measure sees nothing", kib[1]);
    assert!(kib[0] < 1 << 10, "{} KiB lost", kib[0]);
}

/// One file page mapped 70,000 times (more than a u16 counts), then
/// 4,999 of them unmapped: the page stays the file's, and a file written
/// next gets frames of its own.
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
    let out = python(script);
    assert_eq!(out.output, "b'k'\n");
}

/// A step fills 256 MiB and exits; the next maps 256 MiB, made of the
/// frames it freed, and finds no trace of it.
#[test]
fn reused_memory_reads_zero() {
    let python = image(&reference("python"));
    let env = ["PATH=/usr/local/bin:/usr/bin:/bin"];
    let mut vm = boot(python, &test_run(&["sh"], &env, "/"));
    let fill = "python3 -c \"bytearray(b'x' * (256 << 20))\"\n";
    let check = "python3 -c \"import mmap, os
free = lambda: os.sysconf('SC_AVPHYS_PAGES')
before = free()
m = mmap.mmap(-1, 256 << 20, flags=mmap.MAP_PRIVATE)
assert not any(m[::4096])
assert before - free() < 1024
# Force real frames to be reused, then check the bytes we did not write.
m[::4096] = bytes(len(m) // 4096)
assert before - free() >= len(m) // 4096
print(m.find(b'x'))\"\n";
    let mut host = Captured::lines(&[fill, check]);
    while !host.source.input.is_empty() {
        assert_eq!(picobox_runtime::run(&mut vm, &mut host).unwrap(), RunOutcome::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.output), "-1\n");
}

/// A private mapping of an image file past its end, the file grown after
/// (its pages from the image, as when it was mapped: zeros past the end),
/// written there into a frame 16 MiB of 'x' freed, finds no 'x'.
#[test]
fn a_private_page_past_an_image_files_end_reads_zero() {
    let script = "import ctypes, os
libc = ctypes.CDLL(None)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
fd = os.open('/etc/os-release', os.O_RDWR)
assert os.fstat(fd).st_size < 4096
PROT_RW, MAP_PRIVATE = 3, 2
p = libc.mmap(None, 8192, PROT_RW, MAP_PRIVATE, fd, 0)
os.ftruncate(fd, 8192)
b = bytearray(b'x' * (16 << 20))
del b
ctypes.memset(p + 4096, 1, 1)
print(ctypes.string_at(p + 4096, 4096).count(b'x'))";
    let out = python(script);
    assert_eq!(out.output, "0\n");
}

/// An image file's page mapped privately, read and then written, is copied:
/// the image holds its frames for good, with no reference count, so a
/// write to one always copies it (`frame::has_other_holders`), and the file
/// reads as before.
#[test]
fn a_private_write_to_an_image_page_read_first_copies_it() {
    let script = "import mmap
f = open('/usr/local/bin/python3', 'rb')
m = mmap.mmap(f.fileno(), 4096, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ | mmap.PROT_WRITE)
print(m[0])
m[0] = 1
print(m[0], open('/usr/local/bin/python3', 'rb').read(1)[0])";
    let out = python(script);
    assert_eq!((out.output.as_str(), out.exit), ("127\n1 127\n", Exit::Code(0)));
}

/// Writing beyond a hole reserves only the written pages, in a file larger
/// than RAM. A mapping keeps its frame as the gap fills. A write so far
/// past the data that its slots could use up the kernel heap's room is
/// ENOSPC, and the run goes on: at 300 GiB, where the slots would fit but
/// not their block, and at 1 TiB, in a file already that long.
#[test]
fn sparse_writes() {
    let script = "import errno, mmap, os
fd = os.open('/tmp/sparse', os.O_CREAT | os.O_RDWR)
far = 10 << 30
os.pwrite(fd, b'x', far)
assert os.pread(fd, 4, far - 3) == bytes(3) + b'x'
os.pwrite(fd, b'ab', 8192)
m = mmap.mmap(fd, 12288)
assert m[8192] == 97
os.write(fd, bytes(8193))
assert m[8192:8194] == bytes(1) + b'b'
os.ftruncate(fd, 4096)
os.ftruncate(fd, far + 1)
assert os.pread(fd, 1, far) == bytes(1)
assert m[8193] == 0
os.pwrite(fd, b'y', 8193)
assert m[8193] == 121

def is_full(at):
    try:
        os.pwrite(fd, b'x', at)
    except OSError as e:
        return e.errno == errno.ENOSPC
assert is_full(300 << 30)
assert os.fstat(fd).st_size == far + 1
os.ftruncate(fd, 1 << 40)
assert is_full((1 << 40) - 1)
os.pwrite(fd, b'z', 4096)
assert os.pread(fd, 1, 4096) == b'z'
with mmap.mmap(fd, 16384, flags=mmap.MAP_PRIVATE) as p:
    os.ftruncate(fd, 4096)
    m[8192] = 99
    assert p[8192] == p[12288] == 0
    os.pwrite(fd, b'z', 12288)
    assert p[12288] == 122

fd = os.open('/usr/local/lib/libpython3.15.so.1.0', os.O_RDWR)
base = os.pread(fd, 12288, 0)
os.pwrite(fd, bytes(4096), 8192)
assert os.pread(fd, 12288, 0) == base[:8192] + bytes(4096)
os.ftruncate(fd, 4096)
os.ftruncate(fd, 12288)
assert os.pread(fd, 12288, 0) == base[:4096] + bytes(8192)";
    assert_eq!(python(script).exit, Exit::Code(0));
}

/// The kernel heap is outside RAM, so `-m` doesn't bound it: in 128 MiB,
/// 200 pipes each holding 1 MiB (on the heap) are kept, and more, until
/// the heap's room is used up, end the run as RAM used up does (137),
/// not a panic, the same in the replay.
#[test]
fn the_heap_is_not_bounded_by_ram_and_its_room_used_up_ends_the_run() {
    let script = "python3 -c 'import os, resource
resource.setrlimit(resource.RLIMIT_NOFILE, (4096, 4096))
pipes = []
for i in range(2000):
    r, w = os.pipe()
    os.write(w, b\"x\" * (1 << 20))
    pipes.append((r, w))
    if i == 199:
        print(\"200 kept\", flush=True)
'";
    let expected = Outcome { output: "200 kept\n".into(), exit: Exit::Code(137) };
    assert_eq!(in_128_mib(script), expected);
}

/// More than 1 GiB is there to use (cargo building tokio needs it): a
/// program touches 1.25 GiB. Here, not in mmap.rs, so it runs once, not
/// in debug too.
#[test]
fn more_than_a_gib_is_there() {
    let out = python("b'x' * (5 << 28)");
    assert_eq!(out.exit, Exit::Code(0), "{}", out.output);
}

/// A program's page fault that finds RAM all used ends its process, as
/// SIGKILL would (137), not the run: under a shell in 128 MiB,
/// a child filling a GiB dies, and the shell prints its next line and
/// runs a second command.
#[test]
fn out_of_memory_kills_the_faulter() {
    let script = "python3 -c \"b'x' * (1 << 30)\"; echo $?; python3 -c 'print(6 * 7)'";
    assert_eq!(in_128_mib(script), Outcome { output: "137\n42\n".into(), exit: Exit::Code(0) });
}

/// RAM used up while the kernel copies into a program's memory (a read
/// into a fresh buffer, as Python's f.read() makes) ends that process too,
/// not the run: the read fails, and the process dies on its way back.
#[test]
fn out_of_memory_in_a_kernel_copy_kills_the_reader() {
    let read = "python3 -c \"open('/dev/zero', 'rb').read(1 << 30)\"";
    let script = format!("{read}; echo $?; python3 -c 'print(6 * 7)'");
    assert_eq!(in_128_mib(&script), Outcome { output: "137\n42\n".into(), exit: Exit::Code(0) });
}

/// The one that dies is the one that faulted, not the largest, as Linux's
/// OOM killer would pick: a hog fills memory to 16 MiB free and sleeps,
/// and a second shell that then grows a string to 32 MiB is killed; the
/// hog ends as it would have.
#[test]
fn out_of_memory_kills_the_faulter_not_the_hog() {
    let script = "python3 -c \"import os, time
b = b'x' * (os.sysconf('SC_AVPHYS_PAGES') * 4096 - (16 << 20))
print('full', flush=True)
time.sleep(10)\" &
sleep 1
sh -c 's=x; for i in $(seq 25); do s=$s$s; done; echo touched'
echo toucher $?
wait $!
echo hog $?";
    let expected = "full\ntoucher 137\nhog 0\n";
    assert_eq!(in_128_mib(script), Outcome { output: expected.into(), exit: Exit::Code(0) });
}

/// An exec whose new stack finds RAM all used ends the run cleanly (137),
/// never a kernel panic: half done, it has no program to return an error
/// to. The shell's child shares its pages with the shell, so dropping
/// them frees nothing, and its 1.5 MiB of arguments can't fit.
#[test]
fn an_exec_out_of_memory_ends_the_run() {
    let script = "s=x; for i in $(seq 16); do s=$s$s; done
python3 -c \"import os, time
b = b'x' * (os.sysconf('SC_AVPHYS_PAGES') * 4096 - (256 << 10))
print('full', flush=True)
time.sleep(10)\" &
sleep 1
/bin/true $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s $s
echo exec $?";
    let got = in_128_mib(script);
    assert_eq!(got.exit, Exit::Code(137), "{}", got.output);
}

/// Once the two ends meet, a program takes the frames files freed at the
/// other end: in 128 MiB, a 48 MiB file written and removed, then a
/// program allocating more than is untouched gets those frames, reads back
/// what it wrote, and leaves as much free as before, the same in replay.
#[test]
fn a_program_takes_files_frees_once_the_ends_meet() {
    let free = "python3 -c \"import os; print(os.sysconf('SC_AVPHYS_PAGES') >> 8)\"";
    let file = "head -c 50331648 /dev/zero > /tmp/f; rm /tmp/f";
    let fill = "python3 -c \"import os
n = os.sysconf('SC_AVPHYS_PAGES') * 4096 - (24 << 20)
b = bytearray(b'x') * n
print(b.count(b'x') == n)\"";
    let out = in_128_mib(&format!("{free}; {file}; {fill}; echo $?; {free}"));
    let lines: Vec<&str> = out.output.lines().collect();
    assert_eq!((&lines[1..3], out.exit), (&["True", "0"][..], Exit::Code(0)), "{}", out.output);
    let (before, after): (i64, i64) = (lines[0].parse().unwrap(), lines[3].parse().unwrap());
    assert!((before - after).abs() <= 1, "free MiB {before}, then {after}");
}

/// A copy-on-write copy that can't be had ends the process writing: a
/// parent fills two thirds of free memory and forks, and the child that
/// writes every page dies (status 9); the parent sees its own pages kept.
#[test]
fn out_of_memory_kills_a_child_copying_on_write() {
    let script = "python3 -c 'import mmap, os
n = os.sysconf(\"SC_AVPHYS_PAGES\") * 2 // 3 * 4096
m = mmap.mmap(-1, n, mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
m[::4096] = b\"x\" * (n // 4096)
pid = os.fork()
if pid == 0:
    m[::4096] = b\"y\" * (n // 4096)
    os._exit(0)
print(os.waitpid(pid, 0)[1], m[:1])'";
    let expected = "9 b'x'\n";
    assert_eq!(in_128_mib(script), Outcome { output: expected.into(), exit: Exit::Code(0) });
}

/// With no free pages an image write leaves no change. With room for
/// part of the file a shared mapping writes a prefix, then faults.
#[test]
fn copyup_full() {
    let script = r#"python3 -c '
import errno, mmap, os, signal
f = "/usr/local/lib/libpython3.15.so.1.0"
fd = os.open(f, os.O_RDWR)
m = mmap.mmap(fd, 0)
original = os.pread(fd, len(m), 0)[::4096]
fill = os.open("/tmp/fill", os.O_CREAT | os.O_WRONLY)
block = bytes(1048576)
try:
    while True:
        os.write(fill, block)
except OSError as e:
    assert e.errno == errno.ENOSPC
try:
    os.write(fd, b"x")
except OSError as e:
    assert e.errno == errno.ENOSPC
else:
    os._exit(1)
os.ftruncate(fill, os.fstat(fill).st_size - len(block))
assert os.pread(fd, 1, 0) == original[:1]
assert f.encode() not in open("/proc/diff", "rb").read()
pid = os.fork()
if not pid:
    for i, b in enumerate(original):
        m[i * 4096] = b ^ 1
    os._exit(1)
status = os.waitpid(pid, 0)[1]
os.ftruncate(fill, 0)
assert status == signal.SIGBUS
after = os.pread(fd, len(m), 0)[::4096]
n = sum(x != y for x,y in zip(after, original))
assert 0 < n < len(original)
assert after == bytes(b ^ 1 for b in original[:n]) + original[n:]'"#;
    assert_eq!(in_128_mib(script).exit, Exit::Code(0));
}

/// RAM's size is `-m`'s, as /proc/meminfo's MemTotal shows it.
#[test]
fn mem_total_is_ram_s_size() {
    let expected = "MemTotal:         131072 kB\n";
    let out = in_128_mib("grep MemTotal /proc/meminfo");
    assert_eq!(out, Outcome { output: expected.into(), exit: Exit::Code(0) });
}

/// `script` run by sh on the python image in 128 MiB, recorded and
/// replayed (`vm_header`): the replay must match, console and all, the
/// same process killed.
fn in_128_mib(script: &str) -> Outcome {
    let run = BootConfig { ram: 128 << 20, ..test_run(&["sh", "-c", script], &[&PATH], "/") };
    let header = picobox_runtime::journal::Header { publish: true, image: String::new(), run };
    vm_header(image(&reference("python")), &header, None).0
}

/// A file from the image is never written where the image is (files.md's
/// I1). Writes use guest RAM, so the host copies no read-only image
/// pages. Freed frames read as zeros when reused.
#[test]
fn image_files_are_copied_not_written() {
    let python = image(&reference("python"));
    let env = ["PATH=/usr/local/bin:/usr/bin:/bin"];
    let mut vm = boot(python, &test_run(&["sh"], &env, "/"));
    let lib = "/usr/lib/x86_64-linux-gnu/libcrypto.so.3";
    let write = format!("dd if=/dev/urandom of={lib} bs=1M count=6 conv=notrunc 2>/dev/null\n");
    let map = "python3 -c \"import mmap; f = open('/etc/passwd', 'r+b'); \
        m = mmap.mmap(f.fileno(), 0); m[:4]; m[:4] = b'ROOT'; \
        print(open('/etc/passwd', 'rb').read(4))\"\n";
    let mut host = Captured::lines(&[&write, map]);
    while !host.source.input.is_empty() {
        assert_eq!(picobox_runtime::run(&mut vm, &mut host).unwrap(), RunOutcome::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.output), "b'ROOT'\n");
    let copied = image_copies(&vm) >> 10;
    assert_eq!(copied, 0, "the host copied {copied} KiB of the image");
    let perms: Vec<String> = smaps(&vm)
        .lines()
        .filter_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            let kernel = words.last().is_some_and(|path| is_kernel_file(path));
            let image = words[0].contains('-') && words.len() == 6 && !kernel;
            image.then(|| words[1].to_owned())
        })
        .collect();
    assert!(!perms.is_empty() && perms.iter().all(|p| p == "r--p"), "the image mapped {perms:?}");
    let check = format!(
        "rm {lib}; python3 -c \"import mmap; m = mmap.mmap(-1, 64 << 20); \
        print(m[:].count(0) == len(m))\"\n"
    );
    let mut host = Captured::lines(&[&check]);
    assert_eq!(picobox_runtime::run(&mut vm, &mut host).unwrap(), RunOutcome::Paused);
    assert_eq!(String::from_utf8_lossy(&host.source.output), "True\n");
}

/// A private mapping of an unchanged image file finds its pages in the
/// image from where it was when mapped (`mm::Map::Private`), so after a write
/// to the file even a page it never read before reads the image's byte
/// (unlike Linux), at any offset in the file; one mapped after the
/// write reads the copy's. libcrypto is over 4 MiB.
#[test]
fn a_private_mapping_keeps_the_image() {
    let script = "import mmap, os
fd = os.open('/usr/lib/x86_64-linux-gnu/libcrypto.so.3', os.O_RDWR)
at = 4 << 20
old = os.pread(fd, 1, at)
shared = mmap.mmap(fd, 4096, flags=mmap.MAP_SHARED, prot=mmap.PROT_READ, offset=at)
assert shared[:1] == old
assert b'libcrypto.so.3' not in open('/proc/diff', 'rb').read()
before = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
before[:1]
tail = mmap.mmap(fd, 4096, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ, offset=at)
os.pwrite(fd, b'Z' if old != b'Z' else b'Y', at)
assert shared[:1] != old
assert b'libcrypto.so.3' in open('/proc/diff', 'rb').read()
after = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
# After truncation there are no RAM frames, but new mappings must
# still see writes made before the first fault.
other = os.open('/bin/sh', os.O_RDWR)
os.ftruncate(other, 0)
os.ftruncate(other, 4096)
regrown = mmap.mmap(other, 4096, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
os.pwrite(other, b'X', 0)
assert regrown[:2] == b'X' + bytes(1)
print(before[at:at + 1] == old, tail[:1] == old, after[at:at + 1] != old)";
    let out = python(script);
    assert_eq!(out.output, "True True True\n");
}

/// An image file with two names, written, gives its copy's frames back
/// once, when both go, even if the second name is first looked up after
/// the first is gone; while mapped, only when unmapped. Removed unwritten,
/// a file gives nothing back: the image's pages are never freed.
#[test]
fn a_hard_linked_image_file_is_freed() {
    use tests_common::{Content::*, image_with, vm_console};
    const MIB: i64 = 4;
    let big = vec![b'x'; (MIB as usize) << 20];
    let files = [
        ("a", File(&big, 0o644)),
        ("a2", Link("a")),
        ("m", File(&big, 0o644)),
        ("m2", Link("m")),
        ("u", File(&big, 0o644)),
    ];
    let script = "import mmap, os
mib = lambda: free() >> 10
before = mib()
os.remove('/u')
print(mib() - before)
open('/a', 'r+b').write(b'y' * (2 << 20))
before = mib()
os.remove('/a')
links = os.stat('/a2').st_nlink
copy = open('/a2', 'rb').read(1) == b'y'
os.remove('/a2')
print(links, copy, mib() - before)
open('/m', 'r+b').write(b'y')
f = open('/m2', 'r+b')
m = mmap.mmap(f.fileno(), 0)
before = mib()
assert m[::4096].count(b'x') == len(m) // 4096 - 1
with mmap.mmap(f.fileno(), 0, flags=mmap.MAP_PRIVATE) as private:
    assert private[::4096] == m[::4096]
    assert before - mib() <= 1
    m[4096] = 1
    assert private[4096] == 1
    private[4096] = 2
    m[4096] = 3
    assert private[4096] == 2 and os.pread(f.fileno(), 1, 4096) == bytes([3])
for i in range(4096, len(m), 4096): m[i] = ord('x')
before = mib()
os.remove('/m')
os.remove('/m2')
mapped = mib() - before
same = m[:1] == b'y' and m[1:].count(b'x') == len(m) - 1
m.close()
f.close()
print(mapped, same, mib() - before)";
    let script = format!("{FREE}{script}");
    // Python's copies of the file (its slices) are mapped, and unmapped
    // when freed: under 32 MiB, glibc's moving threshold puts them in its
    // heap, kept, once one was unmapped.
    let env = [PATH.as_str(), "MALLOC_MMAP_THRESHOLD_=65536"];
    let image = image_with("python", "linked", &files);
    let out = vm_console(&image, &["python3", "-c", &script], &env, "/", None).0;
    let words: Vec<&str> = out.output.split_whitespace().collect();
    assert_eq!(words.len(), 7, "{}", out.output);
    let (unwritten, links, copy, freed) = (words[0], words[1], words[2], words[3]);
    let (mapped, same, unmapped) = (words[4], words[5], words[6]);
    assert_eq!((links, copy, same), ("1", "True", "True"), "{}", out.output);
    let mib = |n: &str| n.parse::<i64>().unwrap();
    assert!(mib(unwritten).abs() <= 1, "freed {unwritten} MiB of an unwritten image file");
    let all = MIB - 1..=MIB + 1;
    assert_eq!(mib(freed), 2, "only overwritten pages are freed");
    assert!(mib(mapped).abs() <= 1, "freed {mapped} MiB while mapped");
    assert!(all.contains(&mib(unmapped)), "freed {unmapped} MiB of {MIB} once unmapped");
}

/// How a "kernel" of `code` (instructions the VMM starts at, which read no
/// boot block; at most a page, then the real kernel's boot page tables)
/// ends: refused, why.
fn refused(code: &[u8]) -> String {
    match ended(code) {
        Exit::Violation(why) => why,
        exit => panic!("{exit:?}"),
    }
}

/// How a "kernel" of `code` (as `refused`'s) ends.
fn ended(code: &[u8]) -> Exit {
    let memory = 64 << 20;
    let run = BootConfig { ram: memory, ..test_run(&[], &[], "/") };
    let boot = run.boot_block(false);
    // The "kernel" in a file, page-padded, as a VM maps it (`Vm::new`).
    let thread = std::thread::current().id();
    let path = std::env::temp_dir().join(format!("pbox-refused-{}-{thread:?}", std::process::id()));
    let mut file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    let slot = picobox_abi::KERNEL_SLOT.0;
    let (start, end) = picobox_abi::BOOT_PAGE_TABLES;
    let tables = &picobox_runtime::KERNEL[(start - slot) as usize..(end - slot) as usize];
    let padding = vec![0; (start - slot) as usize - code.len()];
    let kernel = [code, &padding, tables].concat();
    let len = kernel.len();
    std::io::Write::write_all(&mut file, &kernel).unwrap();
    let mut image = image(&reference("busybox")).for_vm(data()).unwrap();
    image.kernel = (std::os::fd::AsRawFd::as_raw_fd(&file), len);
    let mut vm = Vm::new(&image, &boot).unwrap();
    match picobox_runtime::run(&mut vm, &mut picobox_runtime::live::Live::new(Captured::default()))
        .unwrap()
    {
        RunOutcome::Exited(exit) => exit,
        ran => panic!("{ran:?}"),
    }
}

/// The run's end is a halt with its code in rax: a byte, a program's exit
/// code; `KERNEL_PANIC`, the kernel's panic; anything else is refused.
#[test]
fn a_halt_ends_the_run_by_its_code() {
    let halt = |rax: u64| [&[0x48, 0xb8][..], &rax.to_le_bytes(), &[0xf4]].concat(); // movabs rax; hlt
    assert_eq!(ended(&halt(255)), Exit::Code(255));
    assert_eq!(ended(&halt(picobox_abi::KERNEL_PANIC)), Exit::KernelPanic);
    let why = refused(&halt(picobox_abi::KERNEL_PANIC + 1));
    assert!(why.starts_with("a halt the kernel never makes: rax 257"), "{why}");
}

/// A guest read of the image's slot where no file is (here the room past
/// the metadata, just below the layers) ends the run, refused, as one
/// outside guest memory does: the host keeps it reserved and unreadable,
/// so nothing else of the host's is there, and KVM_RUN fails EFAULT.
#[test]
fn a_read_between_the_images_files_ends_the_run() {
    let mut code = vec![0x48, 0xb8]; // movabs rax, the page below the layers
    code.extend((picobox_abi::DIRECT_MAP + picobox_abi::LAYERS - 4096).to_le_bytes());
    code.extend([0x8a, 0x00, 0xf4]); // mov al, [rax]; hlt
    let why = refused(&code);
    assert!(why.contains("a guest access to the image's unmapped room"), "{why}");
}

/// A guest write to the image ends the run, refused, where the host would
/// have copied the page unseen: the image is in a read-only memory slot.
/// The guest is a "kernel" that writes its first byte, then halts.
#[test]
fn a_write_to_the_image_ends_the_run() {
    for base in [picobox_abi::META, picobox_abi::LAYERS] {
        let mut code = vec![0x48, 0xb8]; // movabs rax, its first byte
        code.extend((picobox_abi::DIRECT_MAP + base).to_le_bytes());
        code.extend([0xc6, 0x00, 0x01, 0xf4]); // mov byte [rax], 1; hlt
        let why = refused(&code);
        assert!(why.contains("an exit no guest of ours makes: MmioWrite"), "{base:#x}: {why}");
    }
}

/// The guest reads and writes its own MSRs only (`GUEST_MSRS`), so a
/// copy's saved state has all the guest set: a read of another (the APIC
/// base) is refused, one of its own (LSTAR) goes on, and a wrmsr of EFER,
/// which the VMM sets, is refused.
#[test]
fn an_msr_not_the_guests_is_refused() {
    let rdmsr = |msr: u32| [&[0xb9][..], &msr.to_le_bytes(), &[0x0f, 0x32, 0xf4]].concat(); // mov ecx; rdmsr; hlt
    let why = refused(&rdmsr(0x1b));
    assert!(why.contains("X86Rdmsr"), "{why}");
    assert_eq!(ended(&rdmsr(picobox_abi::MSR_LSTAR)), Exit::Code(0));
    const EFER: u32 = 0xc000_0080;
    let mut wrmsr = [&[0xb9][..], &EFER.to_le_bytes()].concat(); // mov ecx, EFER
    wrmsr.extend([0x31, 0xc0, 0x31, 0xd2, 0x0f, 0x30, 0xf4]); // xor eax; xor edx; wrmsr; hlt
    let why = refused(&wrmsr);
    assert!(why.contains("X86Wrmsr"), "{why}");
}

/// A guest whose request is none the kernel makes (here an op past the
/// calls', 99) is refused at its call: the VM ends, why said, before the
/// host is asked anything.
#[test]
fn a_request_the_kernel_never_makes_is_refused() {
    let mut code = vec![0x48, 0xb8]; // movabs rax, the request's op, in the direct map
    code.extend((picobox_abi::DIRECT_MAP + picobox_abi::HYPERCALL_AREA.0).to_le_bytes());
    code.extend([0xc7, 0x00, 99, 0, 0, 0]); // mov dword [rax], 99
    code.extend([0xba, 0x10, 0, 0, 0, 0xb8, 16, 0, 0, 0]); // mov edx, the port; mov eax, a head's length
    code.extend([0xef, 0xf4]); // out dx, eax; hlt
    let why = refused(&code);
    assert!(why.starts_with("a request the kernel never makes: op 99"), "{why}");
}

/// The kernel's half of the address space is mapped global (with CR4.PGE),
/// so a switch between processes keeps its TLB entries.
#[test]
fn kernel_pages_are_global() {
    use picobox_abi::*;
    const PRESENT: u64 = 1 << 0;
    const GLOBAL: u64 = 1 << 8;
    const TABLE_ENTRIES: usize = 512;
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    let vm = boot(image(&reference("busybox")), &test_run(&["true"], &[], "/"));
    let ram = place(&vm).start;
    let table = |phys: u64| unsafe {
        std::slice::from_raw_parts((ram + phys as usize) as *const u64, TABLE_ENTRIES)
    };
    let pml4 = table(BOOT_PAGE_TABLES.0);
    let pages: Vec<u64> = (pml4[TABLE_ENTRIES / 2..].iter().filter(|e| *e & PRESENT != 0))
        .flat_map(|e| table(e & ADDR_MASK).iter().filter(|e| *e & PRESENT != 0).copied())
        .collect();
    assert!(!pages.is_empty() && pages.iter().all(|e| e & GLOBAL != 0));
}

/// Guest RAM starts on a 2 MiB boundary in the host, so KVM can map its
/// 2 MiB host pages as such.
#[test]
fn ram_is_aligned_for_2_mib_pages() {
    let vm = boot(image(&reference("busybox")), &test_run(&["true"], &[], "/"));
    assert_eq!(place(&vm).start % (2 << 20), 0);
    assert_eq!(vm.image_place().start as usize % picobox_abi::HUGE_PAGE_SIZE as usize, 0);
}

/// The kernel's part and RAM's first and top 2 MiB are never in 2 MiB host
/// pages, whatever the host's THP mode, as little of them is used: smaps'
/// VmFlags `nh` there; `hg` in RAM between them.
#[test]
fn the_kernels_part_and_rams_ends_are_not_huge_pages() {
    let vm = boot(image(&reference("busybox")), &test_run(&["true"], &[], "/"));
    let memory = place(&vm);
    let huge = picobox_abi::HUGE_PAGE_SIZE as usize;
    let ram = memory.start + picobox_abi::RAM_START as usize..memory.end;
    let smaps = smaps(&vm);
    let parse = |hex| usize::from_str_radix(hex, 16).unwrap();
    // The VmFlags of the mapping holding `at`.
    let flags = |at: usize| -> Vec<&str> {
        let mut holds = false;
        for line in smaps.lines() {
            let range = line.split_whitespace().next().and_then(|r| r.split_once('-'));
            if let Some((from, to)) = range {
                holds = parse(from) <= at && at < parse(to);
            }
            if let (true, Some(flags)) = (holds, line.strip_prefix("VmFlags:")) {
                return flags.split_whitespace().collect();
            }
        }
        panic!("no mapping at {at:#x}:\n{smaps}");
    };
    let heap = memory.start + picobox_abi::HEAP.0 as usize;
    let rams_ends = [ram.start, ram.start + huge - 1, ram.end - huge, ram.end - 1];
    for small in [memory.start, heap, ram.start - 1].into_iter().chain(rams_ends) {
        let at = small - memory.start;
        assert!(flags(small).contains(&"nh"), "{at:#x}: {:?}", flags(small));
    }
    for big in [ram.start + huge, ram.end - huge - 1] {
        let at = big - memory.start;
        assert!(flags(big).contains(&"hg"), "{at:#x}: {:?}", flags(big));
    }
}

/// The kernel is mapped into its slot copy-on-write from its file, not
/// copied at each start: after a run, the mapping holds the pages the
/// guest wrote (.data, .bss) as copies, and its code as the file's.
#[test]
fn the_kernel_is_mapped_not_copied() {
    let mut vm = boot(image(&reference("busybox")), &test_run(&["/bin/true"], &[], "/"));
    let mut host = Captured::lines(&[]);
    assert_eq!(
        picobox_runtime::run(&mut vm, &mut host).unwrap(),
        RunOutcome::Exited(Exit::Code(0))
    );
    let smaps = smaps(&vm);
    let mut lines = smaps.lines().skip_while(|l| !is_kernel_file(l));
    assert!(lines.next().is_some(), "no mapping of the kernel's file:\n{smaps}");
    let field = |lines: &[&str], name: &str| -> usize {
        let line = lines.iter().find(|l| l.starts_with(name)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    // Its fields, up to the next mapping's first line (a '-' in its first word).
    let header = |l: &&str| l.split_whitespace().next().unwrap().contains('-');
    let fields: Vec<&str> = lines.take_while(|l| !header(l)).collect();
    let (rss, copied) = (field(&fields, "Rss:"), field(&fields, "Anonymous:"));
    assert!(copied * 4 < rss, "the kernel's pages copied: {copied} of {rss} KiB");
}

/// The host's copies of the image's pages `vm` wrote, in bytes: anonymous
/// memory in its mappings of the image's files (smaps' header lines with
/// a path), not the kernel's (`store/mapped.rs`), whose writes are RAM's.
fn image_copies(vm: &Vm) -> usize {
    let smaps = smaps(vm);
    let mut file = false;
    let mut kb = 0;
    for line in smaps.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words[0].contains('-') {
            let kernel = words.last().is_some_and(|path| is_kernel_file(path));
            file = words.len() == 6 && !kernel;
        } else if file && words[0] == "Anonymous:" {
            kb += words[1].parse::<usize>().unwrap();
        }
    }
    kb << 10
}

/// The kernel's console takes nothing from the run: a journal recorded
/// with it or without replays the same with it or without. Fifteen
/// hundred distinct paths missing under /proc (each a `missing` line),
/// then a file written until the 64 MiB are full: the pages it got are
/// what the heap left.
#[test]
fn the_console_is_no_part_of_a_run() {
    let script = "i=0; while [ $i -lt 1500 ]; do cat /proc/nothing$i 2>/dev/null; i=$((i+1)); done
dd if=/dev/zero of=/f bs=4k count=100000 2>&1";
    let busybox = image(&reference("busybox"));
    let run = BootConfig { ram: 64 << 20, ..test_run(&["sh", "-c", script], &["PATH=/bin"], "/") };
    let header = picobox_runtime::journal::Header { publish: true, image: String::new(), run };
    for recorded in [false, true] {
        let (first, journal) = record(busybox, &header, Captured::default(), recorded);
        assert!(first.0.output.contains("records out"), "{}", first.0.output);
        for console in [false, true] {
            let again = replay(busybox, &journal, console).0;
            assert_eq!(first.0, again, "the console recorded {recorded:?}, replayed {console:?}");
        }
    }
}

/// Whether `line` (an smaps header's, or its path) ends in the kernel's
/// file (`store/mapped.rs`), mapped into its slot.
fn is_kernel_file(line: &str) -> bool {
    line.ends_with(&format!("/kernel/{}", picobox_runtime::KERNEL_DIGEST))
}

/// asyncio's self-pipe queues a byte per thread-safe callback. Plain writes
/// from one sender share storage until the next control message or sender.
#[test]
fn unix_stream_burst() {
    let script = "import os, socket, struct
a, b = socket.socketpair()
before = free()
for _ in range(8192):
    a.sendall(b'x')
assert before - free() < 512
pid = os.fork()
if not pid:
    a.sendall(b'y')
    os._exit(0)
assert os.waitpid(pid, 0)[1] == 0
b.setsockopt(socket.SOL_SOCKET, socket.SO_PASSCRED, 1)
for expected, sender in [(b'x' * 8192, os.getpid()), (b'y', pid)]:
    data, control, _, _ = b.recvmsg(8193, 256)
    assert data == expected
    assert struct.unpack('iii', control[0][2])[0] == sender";
    let out = python(&format!("{FREE}{script}"));
    assert_eq!(out.exit, Exit::Code(0), "{}", out.output);
}

/// A script replaces argv[0]. Each interpreter adds its own argument.
/// Empty and non-UTF-8 arguments must survive both exec and /proc.
#[test]
fn exec_argument_bytes() {
    let script = r##"import os, subprocess, sys
for path, line in [('/tmp/q', b'#!/bin/echo a b\n'), ('/tmp/s', b'#!/tmp/q x y\0ignored\n')]:
    open(path, 'wb').write(line)
    os.chmod(path, 0o755)
args = [b'foo', b'', b'\xff', b'']
out = subprocess.check_output([b'wrong', *args], executable='/tmp/s')
assert out == b'a b /tmp/q x y /tmp/s foo  \xff \n', out
code = "import os, sys; assert os.environb[b'X'] == b'\\xff'; sys.stdout.buffer.write(open('/proc/self/cmdline', 'rb').read())"
out = subprocess.check_output([sys.executable, '-S', '-c', code, *args], env={b'X': b'\xff'})
assert out.endswith(b'\0' + b'\0'.join(args) + b'\0'), out"##;
    let out = python(script);
    assert_eq!(out.exit, Exit::Code(0), "{}", out.output);
}
