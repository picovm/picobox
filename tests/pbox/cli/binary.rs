//! `pbox` the binary: static, and `pbox-oci` run for the image commands.

use super::*;

/// `pbox` is a static executable (built for musl and non-PIE, as released:
/// tests/common's Cargo.toml, .cargo/config.toml; running.md): no program
/// interpreter, so a start loads no libraries, and no relocations to apply.
#[test]
fn pbox_is_static_and_not_pie() {
    const ET_EXEC: u16 = 2;
    const PT_INTERP: u32 = 3;
    let elf = std::fs::read(pbox_exe()).unwrap();
    let u16_at = |at: usize| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
    let u64_at = |at: usize| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap());
    // ELF64's header: e_type, then the program headers' offset, size, and count.
    assert_eq!(u16_at(0x10), ET_EXEC, "pbox is position-independent");
    let (headers, size, count) = (u64_at(0x20) as usize, u16_at(0x36), u16_at(0x38));
    let header = |i: u16| headers + usize::from(i) * usize::from(size);
    let kinds: Vec<u32> = (0..count).map(|i| u32_at(header(i))).collect();
    assert!(!kinds.contains(&PT_INTERP), "pbox names an interpreter: not static");
}

/// Whether the binary at `bin` holds `bytes`.
fn has(bin: &str, bytes: &[u8]) -> bool {
    std::fs::read(bin).unwrap().windows(bytes.len()).any(|w| w == bytes)
}

/// `pbox`, which serves every VM, links none of `pbox-oci`'s code (TLS,
/// HTTP, compression), seen by the crates' source paths in panic
/// locations. Both link tar, for copies in and out and for layers.
#[test]
fn pbox_links_no_image_commands() {
    for path in ["/rustls-", "/ureq-", "/ring-", "/flate2-"] {
        assert!(!has(pbox_exe(), path.as_bytes()), "pbox has {path}");
        assert!(has(&pbox_oci(), path.as_bytes()), "pbox-oci lacks {path}");
    }
}

/// Only picobox-oci needs the image crates.
#[test]
fn the_host_library_needs_no_image_crates() {
    let toml = include_str!("../../../picobox-runtime/Cargo.toml");
    for name in ["rustls", "ureq", "ring", "flate2"] {
        let named = |line: &&str| line.split([' ', '=', '.']).next() == Some(name);
        assert!(!toml.lines().any(|line| named(&line)), "picobox-runtime names {name}");
    }
}

/// `pbox-oci` boots no VM (a build's RUNs run in the `pbox` it spawns),
/// so it holds no kernel, seen by the kernel's first bytes.
#[test]
fn only_pbox_holds_the_kernel() {
    let start = &picobox_runtime::KERNEL[..64];
    assert!(has(pbox_exe(), start), "pbox lacks the kernel");
    assert!(!has(&pbox_oci(), start), "pbox-oci has the kernel");
}

/// An image command runs the `pbox-oci` beside `pbox`; a run of an
/// image not here runs its `local` first. The stand-in is written by a
/// process of its own, so no fork of ours holds it open (ETXTBSY).
#[test]
fn image_commands_run_pbox_oci() {
    let dir = format!("{}/stand-in-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::fs::hard_link(pbox_exe(), format!("{dir}/pbox")).unwrap();
    let mut write = Command::new("sh");
    write.args(["-c", "cat > \"$0\" && chmod +x \"$0\"", &format!("{dir}/pbox-oci")]);
    let mut write = write.stdin(Stdio::piped()).spawn().unwrap();
    let stand_in = b"#!/bin/sh\necho \"$@\" >> \"$0.args\"\nexit 3\n";
    write.stdin.take().unwrap().write_all(stand_in).unwrap();
    assert!(write.wait().unwrap().success());
    let missing = format!("localhost/pbox-test-missing-{}", std::process::id());
    for args in [&["gc"][..], &["run", &missing, "true"]] {
        let ran = tests_common::command(format!("{dir}/pbox")).args(args).output().unwrap();
        assert_eq!(ran.status.code(), Some(3), "{args:?}");
    }
    let bad = tests_common::command(format!("{dir}/pbox"))
        .args(["create", "-e", "=bad", &missing])
        .output()
        .unwrap();
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("not K=V"));
    let asked = std::fs::read_to_string(format!("{dir}/pbox-oci.args")).unwrap();
    assert_eq!(asked, format!("gc\nlocal {missing}\n"));
    std::fs::remove_dir_all(&dir).unwrap();
}
