//! Our layout: the kernel lives at KERNEL_VIRT + KERNEL_SLOT.0 (the higher
//! half, see picobox-abi), starting with `_start` (the .boot section), so the
//! first byte of the image is the entry point; the boot page tables
//! (.boot_tables) at BOOT_PAGE_TABLES, the slot's next pages.

use picobox_abi::*;

fn main() {
    let addr = KERNEL_VIRT + KERNEL_SLOT.0;
    // An ELF (picobox-runtime/build.rs copies the flat binary from it), at
    // page size 1: lld otherwise starts each segment on a page of its own,
    // padding the copy (its code 8 KiB further on than `--oformat=binary`).
    for arg in [
        format!("--image-base={addr:#x}"),
        format!("--section-start=.boot={addr:#x}"),
        format!("--section-start=.boot_tables={:#x}", KERNEL_VIRT + BOOT_PAGE_TABLES.0),
        "-znorelro".into(), // RELRO padding has no place in a flat binary
        "-zmax-page-size=1".into(),
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
