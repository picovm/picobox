//! pbox embeds the kernel: cargo builds it for its own bare-metal target
//! (Cargo.toml's artifact dependency), as an ELF; here it is copied flat
//! into OUT_DIR, and its symbols beside it, so that the two match by
//! construction and pbox needs no file but itself. A package from
//! crates.io, which builds no artifact dependency and has no git
//! repository, carries the kernel, init and the commit in prebuilt/
//! instead (.github/package.sh puts them there).

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use linux_raw_sys::elf_uapi::{
    ET_EXEC, SHF_ALLOC, SHT_NOBITS, SHT_SYMTAB, elf64_hdr, elf64_shdr, elf64_sym,
};
use picobox_abi::KERNEL_VIRT;
use rustc_demangle::demangle;
use std::env;
use std::ffi::CStr;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("picobox-kernel");
    let prebuilt = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("prebuilt");
    let elf = if prebuilt.exists() {
        let commit = std::fs::read_to_string(prebuilt.join("commit")).unwrap();
        println!("cargo:rustc-env=PICOBOX_COMMIT={}", commit.trim());
        // lib.rs's `INIT`, named as Cargo names an artifact it built.
        let init = prebuilt.join("pbox-init");
        println!("cargo:rustc-env=CARGO_BIN_FILE_PICOBOX_INIT={}", init.display());
        println!("cargo:rerun-if-changed={}", prebuilt.display());
        prebuilt.join("picobox-kernel")
    } else {
        commit();
        PathBuf::from(env::var("CARGO_BIN_FILE_PICOBOX_KERNEL").unwrap())
    };
    // Run again when the kernel is built again (and when `commit` says).
    println!("cargo:rerun-if-changed={}", elf.display());
    // The flat binary, as `objcopy -O binary` writes it, and the .bss after
    // it as zeros, so that its length is all the kernel takes (lib.rs checks
    // that the boot block is past it).
    let image = std::fs::read(&elf).unwrap();
    let read = |at: u64| image[at as usize..].as_ptr();
    // SAFETY: the ELF is our own kernel's, as the linker wrote it: its
    // header whole at 0, its section headers at e_shoff; both integers alone.
    let header = unsafe { read(0).cast::<elf64_hdr>().read_unaligned() };
    // Nothing relocates the kernel where it runs. RUSTFLAGS (or
    // CARGO_ENCODED_RUSTFLAGS) in the environment replaces
    // .cargo/config.toml's flags, its static relocation model among them.
    let pie = "the kernel is position-independent: RUSTFLAGS replaced .cargo/config.toml's";
    assert_eq!(header.e_type as u32, ET_EXEC, "{pie}");
    let headers: Vec<elf64_shdr> = (0..header.e_shnum as u64)
        .map(|i| header.e_shoff + i * size_of::<elf64_shdr>() as u64)
        // SAFETY: as the header's.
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
    // The kernel's own digest, which the store keeps it by (store.rs):
    // exact where the commit isn't (two -dirty builds of one commit).
    // DefaultHasher::new is the same in every process of one toolchain.
    let mut digest = DefaultHasher::new();
    flat.hash(&mut digest);
    println!("cargo:rustc-env=PICOBOX_KERNEL_DIGEST={:016x}", digest.finish());
    std::fs::write(out.with_extension("bin"), flat).unwrap();
    let section = |s: &elf64_shdr| &image[s.sh_offset as usize..][..s.sh_size as usize];
    let symtab = headers.iter().find(|s| s.sh_type == SHT_SYMTAB).unwrap();
    let strtab = section(&headers[symtab.sh_link as usize]);
    // The kernel's symbols in its half (not the linker's constants,
    // absolute, at small values), by address, named by their demangled
    // paths without the crate's hash. A static LLVM split into parts (a
    // release kernel's TASKS) is named as its first, `.0`, is.
    let mut symbols = Vec::new();
    for sym in section(symtab).as_chunks::<{ size_of::<elf64_sym>() }>().0 {
        // SAFETY: .symtab's entries, as the linker wrote them; integers alone.
        let sym = unsafe { sym.as_ptr().cast::<elf64_sym>().read_unaligned() };
        let name = CStr::from_bytes_until_nul(&strtab[sym.st_name as usize..]).unwrap();
        let name = name.to_str().unwrap();
        if name.is_empty() || sym.st_value < KERNEL_VIRT {
            continue;
        }
        let name = format!("{:#}", demangle(name.strip_suffix(".0").unwrap_or(name)));
        symbols.push((sym.st_value, sym.st_size, name));
    }
    symbols.sort_by_key(|&(addr, ..)| addr);
    // As Rust, included by trace.rs: the symbols, `KERNEL_SYMBOLS`, for a
    // panic's report, then where its probes are, each a constant named as
    // trace.rs uses it, so a symbol not found stops the build.
    let entries: String = symbols
        .iter()
        .map(|(addr, size, name)| {
            format!("Symbol {{ addr: {addr:#x}, size: {size}, name: {name:?} }},\n")
        })
        .collect();
    let mut rust = format!("static KERNEL_SYMBOLS: &[Symbol] = &[\n{entries}];\n");
    for (constant, path) in [
        ("HANDLE_SYSCALL", "picobox_kernel::handle_syscall"),
        ("MONOTONIC_NS", "picobox_kernel::time::CLOCK"),
        ("TASKS", "picobox_kernel::task::TASKS"),
        ("RESCHEDULE", "picobox_kernel::sched::reschedule"),
    ] {
        if let Some((addr, ..)) = symbols.iter().find(|(.., name)| name == path) {
            rust += &format!("pub const {constant}: u64 = {addr:#x};\n");
        }
    }
    std::fs::write(out.with_extension("symbols.rs"), rust).unwrap();
}

// PICOBOX_COMMIT, the commit pbox is built from (`pbox --version`), with
// "-dirty" if pbox's sources have uncommitted changes, so a build from an
// edited tree never passes for its commit. Run again when HEAD moves or a
// source changes. A build needs git and the repository.
fn commit() {
    let git = |args: &[&str]| {
        Command::new("git").args(args).output().expect("pbox is built with git").stdout
    };
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    let top = text(git(&["rev-parse", "--show-toplevel"]));
    assert!(!top.is_empty(), "pbox is built from its git repository (git rev-parse failed)");
    let top = Path::new(top.trim());
    let sources =
        ["picobox", "picobox-*", "Cargo.toml", "Cargo.lock", ".cargo", "rust-toolchain.toml"];
    let of_sources = |args: &[&str]| {
        let mut git = Command::new("git");
        git.current_dir(top).args(args).arg("--").args(sources);
        git.output().unwrap().stdout
    };
    // So a commit made while this builds isn't refused the index's lock.
    let changed = of_sources(&["--no-optional-locks", "status", "--porcelain", "-uno"]);
    let dirty = if changed.is_empty() { "" } else { "-dirty" };
    let commit = text(git(&["rev-parse", "HEAD"]));
    println!("cargo:rustc-env=PICOBOX_COMMIT={}{dirty}", commit.trim());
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
