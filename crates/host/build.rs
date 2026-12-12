//! nook embeds the kernel: cargo builds it for its own bare-metal target
//! (Cargo.toml's artifact dependency), as an ELF, kept for its symbols
//! (the benchmark harness's profiler); here it is copied flat beside it, into OUT_DIR, so
//! that the two match by construction.

use linux_raw_sys::elf_uapi::{ET_EXEC, SHF_ALLOC, SHT_NOBITS, elf64_hdr, elf64_shdr};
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
    std::fs::write(elf.with_extension("bin"), flat).unwrap();
    println!("cargo:rustc-env=KERNOOK_KERNEL_ELF={}", elf.display());
}
