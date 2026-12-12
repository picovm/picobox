//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine. What a
//! program gets again reads as zero, whatever the host did with it.

use host::store::EARLIEST;
use worldline_tests::{Captured, boot, image, ram_smaps, reference, resident};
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
    assert!(held < 64, "the host holds {held} MiB");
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
    assert!(held < 2 << 10, "the host holds {held} KiB:\n{}", ram_smaps(&vm));
}

/// Files' data and programs' pages are one pool: with 256 MiB of RAM, a
/// file too large fills it and gets ENOSPC (dd fails, the kernel goes
/// on), one of 200 MiB fits, and once it is deleted a program can have
/// that memory. (A file used to be one buffer, doubled as it grew, on a heap
/// that never shrank: it stopped near a third of RAM, and kept what it
/// had grown to.)
#[test]
fn files_and_programs_share_memory() {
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
    let full = "dd if=/dev/zero of=/f bs=1M count=300 2>/dev/null; echo $?; rm /f\n";
    let file = "dd if=/dev/zero of=/f bs=1M count=200 2>/dev/null && echo file\n";
    let program = "rm /f && dd if=/dev/zero of=/dev/null bs=200M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[full, file, program]);
    while !host.input.is_empty() {
        assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.output), "1\nfile\n0\n");
}
