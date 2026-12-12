//! All a guest hands the VMM, from any bytes (the host's tests/fuzz), and
//! the host's responses to it (its src/respond, by path: the fuzz can't
//! depend on the host crate, whose build.rs refuses a RUSTFLAGS such as
//! the sanitizer's), its sockets all closed once the VM is gone.
#![no_main]

#[path = "../../kernook-host/src/respond/mod.rs"]
mod respond;
#[path = "../../kernook-host/tests/fuzz/mod.rs"]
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
