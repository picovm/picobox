//! Runs the test programs (tests/src/bin/) in the VM. They and the kernel
//! must be built first, for their own targets: `make test` does that.

use std::path::PathBuf;
use std::process::Command;
use std::{fs, str};
use vmm::Exit;

fn built(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target").join(path)
}

fn program(name: &str) -> PathBuf {
    built(&format!("aarch64-unknown-none/release/{name}"))
}

#[derive(Debug, PartialEq)]
struct Outcome {
    output: String,
    exit: Exit,
}

fn run_in_vm(name: &str) -> Outcome {
    let kernel = fs::read(built("aarch64-unknown-none-softfloat/release/kernel"))
        .expect("kernel not built; run `make test`");
    let program = fs::read(program(name)).expect("program not built; run `make test`");
    let mut output = Vec::new();
    let exit = vmm::run(&kernel, &program, &mut output).unwrap();
    Outcome { output: String::from_utf8_lossy(&output).into(), exit }
}

fn run_natively(name: &str) -> Outcome {
    let result = Command::new(program(name)).output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome {
        output: String::from_utf8_lossy(&result.stdout).into(),
        exit: Exit::Code(code as u8),
    }
}

/// Run in the VM twice; both runs must match exactly.
fn run_deterministically(name: &str) -> Outcome {
    let first = run_in_vm(name);
    assert_eq!(first, run_in_vm(name), "{name}: two runs in the VM differ");
    first
}

/// The program must behave in the VM exactly as it does natively.
fn assert_same_as_host(name: &str) {
    assert_eq!(run_deterministically(name), run_natively(name), "{name}: VM vs. host");
}

fn assert_kernel_panics(name: &str) {
    assert_eq!(run_deterministically(name).exit, Exit::KernelPanic);
}

#[test]
fn hello() {
    assert_same_as_host("hello");
}

#[test]
fn enosys() {
    assert_same_as_host("enosys");
}

#[test]
fn regs() {
    assert_same_as_host("regs");
}

#[test]
fn bigwrite() {
    assert_same_as_host("bigwrite");
}

#[test]
fn undefined_instruction_panics_kernel() {
    assert_kernel_panics("udf");
}

#[test]
fn timer_access_panics_kernel() {
    assert_kernel_panics("timer");
}
