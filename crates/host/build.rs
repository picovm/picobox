//! nook embeds the kernel (lib.rs's KERNEL): built here, by cargo, for its
//! own bare-metal target, into target/kernel/ (a directory of its own: the
//! cargo running this holds target/'s lock).

use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // KERNOOK_PROFILE=1: a kernel for `nook run --profile`
    // (the measurements): frame pointers, for the profiler's call
    // chains, and debug info, for the profiler's inlined functions;
    // linked as an ELF (crates/kernel/build.rs), from which the flat binary
    // nook embeds is copied, so that the two match by construction.
    let profiling = env::var("KERNOOK_PROFILE").is_ok_and(|v| v == "1");
    println!("cargo:rerun-if-env-changed=KERNOOK_PROFILE");
    let dir = root.join(if profiling { "target/kernel-profile" } else { "target/kernel" });
    let release = env::var("PROFILE").unwrap() == "release";
    let mut cargo = Command::new(env::var("CARGO").unwrap());
    cargo.args(["build", "-p", "kernook-kernel", "--target", "x86_64-unknown-none"]);
    cargo.arg("--target-dir").arg(&dir).current_dir(&root);
    if release {
        cargo.arg("--release");
    }
    // Not this build's flags (the host's): the kernel runs where it is
    // linked, with nothing to apply relocations, so its code needn't be
    // position-independent (the target's default), which costs size and
    // GOT loads; rustc then links it non-PIE too.
    let mut flags = String::from("-Crelocation-model=static");
    if profiling {
        flags += "\x1f-Cforce-frame-pointers=yes";
        cargo.env("CARGO_PROFILE_RELEASE_DEBUG", "true"); // dev builds have it
    }
    cargo.env("CARGO_ENCODED_RUSTFLAGS", flags).env_remove("RUSTFLAGS");
    // Under `cargo clippy` this build runs through clippy-driver, whose
    // output would be the kernel embedded until a source changed.
    for wrapper in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CLIPPY_ARGS"] {
        cargo.env_remove(wrapper);
    }
    assert!(cargo.status().unwrap().success(), "building the kernel");
    let profile = if release { "release" } else { "debug" };
    let mut kernel = dir.join("x86_64-unknown-none").join(profile).join("kernook-kernel");
    if profiling {
        let elf = kernel.clone();
        kernel.set_extension("bin");
        let objcopy =
            Command::new("objcopy").args(["-O", "binary"]).arg(&elf).arg(&kernel).status();
        assert!(objcopy.unwrap().success(), "objcopy (binutils) of the profiling kernel");
    }
    println!("cargo:rustc-env=KERNOOK_KERNEL={}", kernel.display());
    for path in ["crates/kernel", "crates/abi", "crates/image", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
}
