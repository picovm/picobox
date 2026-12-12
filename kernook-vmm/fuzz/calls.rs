//! All a guest hands the VMM, from any bytes (kernook-cli/tests/fuzz), and
//! the CLI's responses to it (kernook-cli/src/respond.rs, by path: the fuzz can't
//! depend on the cli crate, whose build.rs refuses a RUSTFLAGS such as
//! the sanitizer's), its sockets all closed once the VM is gone.
#![no_main]

#[path = "../../kernook-cli/src/respond.rs"]
mod respond;
#[path = "../../kernook-cli/tests/fuzz/mod.rs"]
mod fuzz;

fn fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| {
    fuzz::steps(&[]); // the peers' sockets opened before counting
    let before = fds();
    fuzz::steps(bytes);
    assert_eq!(fds(), before, "a socket left open");
});
