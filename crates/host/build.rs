//! nook embeds the kernel (lib.rs's KERNEL): built here, by cargo, for its
//! own bare-metal target, into target/kernel/ (a directory of its own: the
//! cargo running this holds target/'s lock). The kernel is linked as an
//! ELF, kept for its symbols (the benchmark harness's profiler), beside the flat binary
//! nook embeds, copied from it, so that the two match by construction.

use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // KERNOOK_PROFILE=1: a kernel for `nook run --profile`'s call chains
    // and lines (the measurements): frame pointers, and debug info for
    // the profiler's lines and inlined functions.
    let profiling = env::var("KERNOOK_PROFILE").is_ok_and(|v| v == "1");
    println!("cargo:rerun-if-env-changed=KERNOOK_PROFILE");
    let dir = root.join(if profiling { "target/kernel-profile" } else { "target/kernel" });
    let release = env::var("PROFILE").unwrap() == "release";
    let profile = if release { "release" } else { "debug" };
    // The inner cargo reads this profile's settings from the environment
    // too, but cargo reruns this script only on the variables named here:
    // each one cargo reads (the instruction count keys its counts by them).
    let name = if release { "RELEASE" } else { "DEV" };
    let settings = [
        "OPT_LEVEL",
        "DEBUG",
        "SPLIT_DEBUGINFO",
        "STRIP",
        "DEBUG_ASSERTIONS",
        "OVERFLOW_CHECKS",
        "LTO",
        "PANIC",
        "INCREMENTAL",
        "CODEGEN_UNITS",
        "RPATH",
    ];
    for setting in settings {
        println!("cargo:rerun-if-env-changed=CARGO_PROFILE_{name}_{setting}");
    }
    println!("cargo:rerun-if-env-changed=CARGO_INCREMENTAL");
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
    let elf = dir.join("x86_64-unknown-none").join(profile).join("kernook-kernel");
    assert!(
        packed(&std::fs::read(&elf).unwrap()),
        "the kernel's ELF pads between its sections, which its flat copy would keep: \
         crates/kernel/build.rs links it at page size 1"
    );
    let kernel = elf.with_extension("bin");
    let objcopy = Command::new("objcopy").args(["-O", "binary"]).arg(&elf).arg(&kernel).status();
    assert!(objcopy.unwrap().success(), "objcopy (binutils) of the kernel's ELF");
    println!("cargo:rustc-env=KERNOOK_KERNEL={}", kernel.display());
    for path in ["crates/kernel", "crates/abi", "crates/image", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
}

/// Whether each section `objcopy -O binary` copies from the ELF64 `elf`
/// (loaded, with contents) is as far from the first in the file as in
/// memory. objcopy puts each at its address less the first's, so the flat
/// copy then has no more padding than the file, which lld packs: it is
/// what `--oformat=binary` links (checked byte for byte, 2026-11-12).
fn packed(elf: &[u8]) -> bool {
    const SECTION_HEADERS: usize = 0x28; // e_shoff
    const HEADER_SIZE: usize = 0x3a; // e_shentsize
    const HEADER_COUNT: usize = 0x3c; // e_shnum
    // A section header's fields.
    const TYPE: usize = 4;
    const FLAGS: usize = 8;
    const ADDR: usize = 0x10;
    const OFFSET: usize = 0x18;
    const SIZE: usize = 0x20;
    const SHT_NOBITS: u64 = 8;
    const SHF_ALLOC: u64 = 2;
    let word = |at: usize, len: usize| {
        elf[at..at + len].iter().rev().fold(0, |n: u64, &b| n << 8 | u64::from(b))
    };
    let at = word(SECTION_HEADERS, 8) as usize;
    let size = word(HEADER_SIZE, 2) as usize;
    let headers = (0..word(HEADER_COUNT, 2) as usize).map(|i| at + i * size);
    let copied = headers.filter(|&h| {
        word(h + TYPE, 4) != SHT_NOBITS
            && word(h + FLAGS, 8) & SHF_ALLOC != 0
            && word(h + SIZE, 8) > 0
    });
    let shifts: std::collections::HashSet<u64> =
        copied.map(|h| word(h + ADDR, 8).wrapping_sub(word(h + OFFSET, 8))).collect();
    shifts.len() == 1
}
