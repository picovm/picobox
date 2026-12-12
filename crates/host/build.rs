//! nook embeds the kernel: cargo builds it for its own bare-metal target
//! (Cargo.toml's artifact dependency), as an ELF, kept for its symbols
//! (the benchmark harness's profiler); here it is copied flat beside it, into OUT_DIR, so
//! that the two match by construction.

use linux_raw_sys::elf_uapi::{
    ET_EXEC, SHF_ALLOC, SHT_NOBITS, SHT_SYMTAB, elf64_hdr, elf64_shdr, elf64_sym,
};
use std::env;
use std::path::Path;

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
    // Where the kernel's trace probes (src/trace.rs): the addresses of
    // symbols, found by the end of their mangled names.
    let symtab = headers.iter().find(|s| s.sh_type == SHT_SYMTAB).unwrap();
    let names = &image[headers[symtab.sh_link as usize].sh_offset as usize..];
    let symbols: Vec<(&[u8], u64)> = (0..symtab.sh_size / size_of::<elf64_sym>() as u64)
        .map(|i| read(symtab.sh_offset + i * size_of::<elf64_sym>() as u64))
        .map(|at| unsafe { at.cast::<elf64_sym>().read_unaligned() })
        .map(|s| (&names[s.st_name as usize..], s.st_value))
        .map(|(name, addr)| (&name[..name.iter().position(|&b| b == 0).unwrap()], addr))
        .collect();
    let symbol = |end: &str| {
        let ends = |name: &[u8]| name.strip_suffix(b".0").unwrap_or(name).ends_with(end.as_bytes());
        symbols.iter().find(|(name, _)| ends(name))
    };
    for (env, end) in [
        ("HANDLE_SYSCALL", "14handle_syscall"),
        ("MONOTONIC_NS", "12MONOTONIC_NS"),
        ("TASKS", "5TASKS"),
        ("RESCHEDULE", "10reschedule"),
    ] {
        println!("cargo:rustc-env=KERNOOK_{env}={}", symbol(end).unwrap().1);
    }
    // The debug counters, where a debug kernel has them.
    for (env, end) in [("FRAMES_TAKEN", "12FRAMES_TAKEN"), ("HEAP_ALLOCS", "11HEAP_ALLOCS")] {
        if let Some((_, addr)) = symbol(end) {
            println!("cargo:rustc-env=KERNOOK_{env}={addr}");
        }
    }
    println!("cargo:rustc-env=KERNOOK_KERNEL_ELF={}", elf.display());
}
