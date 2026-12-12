//! Our layout: the kernel lives at KERNEL_VIRT + KERNEL_ADDR (the higher
//! half, see kernook-abi), starting with `_start` (the .boot section), so the
//! first byte of the image is the entry point.

use kernook_abi::{KERNEL_ADDR, KERNEL_VIRT};

fn main() {
    let addr = KERNEL_VIRT + KERNEL_ADDR;
    // A profiling build (crates/host/build.rs) links an ELF, for its
    // symbols, at the flat binary's addresses: lld otherwise starts each
    // ELF segment on a page of its own, where the flat binary packs them
    // (its code was 8 KiB further on), so their offsets would differ. The
    // flat binary is what the VMM loads.
    let elf = std::env::var("KERNOOK_PROFILE").is_ok_and(|v| v == "1");
    println!("cargo:rerun-if-env-changed=KERNOOK_PROFILE");
    for arg in [
        format!("--image-base={addr:#x}"),
        format!("--section-start=.boot={addr:#x}"),
        "-znorelro".into(), // RELRO padding has no place in a flat binary
        if elf { "-zmax-page-size=1" } else { "--oformat=binary" }.into(),
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
