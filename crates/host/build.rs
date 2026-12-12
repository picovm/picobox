//! nook embeds the kernel (lib.rs's KERNEL): built here, by cargo, for its
//! own bare-metal target, into target/kernel/ (a directory of its own: the
//! cargo running this holds target/'s lock). The kernel is linked as an
//! ELF, kept for its symbols (the benchmark harness's profiler), beside the flat binary
//! nook embeds, copied from it, so that the two match by construction.

use linux_raw_sys::elf_uapi::{SHF_ALLOC, SHT_NOBITS, elf64_hdr, elf64_shdr};
use std::env;
use std::path::Path;
use std::process::Command;

include!("sources.rs");

fn main() {
    // Read when run, not built in with env!: cargo shares this script's
    // binary and its run among the trees building into one target dir
    // (the instruction count's base checkout and this tree, under CARGO_TARGET_DIR).
    let root = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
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
    let kernel = elf.with_extension("bin");
    // The flat binary, as `objcopy -O binary` writes it: each section loaded
    // with bytes in the file at its address less the first's, gaps zeroed;
    // and the .bss after it as zeros, so that its length is all the kernel
    // takes (lib.rs checks that the boot block is past it: a debug kernel's
    // .bss had run into the boot block, a panic at boot with no log).
    let image = std::fs::read(&elf).unwrap();
    let read = |at: u64| image[at as usize..].as_ptr();
    let header = unsafe { read(0).cast::<elf64_hdr>().read_unaligned() };
    let sections: Vec<elf64_shdr> = (0..header.e_shnum as u64)
        .map(|i| header.e_shoff + i * size_of::<elf64_shdr>() as u64)
        .map(|at| unsafe { read(at).cast::<elf64_shdr>().read_unaligned() })
        .filter(|s| s.sh_flags & SHF_ALLOC as u64 != 0 && s.sh_size > 0)
        .collect();
    let base = sections.iter().map(|s| s.sh_addr).min().unwrap();
    let mut flat = Vec::new();
    for s in sections {
        let (to, from, len) =
            ((s.sh_addr - base) as usize, s.sh_offset as usize, s.sh_size as usize);
        flat.resize(flat.len().max(to + len), 0);
        if s.sh_type != SHT_NOBITS {
            flat[to..to + len].copy_from_slice(&image[from..from + len]);
        }
    }
    // Written aside, then renamed: another build of this crate (test.sh's
    // clippy beside its build) may be reading the flat binary into its nook
    // meanwhile.
    let written = elf.with_extension(format!("bin.{}", std::process::id()));
    std::fs::write(&written, flat).unwrap();
    std::fs::rename(&written, &kernel).unwrap();
    println!("cargo:rustc-env=KERNOOK_KERNEL={}", kernel.display());
    println!("cargo:rustc-env=KERNOOK_SOURCES={}", sources_hash(&root));
    // Absolute, not relative to the package: then a run in another tree
    // differs in them, and cargo runs this again for this tree.
    for source in SOURCES {
        println!("cargo:rerun-if-changed={}", root.join(source).display());
    }
}
