//! Our layout: the kernel lives at KERNEL_ADDR, starting with `_start` (the
//! .boot section), so the first byte of the image is the entry point. Set
//! here rather than in .cargo/config.toml, which keys flags by target and
//! would apply them to the guest test programs too.

use worldline_abi::KERNEL_ADDR;

fn main() {
    for arg in [
        format!("--image-base={KERNEL_ADDR:#x}"),
        format!("--section-start=.boot={KERNEL_ADDR:#x}"),
        "-zmax-page-size=4096".into(), // no 64 KiB gaps between sections
        "-znorelro".into(),            // RELRO padding has no place in a flat binary
        "--oformat=binary".into(),     // a flat binary is what the VMM loads
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
