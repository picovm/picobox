//! Runs the test programs (crates/guest-tests/src/bin/) in the VM. Cargo
//! builds them for their own target, as an artifact dev-dependency.

use std::fs;
use std::process::Command;
use worldline_vmm::Exit;

/// Path of a test program, e.g. `program!("hello")`.
macro_rules! program {
    ($name:literal) => {
        env!(concat!("CARGO_BIN_FILE_WORLDLINE_GUEST_TESTS_", $name))
    };
}

#[derive(Debug, PartialEq)]
struct Outcome {
    output: String,
    exit: Exit,
}

fn run_in_vm(program: &str) -> Outcome {
    let mut output = Vec::new();
    let exit = worldline_vmm::run(&fs::read(program).unwrap(), &mut output).unwrap();
    Outcome {
        output: String::from_utf8_lossy(&output).into(),
        exit,
    }
}

fn run_natively(program: &str) -> Outcome {
    let result = Command::new(program).output().unwrap();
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
fn undefined_instruction_panics_kernel() {
    assert_kernel_panics(program!("udf"));
}

#[test]
fn timer_access_panics_kernel() {
    assert_kernel_panics(program!("timer"));
}
