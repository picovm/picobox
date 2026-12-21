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
    use picobox::{Exec, Run, Source};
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
    let kept =
        Run { image: reference("busybox"), ..Run::default() }.start().unwrap().keep().unwrap();
    let pid = kept.status().unwrap().pid;
    let name = kept.name().to_owned();
    drop(kept);
    picobox::Env::open(&dir, &name).unwrap().stop().unwrap();
    tests_common::wait_for("kept child reaped", || {
        tests_common::stat_fields(pid).is_none().then_some(())
    });
    let journal = dir.join("sdk").to_str().unwrap().to_owned();
    let vm = Run {
        image: reference("busybox"),
        journal: Some(journal.clone()),
        workdir: Some("/tmp".into()),
        ..Run::default()
    }
    .start()
    .unwrap();
    let pwd = Exec { argv: vec!["pwd".into()], ..Exec::default() };
    let mut out = Vec::new();
    vm.exec(&pwd, Default::default(), &mut out, &mut std::io::sink()).unwrap();
    let index = vm.write("/saved", b"ok").unwrap();
    let path = vm.checkpoint("saved").unwrap();
    vm.stop().unwrap();
    assert_eq!(out, b"/tmp\n");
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

/// A copy a Rust client made stops as its handle drops, one it kept or
/// found by name does not.
#[test]
fn a_dropped_rust_handle_stops_what_it_made() {
    use picobox::{Env, Source};
    use tests_common::{data, detached, reference, served};
    let name = served(&mut detached(&[&reference("busybox")]));
    let found = Env::open(data(), &name).unwrap();
    let dropped = found.branch().unwrap().name().to_owned();
    let snapshot = found.snapshot().unwrap().name().to_owned();
    let kept = found.branch().unwrap().keep().unwrap().name().to_owned();
    drop(found);
    assert!(Env::open(data(), &dropped).is_err(), "a dropped copy runs");
    assert!(picobox::Snapshot::open(data(), &snapshot).is_err(), "a dropped snapshot is held");
    for name in [&name, &kept] {
        let running = Env::open(data(), name).unwrap_or_else(|e| panic!("stopped: {e}"));
        running.stop().unwrap();
    }
}
