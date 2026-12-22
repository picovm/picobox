//! All a guest hands the VMM, from any bytes (harness.rs), and a live
//! host's responses to it (`picobox_runtime::live`), its sockets all closed once
//! the VM is gone.
#![no_main]

mod harness;

fn fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| {
    harness::steps(&[]); // the peers' sockets opened before counting
    let before = fds();
    harness::steps(bytes);
    assert_eq!(fds(), before, "a socket left open");
});
