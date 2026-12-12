//! pbox embeds the kernel: cargo builds it for its own bare-metal target
//! (Cargo.toml's artifact dependency), as an ELF; here it is copied flat
//! into OUT_DIR, and its .symtab and .strtab beside it, so that the
//! three match by construction and pbox needs no file but itself.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use linux_raw_sys::elf_uapi::{ET_EXEC, SHF_ALLOC, SHT_NOBITS, SHT_SYMTAB, elf64_hdr, elf64_shdr};
use std::env;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::process::Command;

// The profiler's and the panic report's reader, `function` theirs alone.
#[allow(dead_code)]
#[path = "src/symbols.rs"]
mod symbols;

fn main() {
    commit();
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("picobox-kernel");
    let elf = env::var("CARGO_BIN_FILE_PICOBOX_KERNEL").unwrap();
    // Run again when the kernel is built again (and when `commit` says).
    println!("cargo:rerun-if-changed={elf}");
    // The flat binary, as `objcopy -O binary` writes it: each section loaded
    // with bytes in the file at its address less the first's, gaps zeroed;
    // and the .bss after it as zeros, so that its length is all the kernel
    // takes (lib.rs checks that the boot block is past it: a debug kernel's
    // .bss had run into the boot block, a panic at boot with no console line).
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
    // The kernel's own digest, which a samples file carries (profile.rs):
    // exact where the commit isn't (two -dirty builds of one commit).
    // DefaultHasher::new is the same in every process of one toolchain.
    let mut digest = DefaultHasher::new();
    flat.hash(&mut digest);
    println!("cargo:rustc-env=PICOBOX_KERNEL_DIGEST={:016x}", digest.finish());
    std::fs::write(out.with_extension("bin"), flat).unwrap();
    let section = |s: &elf64_shdr| &image[s.sh_offset as usize..][..s.sh_size as usize];
    let symtab = headers.iter().find(|s| s.sh_type == SHT_SYMTAB).unwrap();
    let strtab = &headers[symtab.sh_link as usize];
    std::fs::write(out.with_extension("symtab"), section(symtab)).unwrap();
    std::fs::write(out.with_extension("strtab"), section(strtab)).unwrap();
    // Where the kernel's trace probes (src/profile.rs): the addresses of
    // symbols, by their demangled paths.
    let symbols = symbols::symbols(section(symtab), section(strtab));
    // The debug counters, and the frames' take and free (the release
    // kernel inlines them), only where a debug kernel has them; the others
    // always (profile.rs's `env!` stops the build without one).
    for (env, path) in [
        ("HANDLE_SYSCALL", "picobox_kernel::handle_syscall"),
        ("MONOTONIC_NS", "picobox_kernel::time::CLOCK"),
        ("TASKS", "picobox_kernel::process::TASKS"),
        ("RESCHEDULE", "picobox_kernel::sched::reschedule"),
        ("EXCEPTION_STUBS", "picobox_kernel::arch::exception_stubs"),
        ("TRY_ALLOC", "picobox_kernel::frame::try_alloc"),
        ("FRAMES_PUSH", "<picobox_kernel::frame::Frames>::push"),
        ("FRAMES_ALLOCATED", "picobox_kernel::frame::FRAMES_ALLOCATED"),
        ("HEAP_ALLOCS", "picobox_kernel::heap::HEAP_ALLOCS"),
    ] {
        if let Some(symbol) = symbols.iter().find(|s| s.name == path) {
            println!("cargo:rustc-env=PICOBOX_{env}={}", symbol.addr);
        }
    }
}

// PICOBOX_COMMIT, the commit pbox is built from (`pbox --version`; the benchmark harness's
// build.rs is this function too, for its in-process replays), which the benchmark harness
// checks against the tree's HEAD before it measures, "-dirty" after it if
// pbox's sources (the core's crates and the build's files) have
// uncommitted changes, which the benchmarks refuse to measure. Run again when HEAD
// moves (its file, for a checkout or a detached HEAD; its reflog, for a
// commit or a reset: a worktree's own two) and when one of those sources
// changes.
fn commit() {
    let git = |args: &[&str]| Command::new("git").args(args).output().unwrap().stdout;
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    let top = text(git(&["rev-parse", "--show-toplevel"]));
    let top = Path::new(top.trim());
    let sources = ["picobox-*", "Cargo.toml", "Cargo.lock", ".cargo", "rust-toolchain.toml"];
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
