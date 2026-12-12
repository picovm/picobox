//! The test programs (tests/syscalls/programs/src/bin, `guest`): built here, by
//! cargo, for the bare-metal target, into target/guest/ (a directory of
//! its own: the cargo running this holds target/'s lock), and only when
//! they change, not each time a test asks for one.

use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let dir = root.join("target/guest");
    let mut cargo = Command::new(env::var("CARGO").unwrap());
    cargo.args(["build", "--release", "-p", "kernook-syscall-programs"]);
    cargo.args(["--target", "x86_64-unknown-none", "--target-dir"]).arg(&dir);
    // Static and not position-independent: they run where they are
    // linked, with no loader to apply relocations.
    cargo.env("CARGO_ENCODED_RUSTFLAGS", "-Crelocation-model=static").env_remove("RUSTFLAGS");
    // Under `cargo clippy`, not clippy's output (as crates/host/build.rs).
    for wrapper in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CLIPPY_ARGS"] {
        cargo.env_remove(wrapper);
    }
    assert!(cargo.current_dir(&root).status().unwrap().success(), "building the guest programs");
    let bins = dir.join("x86_64-unknown-none/release");
    println!("cargo:rustc-env=KERNOOK_GUEST={}", bins.canonicalize().unwrap().display());
    for path in ["tests/syscalls/programs", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
}
