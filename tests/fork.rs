//! Forking a VM (`Vm::save`, then `Snapshot::resume` in the child): a
//! copy in a new process, its guest memory the host's copy-on-write copy.
//! Its own binary, so that no other test's threads are running when the
//! process forks.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;
use worldline_tests::{Captured, boot, image, reference};
use worldline_vmm::Exit;

/// A shell writes a line to a file, and 200 MiB (on the disk, past the
/// image), and the VM forks while it waits for the next line: each copy
/// then appends its own to that file and to one from the image (written
/// in place), writes 300 MiB more (on its own disk), and sees only its
/// own, so guest memory, the disk, and the vCPU went over, and the copies
/// are apart.
#[test]
fn fork() {
    let busybox = image(&reference("busybox"));
    let script = "read a; echo $a > /tmp/f; dd if=/dev/zero of=/tmp/big bs=1M count=200; \
        read b; echo $b >> /tmp/f; echo $b >> /etc/passwd; \
        dd if=/dev/zero of=/tmp/more bs=1M count=300; cat /tmp/f; tail -1 /etc/passwd; \
        wc -c < /tmp/big";
    let cmd = ["sh", "-c", script];
    let mut vm = boot(busybox, &cmd, &["PATH=/bin"], "/", true);
    let mut host = Captured::lines(&["before\n"]);
    assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);

    let (mut from_child, mut to_parent) = UnixStream::pair().unwrap();
    let start = Instant::now();
    let state = vm.save().unwrap();
    let child = unsafe { libc::fork() } == 0;
    if child {
        vm = vm.snapshot(state).resume().unwrap(); // a KVM VM of its own
    }
    let forked = start.elapsed();
    let branch = if child { "child" } else { "parent" };
    host.input.push_back(Some(format!("{branch}\n").into_bytes()));
    host.output.clear();
    let exit = vm.run(&mut host).unwrap();
    if child {
        let _ = to_parent.write_all(&host.output);
        unsafe { libc::_exit(0) }; // not back into the test harness
    }
    drop(to_parent);
    let mut theirs = Vec::new();
    from_child.read_to_end(&mut theirs).unwrap();
    println!("fork: {forked:?}");
    assert_eq!(exit, Exit::Code(0));
    let out = |b: &str| format!("before\n{b}\n{b}\n209715200\n");
    assert_eq!(String::from_utf8_lossy(&host.output), out("parent"));
    assert_eq!(String::from_utf8_lossy(&theirs), out("child"));
}
