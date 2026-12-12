//! Memory a live environment frees goes back to the host: what it holds is
//! what it uses, not what it once used, so many fit on a machine.

use std::collections::VecDeque;
use std::io;
use wl::store::EARLIEST;
use worldline_eval::{image, reference};
use worldline_vmm::{BOOT_STDIN, Exit, Host, Vm};

/// Stdin a line at a time; when the lines run out, the VM pauses.
struct Lines(VecDeque<&'static str>);

impl Host for Lines {
    fn console(&mut self, _: &[u8]) -> io::Result<()> {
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
    assert_eq!(vm.run(&mut Lines([dd].into())).unwrap(), Exit::Paused);
    let held = vm.resident() >> 20;
    assert!(held < 64, "the host holds {held} MiB");
}
