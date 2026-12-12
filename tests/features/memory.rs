//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine. What a
//! program gets again reads as zero, whatever the host did with it.

use host::store::EARLIEST;
use host::{Exit, Run, Vm};
use kernook_tests::{Captured, boot, image, reference, vm};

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
    let mut vm = boot(python, &["sh"], &env, "/", true);
    let fill = "python3 -c \"bytearray(b'x' * (256 << 20))\"\n";
    let check = "python3 -c \"import mmap; print(mmap.mmap(-1, 256 << 20).find(b'x'))\"\n";
    let mut host = Captured::lines(&[fill, check]);
    while !host.input.is_empty() {
        assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.output), "-1\n");
}

/// A shell waiting for its first command holds little: less than one 2 MiB
/// host page, which where the kernel and its heap start, or at the top of
/// RAM where its pages start, would hold alone. (Usually about 430 KiB;
/// over 1 MiB, now and then, under a full test run.)
#[test]
fn an_idle_shell_is_small() {
    let busybox = image(&reference("busybox"));
    let mut vm = boot(busybox, &["sh"], &["PATH=/bin"], "/", true);
    assert_eq!(vm.run(&mut Captured::lines(&[])).unwrap(), Exit::Paused);
    let held = resident(&vm) >> 10;
    // Flaky under heavy load (a known gap): when it fails, say where.
    assert!(held < 2 << 10, "the host holds {held} KiB:\n{}", smaps(&vm));
}

/// Files are on the disk, not in RAM: with 256 MiB of RAM a 1 GiB file
/// fits, and a program beside it can still have 200 MiB (`-m` limits
/// programs, as docker's does), mostly in 2 MiB host pages. Once the
/// program has exited and the file is deleted, their pages go back to the
/// host, but the 32 MiB each of RAM and the disk keeps for the next step
/// (`frame::give_back`).
#[test]
fn files_are_on_the_disk() {
    let busybox = image(&reference("busybox"));
    let run = Run {
        cmd: vec!["sh".into()],
        env: vec!["PATH=/bin".into()],
        cwd: "/".into(),
        time: EARLIEST,
        stdin: true,
        memory: 256 << 20,
    };
    let mut vm = host::boot(busybox, &run, host::Log::On).unwrap();
    let file = "dd if=/dev/zero of=/f bs=1M count=1024 2>/dev/null && echo file\n";
    let program = "dd if=/dev/zero of=/dev/null bs=200M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[file, program]);
    while !host.input.is_empty() {
        assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.output), "file\n0\n");
    assert!(resident(&vm) >> 20 > 1024, "the file isn't on the disk");
    assert_eq!(vm.run(&mut Captured::lines(&["rm /f\n"])).unwrap(), Exit::Paused);
    let held = resident(&vm) >> 20;
    assert!(held < 96, "the host holds {held} MiB");
}

/// The kernel's half of the address space is mapped global (with CR4.PGE),
/// so a switch between processes keeps its TLB entries: a pipe's round
/// trip between two takes 24% fewer guest cycles.
#[test]
fn kernel_pages_are_global() {
    use kernook_abi::{PAGE_TABLES, PRESENT, TABLE_ENTRIES};
    const GLOBAL: u64 = 1 << 8;
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    let vm = boot(image(&reference("busybox")), &["true"], &[], "/", false);
    let ram = vm.memory()[0].start;
    let table = |phys: u64| unsafe {
        std::slice::from_raw_parts((ram + phys as usize) as *const u64, TABLE_ENTRIES)
    };
    let pml4 = table(PAGE_TABLES);
    let pages: Vec<u64> = (pml4[TABLE_ENTRIES / 2..].iter().filter(|e| *e & PRESENT != 0))
        .flat_map(|e| table(e & ADDR_MASK).iter().filter(|e| *e & PRESENT != 0).copied())
        .collect();
    assert!(!pages.is_empty() && pages.iter().all(|e| e & GLOBAL != 0));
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

/// The sum of `field` (in kB) over the mappings in `smaps`.
pub fn kb(smaps: &str, field: &str) -> usize {
    let values = smaps.lines().filter_map(|l| l.strip_prefix(field)?.strip_prefix(':'));
    values.map(|v| v.trim().trim_end_matches(" kB").parse::<usize>().unwrap()).sum()
}

/// /proc/self/smaps' lines for `vm`'s guest RAM and disk: each of their
/// mappings, and what the host holds of it.
pub fn smaps(vm: &Vm) -> String {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let memory = vm.memory();
    let parse = |hex| usize::from_str_radix(hex, 16).unwrap();
    let mut out = String::new();
    let mut inside = false;
    for line in smaps.lines() {
        let range = line.split_whitespace().next().and_then(|r| r.split_once('-'));
        // Only a mapping's first line has a '-' in its first word.
        if let Some((from, to)) = range {
            inside = memory.iter().any(|m| parse(from) < m.end && parse(to) > m.start);
        }
        if inside {
            out += line;
            out.push('\n');
        }
    }
    out
}
