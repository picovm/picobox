//! Forking a VM: a copy in a new process, its guest memory the host's
//! copy-on-write copy. Its own binary, so that no other test's threads are
//! running when the process forks.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;
use wl::store::EARLIEST;
use worldline_eval::{image, spec};
use worldline_vmm::{BOOT_STDIN, Exit, Host, Vm};

/// Stdin in chunks, where `None` pauses the VM; the output kept.
#[derive(Default)]
struct Script {
    input: VecDeque<Option<Vec<u8>>>,
    output: Vec<u8>,
}

impl Host for Script {
    fn console(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.output.extend(bytes);
        Ok(())
    }
    fn log(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(Some(chunk)) = self.input.front_mut() else {
            self.input.pop_front();
            return Err(io::ErrorKind::Interrupted.into());
        };
        let n = buf.len().min(chunk.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        chunk.drain(..n);
        if chunk.is_empty() {
            self.input.pop_front();
        }
        Ok(n)
    }
    fn net(&mut self, _: &[u8], _: &mut [u8]) -> io::Result<usize> {
        unreachable!()
    }
}

/// A shell writes a line to a file, and the VM forks while it waits for
/// the next: each copy then appends its own and sees only its own, so
/// guest memory and the vCPU went over, and the copies are apart.
#[test]
fn fork() {
    let busybox = image(spec()["busybox"]["image"].as_str().unwrap());
    let script = "read a; echo $a > /tmp/f; read b; echo $b >> /tmp/f; cat /tmp/f";
    let cmd = ["sh", "-c", script];
    let mut vm = Vm::new(busybox, &cmd, &["PATH=/bin"], "/", EARLIEST, BOOT_STDIN).unwrap();
    let mut host = Script::default();
    host.input.extend([Some(b"before\n".to_vec()), None]);
    assert_eq!(vm.run(&mut host).unwrap(), Exit::Paused);

    let (mut from_child, mut to_parent) = UnixStream::pair().unwrap();
    let start = Instant::now();
    let child = vm.fork().unwrap();
    let forked = start.elapsed();
    let branch = if child { "child" } else { "parent" };
    host.input
        .push_back(Some(format!("{branch}\n").into_bytes()));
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
    assert_eq!(String::from_utf8_lossy(&host.output), "before\nparent\n");
    assert_eq!(String::from_utf8_lossy(&theirs), "before\nchild\n");
}

/// Fork's costs against how much guest memory is in use: the original's
/// time to fork, the copy's to be ready, a command's time before and
/// after (copy-on-write faults), and what the copy owns. A measurement:
/// `cargo test --release --test fork -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement"]
fn fork_costs() {
    let busybox = image(spec()["busybox"]["image"].as_str().unwrap());
    let shell = ["sh", "-c", "while read c; do eval \"$c\"; done"];
    println!(
        "MB used | huge | fork (orig) | copy ready | write before | after (orig) | (copy) | copy owns"
    );
    for mb in [0, 64, 256] {
        let mut vm = Vm::new(busybox, &shell, &["PATH=/bin"], "/", EARLIEST, BOOT_STDIN).unwrap();
        let mut host = Script::default();
        let command = |vm: &mut Vm, host: &mut Script, c: &str| {
            host.input
                .extend([Some(format!("{c}\n").into_bytes()), None]);
            let start = Instant::now();
            assert_eq!(vm.run(host).unwrap(), Exit::Paused);
            start.elapsed()
        };
        let fill = format!("dd if=/dev/zero of=/tmp/fill bs=1M count={mb} 2>/dev/null");
        command(&mut vm, &mut host, &fill);
        // Writing 16 MB: after a fork, its pages are copied on write.
        let write = "dd if=/dev/zero of=/tmp/w bs=1M count=16 2>/dev/null; rm /tmp/w";
        let before = command(&mut vm, &mut host, write);
        let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
        let huge = rollup
            .lines()
            .find(|l| l.starts_with("AnonHugePages"))
            .unwrap();
        let huge = huge
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap()
            / 1024;
        let (mut from_child, mut to_parent) = UnixStream::pair().unwrap();
        let start = Instant::now();
        let child = vm.fork().unwrap();
        let forked = start.elapsed();
        let after = command(&mut vm, &mut host, write);
        if child {
            let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
            let kb = |name: &str| -> u64 {
                let line = rollup.lines().find(|l| l.starts_with(name)).unwrap();
                line.split_whitespace().nth(1).unwrap().parse().unwrap()
            };
            let report = format!("{:?} {:?} {}", forked, after, kb("Private_Dirty:"));
            let _ = to_parent.write_all(report.as_bytes());
            unsafe { libc::_exit(0) };
        }
        drop(to_parent);
        let mut report = String::new();
        from_child.read_to_string(&mut report).unwrap();
        let [ready, copy_after, kb] = report.split(' ').collect::<Vec<_>>()[..] else {
            panic!("{report}")
        };
        println!(
            "{mb:>7} | {huge:>4} | {forked:>11.2?} | {ready:>10} | {before:>12.2?} | {after:>12.2?} | {copy_after:>6} | {kb} kB"
        );
    }
}
