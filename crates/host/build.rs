//! wl embeds the kernel (lib.rs's KERNEL): built here, by cargo, for its
//! own bare-metal target, into target/kernel/ (a directory of its own: the
//! cargo running this holds target/'s lock).

use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = root.join("target/kernel");
    let release = env::var("PROFILE").unwrap() == "release";
    let mut cargo = Command::new(env::var("CARGO").unwrap());
    cargo.args(["build", "-p", "worldline-kernel", "--target", "x86_64-unknown-none"]);
    cargo.arg("--target-dir").arg(&dir).current_dir(&root);
    if release {
        cargo.arg("--release");
    }
    // Not this build's flags (the host's): the kernel runs where it is
    // linked, with nothing to apply relocations, so its code needn't be
    // position-independent (the target's default), which costs size and
    // GOT loads; rustc then links it non-PIE too.
    cargo.env("CARGO_ENCODED_RUSTFLAGS", "-Crelocation-model=static").env_remove("RUSTFLAGS");
    // Under `cargo clippy` this build runs through clippy-driver, whose
    // output would be the kernel embedded until a source changed.
    for wrapper in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CLIPPY_ARGS"] {
        cargo.env_remove(wrapper);
    }
    assert!(cargo.status().unwrap().success(), "building the kernel");
    let profile = if release { "release" } else { "debug" };
    let kernel = dir.join("x86_64-unknown-none").join(profile).join("worldline-kernel");
    println!("cargo:rustc-env=WORLDLINE_KERNEL={}", kernel.display());
    for path in ["crates/kernel", "crates/abi", "crates/image", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
}
