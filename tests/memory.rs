//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine. What a
//! program gets again reads as zero, whatever the host did with it.

use host::store::EARLIEST;
use worldline_tests::{Captured, boot, image, reference, resident, smaps};
use worldline_vmm::{Exit, Run};

/// A shell runs `dd` with a 128 MiB buffer and waits for its next command:
/// the host then holds far less than the 128 MiB the guest touched (the
/// kernel keeps 32 MiB of what it freed).
#[test]
fn freed_memory_goes_back() {
    let busybox = image(&reference("busybox"));
    let mut vm = boot(busybox, &["sh"], &["PATH=/bin"], "/", true);
    let dd = "dd if=/dev/zero of=/dev/null bs=128M count=1 2>/dev/null\n";
    assert_eq!(vm.run(&mut Captured::lines(&[dd])).unwrap(), Exit::Paused);
    let held = resident(&vm) >> 20;
    assert!(held < 96, "the host holds {held} MiB");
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
/// programs, as docker's does), mostly in 2 MiB host pages. Deleted, its
/// pages go back to the host, but the 32 MiB the disk keeps for the next
/// step (`frame::give_back`).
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
    let mut vm = host::boot(busybox, &run, true).unwrap();
    let file = "dd if=/dev/zero of=/f bs=1M count=1024 2>/dev/null && echo file\n";
    let program = "dd if=/dev/zero of=/dev/null bs=200M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[file, program]);
    while !host.input.is_empty() {
        assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.output), "file\n0\n");
    assert!(resident(&vm) >> 20 > 1024, "the file isn't on the disk");
    // In 2 MiB host pages: more than RAM's 256 MiB of them are the disk's.
    let huge: usize = (smaps(&vm).lines())
        .filter_map(|l| l.strip_prefix("AnonHugePages:"))
        .map(|v| v.trim().trim_end_matches(" kB").parse::<usize>().unwrap())
        .sum();
    assert!(huge >> 10 > 512, "the disk's new pages are in {} MiB of huge pages", huge >> 10);
    assert_eq!(vm.run(&mut Captured::lines(&["rm /f\n"])).unwrap(), Exit::Paused);
    let held = resident(&vm) >> 20;
    assert!(held < 96, "the host holds {held} MiB");
}

/// The kernel's half of the address space is mapped global (with CR4.PGE),
/// so a switch between processes keeps its TLB entries: a pipe's round
/// trip between two takes 24% fewer guest cycles.
#[test]
fn kernel_pages_are_global() {
    const PRESENT: u64 = 1;
    const GLOBAL: u64 = 1 << 8;
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    let vm = boot(image(&reference("busybox")), &["true"], &[], "/", false);
    let ram = vm.memory()[0].start;
    let table =
        |phys: u64| unsafe { std::slice::from_raw_parts((ram + phys as usize) as *const u64, 512) };
    let pml4 = table(worldline_abi::PAGE_TABLES);
    let pages: Vec<u64> = (pml4[256..].iter().filter(|e| *e & PRESENT != 0))
        .flat_map(|e| table(e & ADDR_MASK).iter().filter(|e| *e & PRESENT != 0).copied())
        .collect();
    assert!(!pages.is_empty() && pages.iter().all(|e| e & GLOBAL != 0));
}
