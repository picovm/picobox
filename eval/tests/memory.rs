//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine. What a
//! program gets again reads as zero, whatever the host did with it.

use std::collections::VecDeque;
use std::io;
use wl::store::EARLIEST;
use worldline_eval::{image, reference};
use worldline_vmm::{BOOT_STDIN, Exit, Host, Vm};

/// Stdin a line at a time; when the lines run out, the VM pauses. The
/// output is kept.
struct Lines(VecDeque<&'static str>, Vec<u8>);

impl Host for Lines {
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.1.extend(bytes);
        Ok(())
    }
    fn log(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let line = self.0.pop_front().ok_or(io::ErrorKind::Interrupted)?;
        buf[..line.len()].copy_from_slice(line.as_bytes());
        Ok(line.len())
    }
    fn net(&mut self, _: &[u8], _: &mut [u8]) -> io::Result<usize> {
        unreachable!()
    }
}

/// A shell runs `dd` with a 128 MiB buffer and waits for its next command:
/// the host then holds far less than the 128 MiB the guest touched (the
/// kernel keeps 32 MiB of what it freed).
#[test]
fn freed_memory_goes_back() {
    let busybox = image(&reference("busybox"));
    let mut vm = Vm::new(busybox, &["sh"], &["PATH=/bin"], "/", EARLIEST, BOOT_STDIN).unwrap();
    let dd = "dd if=/dev/zero of=/dev/null bs=128M count=1 2>/dev/null\n";
    assert_eq!(vm.run(&mut Lines([dd].into(), vec![])).unwrap(), Exit::Paused);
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
    let mut vm = Vm::new(python, &["sh"], &env, "/", EARLIEST, BOOT_STDIN).unwrap();
    let fill = "python3 -c \"bytearray(b'x' * (256 << 20))\"\n";
    let check = "python3 -c \"import mmap; print(mmap.mmap(-1, 256 << 20).find(b'x'))\"\n";
    let mut host = Lines([fill, check].into(), vec![]);
    while !host.0.is_empty() {
        assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);
    }
    assert_eq!(String::from_utf8_lossy(&host.1), "-1\n");
}

/// A shell waiting for its first command holds little: the low 2 MiB host
/// pages, where the kernel and its heap start, would hold most of it.
#[test]
fn an_idle_shell_is_small() {
    let busybox = image(&reference("busybox"));
    let mut vm = Vm::new(busybox, &["sh"], &["PATH=/bin"], "/", EARLIEST, BOOT_STDIN).unwrap();
    assert_eq!(vm.run(&mut Lines([].into(), vec![])).unwrap(), Exit::Paused);
    let held = vm.resident() >> 10;
    assert!(held < 4 << 10, "the host holds {held} KiB");
}
