//! pbox's own features, in the VM and through `pbox`: a module a topic.
//! environment, branch and resident are binaries of their own
//! (tests/pbox/Cargo.toml says why).

mod layers;
mod memory;
mod network;
mod python;

/// Run the SDK with the installed command on PATH, in the test store.
#[test]
fn rust_client() {
    use picobox::{Run, Source};
    use tests_common::{command, pbox, reference};
    if std::env::var_os("PBOX_SDK_CHILD").is_none() {
        let status = command(std::env::current_exe().unwrap())
            .args(["--exact", "rust_client"])
            .env("PBOX_SDK_CHILD", "1")
            .env("PATH", pbox().parent().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let dir = picobox::data_dir();
    let journal = dir.join("sdk").to_str().unwrap().to_owned();
    let vm = Run { image: reference("busybox"), journal: Some(journal.clone()), ..Run::default() }
        .start()
        .unwrap();
    let index = vm.write("/saved", b"ok").unwrap();
    let path = vm.checkpoint("saved").unwrap();
    vm.stop().unwrap();
    let copy = picobox::branch(path.to_str().unwrap(), None).unwrap();
    let snapshot = picobox::snapshot(&journal, Some(index as usize)).unwrap();
    let replay = snapshot.branch().unwrap();
    snapshot.stop().unwrap();
    for env in [copy, replay] {
        let bytes = env.read("/saved");
        env.stop().unwrap();
        assert_eq!(bytes.unwrap(), b"ok");
    }
}
