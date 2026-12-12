//! nook embeds the kernel: cargo builds it for its own bare-metal target
//! (Cargo.toml's artifact dependency), as an ELF, kept for its symbols
//! (the benchmark harness's profiler); here it is copied flat beside it, into OUT_DIR, so
//! that the two match by construction.

use linux_raw_sys::elf_uapi::{
    ET_EXEC, SHF_ALLOC, SHT_NOBITS, SHT_SYMTAB, elf64_hdr, elf64_shdr, elf64_sym,
};
use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    let elf = Path::new(&env::var("OUT_DIR").unwrap()).join("kernook-kernel");
    std::fs::copy(env::var("CARGO_BIN_FILE_KERNOOK_KERNEL").unwrap(), &elf).unwrap();
    // The flat binary, as `objcopy -O binary` writes it: each section loaded
    // with bytes in the file at its address less the first's, gaps zeroed;
    // and the .bss after it as zeros, so that its length is all the kernel
    // takes (lib.rs checks that the boot block is past it: a debug kernel's
    // .bss had run into the boot block, a panic at boot with no log).
    let image = std::fs::read(&elf).unwrap();
    let read = |at: u64| image[at as usize..].as_ptr();
    let header = unsafe { read(0).cast::<elf64_hdr>().read_unaligned() };
    // Nothing relocates the kernel where it runs. RUSTFLAGS (or
    // CARGO_ENCODED_RUSTFLAGS) in the environment replaces
    // .cargo/config.toml's flags, its static relocation model among them.
    let pie = "the kernel is position-independent: RUSTFLAGS replaced .cargo/config.toml's";
    assert_eq!(header.e_type as u32, ET_EXEC, "{pie}");
    let headers: Vec<elf64_shdr> = (0..header.e_shnum as u64)
        .map(|i| header.e_shoff + i * size_of::<elf64_shdr>() as u64)
        .map(|at| unsafe { read(at).cast::<elf64_shdr>().read_unaligned() })
        .collect();
    let sections: Vec<&elf64_shdr> =
        headers.iter().filter(|s| s.sh_flags & SHF_ALLOC as u64 != 0 && s.sh_size > 0).collect();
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
    std::fs::write(elf.with_extension("bin"), flat).unwrap();
    // Where the kernel's trace probes (src/profile.rs): the addresses of
    // symbols, found by their whole v0-mangled name, `_RNv`, the path's
    // tags and the crate's hash (letters and digits), then the path in the
    // kernel crate; a static's may have a `.0` after.
    let symtab = headers.iter().find(|s| s.sh_type == SHT_SYMTAB).unwrap();
    let names = &image[headers[symtab.sh_link as usize].sh_offset as usize..];
    let symbols: Vec<(&[u8], u64)> = (0..symtab.sh_size / size_of::<elf64_sym>() as u64)
        .map(|i| read(symtab.sh_offset + i * size_of::<elf64_sym>() as u64))
        .map(|at| unsafe { at.cast::<elf64_sym>().read_unaligned() })
        .map(|s| (&names[s.st_name as usize..], s.st_value))
        .map(|(name, addr)| (&name[..name.iter().position(|&b| b == 0).unwrap()], addr))
        .collect();
    let symbol = |path: &str| {
        let path = format!("_14kernook_kernel{path}");
        let is = |name: &[u8]| {
            let name = name.strip_suffix(b".0").unwrap_or(name);
            let head = name.strip_suffix(path.as_bytes()).and_then(|h| h.strip_prefix(b"_RNv"));
            head.is_some_and(|head| head.iter().all(u8::is_ascii_alphanumeric))
        };
        symbols.iter().find(|(name, _)| is(name))
    };
    for (env, path) in [
        ("HANDLE_SYSCALL", "14handle_syscall"),
        ("MONOTONIC_NS", "4time12MONOTONIC_NS"),
        ("TASKS", "7process5TASKS"),
        ("RESCHEDULE", "5sched10reschedule"),
    ] {
        println!("cargo:rustc-env=KERNOOK_{env}={}", symbol(path).unwrap().1);
    }
    // The debug counters, where a debug kernel has them.
    for (env, path) in
        [("FRAMES_TAKEN", "5frame12FRAMES_TAKEN"), ("HEAP_ALLOCS", "5frame11HEAP_ALLOCS")]
    {
        if let Some((_, addr)) = symbol(path) {
            println!("cargo:rustc-env=KERNOOK_{env}={addr}");
        }
    }
    println!("cargo:rustc-env=KERNOOK_KERNEL_ELF={}", elf.display());
    // The commit nook is built from (`nook --version`), which the benchmarks check
    // against the tree's HEAD before it measures, "-dirty" after it if
    // nook's sources (the core's crates, this one, and the build's files)
    // have uncommitted changes, which the benchmarks refuse to measure. Run again
    // when HEAD moves: its file (a checkout, a detached HEAD) and its
    // reflog (a commit, a reset), a worktree's own two; and when one of
    // those sources changes.
    let git = |args: &[&str]| Command::new("git").args(args).output().unwrap().stdout;
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    let top = text(git(&["rev-parse", "--show-toplevel"]));
    let top = Path::new(top.trim());
    let sources = ["kernook-*", "Cargo.toml", "Cargo.lock", ".cargo", "rust-toolchain.toml"];
    let of_sources = |args: &[&str]| {
        let mut git = Command::new("git");
        git.current_dir(top).args(args).arg("--").args(sources);
        git.output().unwrap().stdout
    };
    // --no-optional-locks: a commit made while this builds isn't refused
    // for the index's lock.
    let changed = of_sources(&["--no-optional-locks", "status", "--porcelain", "-uno"]);
    let dirty = if changed.is_empty() { "" } else { "-dirty" };
    let commit = text(git(&["rev-parse", "HEAD"]));
    println!("cargo:rustc-env=KERNOOK_COMMIT={}{dirty}", commit.trim());
    for file in text(of_sources(&["ls-files"])).lines() {
        println!("cargo:rerun-if-changed={}", top.join(file).display());
    }
    let paths = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "HEAD",
        "--git-path",
        "logs/HEAD",
    ]);
    for path in String::from_utf8(paths).unwrap().lines().filter(|p| Path::new(p).exists()) {
        println!("cargo:rerun-if-changed={path}");
    }
}
