//! Runs the test programs (crates/guest-tests/src/bin/) in the VM. They are
//! built here, on first use, for their own bare-metal target.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::{env, fs};
use worldline_vmm::Exit;

const TARGET: &str = "aarch64-unknown-none";

/// Build the guest test programs once and return their directory.
fn programs_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target_dir = root.join("target/guest");
        let status = Command::new(env::var("CARGO").unwrap_or("cargo".into()))
            .args(["build", "--release", "-p", "worldline-guest-tests", "--target", TARGET])
            .arg("--target-dir")
            .arg(&target_dir)
            .current_dir(&root)
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTFLAGS")
            .status()
            .expect("failed to run cargo");
        assert!(status.success(), "building the guest test programs failed");
        target_dir.join(TARGET).join("release")
    })
}

fn program(name: &str) -> PathBuf {
    programs_dir().join(name)
}

#[derive(Debug, PartialEq)]
struct Outcome {
    output: String,
    exit: Exit,
}

fn run_in_vm(name: &str) -> Outcome {
    let program = fs::read(program(name)).unwrap();
    let mut output = Vec::new();
    let exit = worldline_vmm::run(&program, &mut output).unwrap();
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
