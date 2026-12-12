//! Our layout: the kernel lives at KERNEL_VIRT + KERNEL_ADDR (the higher
//! half, see kernook-abi), starting with `_start` (the .boot section), so the
//! first byte of the image is the entry point.

use kernook_abi::{KERNEL_ADDR, KERNEL_VIRT};

fn main() {
    let addr = KERNEL_VIRT + KERNEL_ADDR;
    // An ELF (crates/host/build.rs copies the flat binary from it), at
    // page size 1: lld otherwise starts each segment on a page of its own,
    // padding the copy (its code 8 KiB further on than `--oformat=binary`).
    for arg in [
        format!("--image-base={addr:#x}"),
        format!("--section-start=.boot={addr:#x}"),
        "-znorelro".into(), // RELRO padding has no place in a flat binary
        "-zmax-page-size=1".into(),
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
