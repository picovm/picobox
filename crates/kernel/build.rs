//! Our layout: the kernel lives at KERNEL_ADDR (x86-64: in the higher half,
//! see worldline-abi), starting with `_start` (the .boot section), so the
//! first byte of the image is the entry point. Set
//! here rather than in .cargo/config.toml, which keys flags by target and
//! would apply them to the guest test programs too.

use worldline_abi::{KERNEL_ADDR, KERNEL_VIRT};

fn main() {
    let addr = match std::env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "x86_64" => KERNEL_VIRT + KERNEL_ADDR,
        _ => KERNEL_ADDR,
    };
    for arg in [
        format!("--image-base={addr:#x}"),
        format!("--section-start=.boot={addr:#x}"),
        "-znorelro".into(),        // RELRO padding has no place in a flat binary
        "--oformat=binary".into(), // a flat binary is what the VMM loads
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
