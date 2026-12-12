//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine. What a
//! program gets again reads as zero, whatever the host did with it.

use wl::store::EARLIEST;
use worldline_eval::{Script, image, reference};
use worldline_vmm::{BOOT_STDIN, Exit, Vm};

/// A shell runs `dd` with a 128 MiB buffer and waits for its next command:
/// the host then holds far less than the 128 MiB the guest touched (the
/// kernel keeps 32 MiB of what it freed).
#[test]
fn freed_memory_goes_back() {
    let busybox = image(&reference("busybox"));
    let mut vm = Vm::new(
        busybox,
        &["sh"],
        &["PATH=/bin"],
        "/",
        EARLIEST,
        BOOT_STDIN,
        worldline_vmm::RAM_SIZE,
    )
    .unwrap();
    let dd = "dd if=/dev/zero of=/dev/null bs=128M count=1 2>/dev/null\n";
    assert_eq!(vm.run(&mut Script::lines(&[dd])).unwrap(), Exit::Paused);
    let held = vm.resident() >> 20;
    assert!(held < 64, "the host holds {held} MiB");
}

/// A step fills 256 MiB and exits; the next maps 256 MiB, made of the
/// frames it freed (given back lazily, so the host may still hold the
/// old data), and finds no trace of it.
#[test]
fn reused_memory_reads_zero() {
    let python = image(&reference("python"));
    let env = ["PATH=/usr/local/bin:/usr/bin:/bin"];
    let mut vm =
        Vm::new(python, &["sh"], &env, "/", EARLIEST, BOOT_STDIN, worldline_vmm::RAM_SIZE).unwrap();
    let fill = "python3 -c \"bytearray(b'x' * (256 << 20))\"\n";
    let check = "python3 -c \"import mmap; print(mmap.mmap(-1, 256 << 20).find(b'x'))\"\n";
    let mut host = Script::lines(&[fill, check]);
    while !host.input.is_empty() {
        assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.output), "-1\n");
}

/// A shell waiting for its first command holds little: the low 2 MiB host
/// pages, where the kernel and its heap start, would hold most of it.
#[test]
fn an_idle_shell_is_small() {
    let busybox = image(&reference("busybox"));
    let mut vm = Vm::new(
        busybox,
        &["sh"],
        &["PATH=/bin"],
        "/",
        EARLIEST,
        BOOT_STDIN,
        worldline_vmm::RAM_SIZE,
    )
    .unwrap();
    assert_eq!(vm.run(&mut Script::lines(&[])).unwrap(), Exit::Paused);
    let held = vm.resident() >> 10;
    assert!(held < 4 << 10, "the host holds {held} KiB");
}
