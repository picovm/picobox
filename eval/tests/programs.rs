//! Runs the test programs (eval/guest-tests/src/bin/, built by cargo for
//! their own target as an artifact dev-dependency) in the VM and natively.
//!
//! In the VM, a program runs as /prog on an image that also holds FIXTURE
//! under /; natively, it runs in a directory holding FIXTURE. Programs use
//! relative paths, so both see the same files.

use std::path::Path;
use std::process::Command;
use std::{fs, os::unix};
use worldline_eval::{Outcome, native, vm, vm_log};
use worldline_image::{Builder, Node};
use worldline_vmm::{Exit, Mmap};

/// Path of a test program, e.g. `program!("hello")`.
macro_rules! program {
    ($name:literal) => {
        env!(concat!("CARGO_BIN_FILE_WORLDLINE_GUEST_TESTS_", $name))
    };
}

enum Fixture {
    File(&'static [u8], u32),
    Symlink(&'static str),
}

const FIXTURE: &[(&str, Fixture)] = &[
    ("data/hello.txt", Fixture::File(b"hello world\n", 0o644)),
    ("data/sub/inner.txt", Fixture::File(b"inner\n", 0o600)),
    ("data/link", Fixture::Symlink("hello.txt")),
];

fn run_in_vm(program: &str) -> Outcome {
    vm(&image_of(program), &["/prog"])
}

/// An image with `program` as /prog and FIXTURE: written to a file and
/// mapped, as wl run does with images.
fn image_of(program: &str) -> Mmap {
    let name = program.rsplit('/').next().unwrap();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.image"));
    let mut tree = Builder::new(fs::File::create(&path).unwrap()).unwrap();
    let prog = tree.file(fs::File::open(program).unwrap()).unwrap();
    tree.insert("prog", Node::new(prog, 0o755));
    for (path, f) in FIXTURE {
        let node = match f {
            Fixture::File(data, mode) => Node::new(tree.file(*data).unwrap(), *mode),
            Fixture::Symlink(target) => Node::symlink(target),
        };
        tree.insert(path, node);
    }
    tree.finish().unwrap();
    Mmap::image(&path).unwrap()
}

fn run_natively(program: &str) -> Outcome {
    let name = program.rsplit('/').next().unwrap();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fixture-{name}"));
    let _ = fs::remove_dir_all(&dir); // left by a failed run
    for (path, f) in FIXTURE {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match f {
            Fixture::File(data, mode) => {
                fs::write(&path, data).unwrap();
                fs::set_permissions(&path, unix::fs::PermissionsExt::from_mode(*mode)).unwrap();
            }
            Fixture::Symlink(target) => unix::fs::symlink(target, &path).unwrap(),
        }
    }
    let outcome = native(Command::new(program).current_dir(&dir), "");
    fs::remove_dir_all(&dir).unwrap();
    outcome
}

/// The program must behave in the VM exactly as it does natively.
fn assert_same_as_host(program: &str) {
    assert_eq!(
        run_in_vm(program),
        run_natively(program),
        "{program}: VM vs. host"
    );
}

fn assert_kernel_panics(program: &str) {
    assert_eq!(run_in_vm(program).exit, Exit::KernelPanic);
}

#[test]
fn hello() {
    assert_same_as_host(program!("hello"));
}

#[test]
fn enosys() {
    assert_same_as_host(program!("enosys"));
    // Called twice, logged once.
    let (_, log) = vm_log(&image_of(program!("enosys")), &["/prog"], &[], "/", None);
    assert_eq!(log.matches("unimplemented syscall 999").count(), 1, "{log}");
}

#[test]
fn regs() {
    assert_same_as_host(program!("regs"));
}

#[test]
fn bigwrite() {
    assert_same_as_host(program!("bigwrite"));
}

#[test]
fn files() {
    assert_same_as_host(program!("files"));
}

#[test]
fn tls() {
    assert_same_as_host(program!("tls"));
}

#[test]
fn writes() {
    assert_same_as_host(program!("writes"));
}

#[test]
fn undefined_instruction_panics_kernel() {
    assert_kernel_panics(program!("udf"));
}

#[test]
fn rdtsc_reads_virtual_time() {
    assert_same_as_host(program!("timer"));
}

/// Only Intel's KVM can trap RDRAND (AMD has no intercept for it).
#[test]
fn rdrand_panics_kernel() {
    if !fs::read_to_string("/proc/cpuinfo")
        .unwrap()
        .contains("GenuineIntel")
    {
        return;
    }
    assert_kernel_panics(program!("rdrand"));
}

#[test]
fn mmap() {
    assert_same_as_host(program!("mmap"));
}

#[test]
fn fork() {
    assert_same_as_host(program!("fork"));
}

#[test]
fn exec() {
    assert_same_as_host(program!("exec"));
}

#[test]
fn threads() {
    assert_same_as_host(program!("threads"));
}

#[test]
fn epoll() {
    assert_same_as_host(program!("epoll"));
}

#[test]
fn avx() {
    assert_same_as_host(program!("avx"));
}
