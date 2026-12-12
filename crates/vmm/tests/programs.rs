//! Runs the test programs (crates/guest-tests/src/bin/) in the VM. Cargo
//! builds them for their own target, as an artifact dev-dependency.
//!
//! In the VM, a program runs as /prog on an image that also holds FIXTURE
//! under /; natively, it runs in a temporary directory holding FIXTURE.
//! Programs use relative paths, so both see the same files.

use std::process::Command;
use std::{env, fs, os::unix};
use worldline_image::{Builder, Node};
use worldline_vmm::Exit;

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

#[derive(Debug, PartialEq)]
struct Outcome {
    output: String,
    exit: Exit,
}

fn run_in_vm(program: &str) -> Outcome {
    let mut tree = Builder::default();
    tree.insert("prog", Node::file(&fs::read(program).unwrap(), 0o755));
    for (path, f) in FIXTURE {
        let node = match f {
            Fixture::File(data, mode) => Node::file(data, *mode),
            Fixture::Symlink(target) => Node::symlink(target),
        };
        tree.insert(path, node);
    }
    let mut output = Vec::new();
    let exit = worldline_vmm::run(&tree.build(), &["/prog"], &[], &mut output).unwrap();
    Outcome {
        output: String::from_utf8_lossy(&output).into(),
        exit,
    }
}

fn run_natively(program: &str) -> Outcome {
    let name = program.rsplit('/').next().unwrap();
    let dir = env::temp_dir().join(format!("worldline-{}-{name}", std::process::id()));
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
    let result = Command::new(program).current_dir(&dir).output().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome {
        output: String::from_utf8_lossy(&result.stdout).into(),
        exit: Exit::Code(code as u8),
    }
}

/// Run in the VM twice; both runs must match exactly.
fn run_deterministically(program: &str) -> Outcome {
    let first = run_in_vm(program);
    assert_eq!(
        first,
        run_in_vm(program),
        "{program}: two runs in the VM differ"
    );
    first
}

/// The program must behave in the VM exactly as it does natively.
fn assert_same_as_host(program: &str) {
    assert_eq!(
        run_deterministically(program),
        run_natively(program),
        "{program}: VM vs. host"
    );
}

fn assert_kernel_panics(program: &str) {
    assert_eq!(run_deterministically(program).exit, Exit::KernelPanic);
}

#[test]
fn hello() {
    assert_same_as_host(program!("hello"));
}

#[test]
fn enosys() {
    assert_same_as_host(program!("enosys"));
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
fn undefined_instruction_panics_kernel() {
    assert_kernel_panics(program!("udf"));
}

#[test]
fn timer_access_panics_kernel() {
    assert_kernel_panics(program!("timer"));
}
