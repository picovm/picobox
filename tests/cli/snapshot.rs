//! Snapshots, branches, `pbox ps`, and checkpoints restored.

use super::*;

/// A snapshot keeps an environment's memory and files: a branch of it
/// starts there (its next pid the same) and goes on apart. A snapshot runs
/// no command, and once stopped is gone.
#[test]
fn snapshot_and_branch() {
    use picobox_host::env::Env;
    let data = picobox_host::store::data_dir();
    let env = start(&[&reference("busybox")]);
    let _env = Stopping(env.name().to_owned());
    let run = |env: &Env, cmd: &str| {
        let mut out = Vec::new();
        let argv = ["sh".into(), "-c".into(), cmd.into()];
        let (code, ..) =
            env.exec("", "", &argv, &[], 0, None, None, &mut out, &mut io::sink()).unwrap();
        assert_eq!(code, 0, "{cmd}");
        String::from_utf8(out).unwrap()
    };
    run(&env, "echo kept > /f");
    let snapshot = env.snapshot().unwrap();
    let _snapshot = Stopping(snapshot.name().to_owned());
    // Only an environment runs commands: a snapshot's name is none.
    let ran = pbox_command().args(["exec", snapshot.name(), "true"]).output().unwrap();
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(!ran.status.success() && err.contains("no such environment"), "{err}");
    // Nor is it one to snapshot.
    let again = pbox_command().args(["snapshot", snapshot.name()]).output().unwrap();
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(!again.status.success() && err.contains("no such environment"), "{err}");
    let pid = run(&env, "echo $$; echo changed > /f");
    let id = env.name().to_owned();
    let copy = snapshot.branch().unwrap();
    let _copy = Stopping(copy.name().to_owned());
    assert_eq!(run(&copy, "echo $$; cat /f"), format!("{pid}kept\n"));
    run(&copy, "echo copy > /f");
    assert_eq!(run(&env, "cat /f"), "changed\n");
    // `pbox branch` of an environment prints the copy's name.
    let cli = Env::open(&data, pbox(&["branch", copy.name()]).trim()).unwrap();
    let _cli = Stopping(cli.name().to_owned());
    assert_eq!(run(&cli, "cat /f"), "copy\n");
    cli.stop().unwrap();
    // A batch of a snapshot's copies, each in its state.
    let copies = snapshot.branches(2).unwrap();
    let _copies: Vec<Stopping> =
        copies.iter().map(|copy| Stopping(copy.name().to_owned())).collect();
    assert_eq!(copies.len(), 2);
    for copy in &copies {
        assert_eq!(run(copy, "cat /f"), "kept\n");
    }
    drop(_copies);

    snapshot.stop().unwrap();
    assert!(
        picobox_host::env::Snapshot::open(&data, snapshot.name()).is_err(),
        "the snapshot is left"
    );
    assert!(snapshot.branch().is_err(), "a stopped snapshot branched");
    assert_eq!(run(&copy, "cat /f"), "copy\n");
    copy.stop().unwrap();
    env.stop().unwrap();
    assert!(Env::open(&data, &id).is_err(), "a stopped environment is left");
}

/// `pbox stop` of a snapshot's name stops it: `pbox ps` lists it no more.
#[test]
fn a_snapshot_stops_by_name() {
    let _alone = sweeps_alone(); // `pbox ps` sweeps run/
    let env = Stopping::run(&[&reference("busybox")]);
    let snapshot = Stopping::start(&["snapshot", &env]);
    assert!(pbox(&["ps"]).contains(&*snapshot), "the snapshot isn't listed");
    let stopped = pbox_command().args(["stop", &snapshot]).output().unwrap();
    assert!(stopped.status.success(), "{}", String::from_utf8_lossy(&stopped.stderr));
    assert!(!pbox(&["ps"]).contains(&*snapshot), "a stopped snapshot is listed");
}

/// A snapshot out of fds (its accept EMFILE) waits for one without
/// spinning: a second of a branch waiting costs it little CPU, and the
/// branch is answered once fds are there again.
#[test]
fn a_snapshot_out_of_fds_waits_idle() {
    let data = picobox_host::store::data_dir();
    let env = start(&[&reference("busybox")]);
    let _env = Stopping(env.name().to_owned());
    let snapshot = env.snapshot().unwrap();
    let _snapshot = Stopping(snapshot.name().to_owned());
    // Its server's pid from its record (read, not listed: a list sweeps).
    let record = data.join("run").join(format!("{}.json", snapshot.name()));
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let pid = record["pid"].as_i64().unwrap() as i32;
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, std::ptr::null(), &mut limit) };
    // Its limit at its lowest free fd, so it can open no new one.
    let fd = |entry: io::Result<std::fs::DirEntry>| entry.unwrap().file_name().into_string();
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
    let open: Vec<u64> = fds.map(|e| fd(e).unwrap().parse().unwrap()).collect();
    let free = (0..).find(|fd| !open.contains(fd)).unwrap();
    let no_fds = libc::rlimit { rlim_cur: free, rlim_max: limit.rlim_max };
    unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &no_fds, std::ptr::null_mut()) };
    // utime and stime, its stat's 14th and 15th fields, in clock ticks.
    let cpu = || {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let (_, fields) = stat.rsplit_once(") ").unwrap();
        let fields: Vec<&str> = fields.split(' ').collect();
        let tick = |n: usize| fields[n - 3].parse::<u64>().unwrap();
        tick(14) + tick(15)
    };
    let again = picobox_host::env::Snapshot::open(&data, snapshot.name()).unwrap();
    let branching = std::thread::spawn(move || again.branch());
    std::thread::sleep(std::time::Duration::from_millis(200));
    let before = cpu();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let spent = cpu() - before;
    unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, std::ptr::null_mut()) };
    let copy = branching.join().unwrap().unwrap();
    let _copy = Stopping(copy.name().to_owned());
    assert!(spent < 10, "{spent} ticks of a second spent waiting");
}

/// `pbox ps` (and `ls`) lists environments and snapshots a line each, a
/// copy with its source and the index it was copied at; `--json` gives
/// each record. Copies still name a stopped source.
#[test]
fn ps_lists_each_with_its_source() {
    let _alone = sweeps_alone();
    let image = reference("busybox");
    let env = served(&mut detached(&[&image]));
    let _env = Stopping(env.clone());
    pbox(&["exec", &env, "true"]);
    let branch = pbox(&["branch", &env]).trim().to_owned();
    let snapshot = pbox(&["snapshot", &env]).trim().to_owned();
    let started = pbox(&["branch", &snapshot]).trim().to_owned();
    let _copies = [branch.clone(), snapshot.clone(), started.clone()].map(Stopping);
    // Ours, by name: other tests' run beside.
    let records = || -> std::collections::HashMap<String, serde_json::Value> {
        let lines = pbox(&["ps", "--json"]);
        let records = lines.lines().map(|line| serde_json::from_str(line).unwrap());
        records.map(|r: serde_json::Value| (r["name"].as_str().unwrap().to_owned(), r)).collect()
    };
    let listed = records();
    assert!(listed[&env]["parent"].is_null(), "{}", listed[&env]);
    assert_eq!(listed[&env]["image"], *image);
    assert!(listed[&env]["memory"].as_u64().unwrap() > 0, "{}", listed[&env]);
    let copies = [(&branch, &env), (&snapshot, &env), (&started, &snapshot)];
    for (copy, source) in copies {
        let parent = &listed[copy]["parent"];
        assert_eq!(parent["name"], **source, "{copy}: {parent}");
        assert!(parent["index"].as_u64().unwrap() > 0, "{copy}: {parent}");
    }
    let lines = pbox(&["ps"]);
    let ls = pbox(&["ls"]);
    // ls lists ours too (a line's memory may have moved since).
    for name in [&env, &branch, &snapshot, &started] {
        line_of(&ls, name);
    }
    assert!(line_of(&lines, &env).starts_with(&format!("{env}  {image}  ")), "{lines}");
    for (copy, source) in copies {
        let index = &listed[copy]["parent"]["index"];
        let from = format!("  from {source} at {index}");
        assert!(line_of(&lines, copy).ends_with(&from), "{lines}");
    }
    // Each environment at an address of its own, the snapshot at none.
    let addrs = [&env, &branch, &started].map(|name| listed[name]["addr"].as_str().unwrap());
    let distinct: std::collections::HashSet<_> = addrs.iter().collect();
    assert_eq!(distinct.len(), 3, "{addrs:?}");
    assert!(listed[&snapshot]["addr"].is_null(), "{}", listed[&snapshot]);

    pbox(&["stop", &env]);
    let listed = records();
    assert!(!listed.contains_key(&env), "a stopped environment listed");
    assert_eq!(listed[&branch]["parent"]["name"], *env);
    let lines = pbox(&["ps"]);
    assert!(line_of(&lines, &branch).contains(&format!("  from {env} at ")), "{lines}");
}

/// The line `pbox ps` printed for `name`.
fn line_of<'a>(lines: &'a str, name: &str) -> &'a str {
    let line = lines.lines().find(|line| line.starts_with(&format!("{name}  ")));
    line.unwrap_or_else(|| panic!("{name} not listed: {lines}"))
}

/// A snapshot copies no journal, only where in the environment's it was
/// taken: a branch of it journals from there, leaving out the commands
/// since, even once the environment is stopped.
#[test]
fn snapshot_journals() {
    let journal = format!("{}/snapshot-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &reference("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "echo", "before"]);
    let snapshot = Stopping::start(&["snapshot", name]);
    let snapshot: &str = &snapshot;
    let copied = format!("{journal}.{snapshot}");
    assert!(!std::path::Path::new(&copied).exists(), "a snapshot copied the journal");
    assert_eq!(pbox(&["exec", name, "echo", "dropped"]), "dropped\n");
    pbox(&["stop", name]);
    let copy = Stopping::start(&["branch", snapshot]);
    let copy: &str = &copy;
    assert_eq!(pbox(&["exec", copy, "echo", "branched"]), "branched\n");
    for env in [copy, snapshot] {
        pbox(&["stop", env]);
    }
    // The environment's journal is its own still, whole.
    assert!(pbox(&["replay", &journal]).contains("dropped"));
    let replayed = pbox(&["replay", &format!("{journal}.{copy}")]);
    assert!(replayed.contains("before\n") && replayed.contains("branched"), "{replayed}");
    assert!(!replayed.contains("dropped"), "{replayed}");
}

/// A branch's journal points at its parent's, holding only its own
/// responses, and replays as the whole chain read flat does; with its
/// parent gone it fails, naming it.
#[test]
fn branches_point_at_their_parents() {
    let journal = format!("{}/chain-{}.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&journal);
    let name = Stopping::run(&["--journal", &journal, &reference("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "echo", "one"]);
    let a = Stopping::start(&["branch", name]);
    let a: &str = &a;
    pbox(&["exec", a, "echo", "two"]);
    let b = Stopping::start(&["branch", a]);
    let b: &str = &b;
    pbox(&["exec", b, "echo", "three"]);
    for env in [b, a, name] {
        pbox(&["stop", env]);
    }
    let (parent, chained) = (format!("{journal}.{a}"), format!("{journal}.{a}.{b}"));
    let flat = picobox_host::journal::read(chained.as_ref()).unwrap();
    let own = events(&std::fs::read(&chained).unwrap()).len();
    assert!(own < events(&flat).len(), "{own} responses of its own");
    let copy = format!("{journal}.copy");
    std::fs::write(&copy, &flat).unwrap();
    let replayed = pbox(&["replay", &chained]);
    assert_eq!(replayed, pbox(&["replay", &copy]));
    let three = ["one\n", "two\n", "three\n"];
    assert!(three.iter().all(|line| replayed.contains(line)), "{replayed}");
    let moved = format!("{journal}.moved");
    std::fs::rename(&parent, &moved).unwrap();
    let gone = pbox_command().args(["replay", &chained]).output().unwrap();
    let why = String::from_utf8_lossy(&gone.stderr);
    assert!(!gone.status.success() && why.contains(&parent), "{why}");
    assert!(pbox(&["replay", &journal]).contains("one\n"));
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(&journal).unwrap();
}

/// `pbox restore <file>` makes a snapshot without reading the journal;
/// its branches have what the original had at the checkpoint, each going
/// on apart. `pbox branch <file>` does both steps as one. A missing file
/// or journal is an error, and an unrecorded environment has no checkpoint.
#[test]
fn restore_a_checkpoint() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/checkpointed-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &reference("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "sh", "-c", "echo kept > /f"]);
    let file = pbox(&["checkpoint", name, "kept"]).trim().to_owned();
    assert_eq!(file, format!("{journal}.kept.checkpoint"), "beside its journal");
    pbox(&["exec", name, "sh", "-c", "echo changed > /f"]);
    // A restore reads no journal (the checkpoint holds its index): one
    // its owner can't read restores.
    let mode = |mode| std::fs::set_permissions(&journal, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o200);
    let restored = Stopping::start(&["restore", &file]);
    mode(0o600);
    assert!(!restored.is_empty(), "the restore failed");
    let ran = pbox_command().args(["exec", &restored, "true"]).output().unwrap();
    assert!(String::from_utf8_lossy(&ran.stderr).contains("no such environment"));
    let (from_file, again) =
        (Stopping::start(&["branch", &restored]), Stopping::start(&["branch", &restored]));
    let (from_file, again): (&str, &str) = (&from_file, &again);
    let state = "cat /f; echo $$";
    let kept = pbox(&["exec", from_file, "sh", "-c", state]);
    assert!(kept.starts_with("kept\n"), "{kept}");
    let header = picobox_host::checkpoint::header(&mut std::fs::File::open(&file).unwrap());
    let at = header.unwrap().2;
    assert_eq!(record(from_file)["parent"]["index"].as_u64(), Some(at));
    assert_eq!(pbox(&["exec", again, "sh", "-c", state]), kept);
    pbox(&["exec", again, "sh", "-c", "echo again > /f"]);
    assert_eq!(pbox(&["exec", from_file, "cat", "/f"]), "kept\n");
    assert_eq!(pbox(&["exec", name, "cat", "/f"]), "changed\n");
    let one_step = Stopping::start(&["branch", &file]);
    assert_eq!(pbox(&["exec", &one_step, "sh", "-c", state]), kept);
    let dropped = record(&one_step)["parent"]["name"].as_str().unwrap().to_owned();
    assert!(!run_dir().join(format!("{dropped}.snap")).exists(), "the one step's snapshot left");
    ends_with_its_owner(&["branch", &file]);
    let moved = format!("{journal}-moved");
    std::fs::rename(&journal, &moved).unwrap();
    let missing = pbox_command().args(["restore", &file]).output().unwrap();
    std::fs::rename(&moved, &journal).unwrap();
    let why = String::from_utf8_lossy(&missing.stderr);
    assert!(!missing.status.success() && why.contains(&journal), "{why}");
    std::fs::remove_file(&file).unwrap();
    let unrecorded = Stopping::run(&[&reference("busybox")]);
    let snapshot = Stopping::start(&["snapshot", &unrecorded]);
    for env in [&*snapshot, &*unrecorded] {
        let none = pbox_command().args(["checkpoint", env, "kept"]).output().unwrap();
        let why = String::from_utf8_lossy(&none.stderr);
        assert!(!none.status.success() && why.contains("recorded"), "{why}");
    }
    for env in [name, from_file, again, &one_step, &restored, &snapshot, &unrecorded] {
        pbox(&["stop", env]);
    }
    let gone = pbox_command().args(["restore", &file]).output().unwrap();
    let why = String::from_utf8_lossy(&gone.stderr);
    assert!(why.contains("No such file or directory"), "{why}");
    // A journal is no checkpoint (it starts with its run, not a pointer
    // at a journal): it replays with `--at`.
    let journal_alone = pbox_command().args(["restore", &journal]).output().unwrap();
    let why = String::from_utf8_lossy(&journal_alone.stderr);
    assert!(!journal_alone.status.success() && why.contains("not a checkpoint"), "{why}");
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(&journal).unwrap();
}

/// A copy's checkpoint points at the copy's own journal as far as it had
/// come: a branch of it records on from there, so its journal replays the
/// copy's command before the checkpoint and not the one after.
#[test]
fn a_copys_checkpoint_is_of_its_journal() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/copied-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &reference("busybox")]);
    let copy = Stopping::start(&["branch", &name]);
    pbox(&["exec", &copy, "echo", "before-it"]);
    let file = pbox(&["checkpoint", &copy, "of-copy"]).trim().to_owned();
    assert_eq!(file, format!("{journal}.{}.of-copy.checkpoint", &*copy), "beside its journal");
    pbox(&["exec", &copy, "echo", "after-it"]);
    let branch = Stopping::start(&["branch", &file]);
    pbox(&["stop", &branch]);
    let replayed = pbox(&["replay", &format!("{journal}.{}.{}", &*copy, &*branch)]);
    assert!(replayed.contains("before-it") && !replayed.contains("after-it"), "{replayed}");
    for env in [&copy, &name] {
        pbox(&["stop", env]);
    }
    for branch in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(branch)).unwrap();
    }
    std::fs::remove_file(journal).unwrap();
}

/// A restore maps its checkpoint's pages from the file: checkpointed again
/// it writes the same pages, and after a write each page once. A file cut
/// short fails its restore; a checkpoint is always a new file, never
/// written through a link or over a removed one a restore still maps; and
/// a one-step `pbox branch <checkpoint>` reads its pages in, needing the
/// file no more.
#[test]
fn a_restores_checkpoint_is_the_one_it_restored() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/remapped-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &reference("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "sh", "-c", "head -c 3000000 /dev/urandom > /f; md5sum /f > /sum"]);
    let file = pbox(&["checkpoint", name, "mapped"]).trim().to_owned();
    let restored = Stopping::start(&["restore", &file]);
    let again = pbox(&["checkpoint", &restored, "again"]).trim().to_owned();
    let pages = |file: &str| {
        let mut input = std::fs::File::open(file).unwrap();
        picobox_host::checkpoint::header(&mut input).unwrap();
        let mut pages = Vec::new();
        picobox_host::checkpoint::pages(&mut input, |at, bytes| pages.push((at, bytes.to_vec())))
            .unwrap();
        pages
    };
    assert!(pages(&file) == pages(&again), "the restore's checkpoint differs");
    // Beside the journal, so its restore finds the journal.
    let cut = format!("{tmp}/cut-{pid}");
    let written = Stopping::start(&["branch", &restored]);
    let write = "dd if=/dev/zero of=/f bs=4096 count=10 conv=notrunc 2>/dev/null; md5sum /f > /sum";
    pbox(&["exec", &written, "sh", "-c", write]);
    let touched = pbox(&["checkpoint", &written, "touched"]).trim().to_owned();
    let addresses: Vec<usize> = pages(&touched).into_iter().map(|(at, _)| at).collect();
    assert!(addresses.windows(2).all(|pair| pair[0] < pair[1]), "a page twice, or out of order");
    let from_touched = Stopping::start(&["branch", &touched]);
    assert!(pbox(&["exec", &from_touched, "md5sum", "-c", "/sum"]).ends_with(": OK\n"));
    let bytes = std::fs::read(&file).unwrap();
    std::fs::write(fresh(&cut), &bytes[..bytes.len() - 2 * 4096]).unwrap();
    let restore_cut = pbox_command().args(["restore", &cut]).output().unwrap();
    assert!(!restore_cut.status.success(), "a checkpoint cut short restored");
    let (link, missing) = (format!("{journal}.link.checkpoint"), format!("{tmp}/missing-{pid}"));
    std::os::unix::fs::symlink(&missing, fresh(&link)).unwrap();
    let through = pbox_command().args(["checkpoint", name, "link"]).output().unwrap();
    let why = String::from_utf8_lossy(&through.stderr);
    assert!(!through.status.success() && why.contains("a new name"), "{why}");
    assert!(!std::path::Path::new(&missing).exists(), "a checkpoint through a link");
    std::fs::remove_file(&file).unwrap();
    pbox(&["exec", name, "sh", "-c", "echo changed > /f"]);
    assert_eq!(pbox(&["checkpoint", name, "mapped"]).trim(), file);
    let branch = Stopping::start(&["branch", &restored]);
    assert!(pbox(&["exec", &branch, "md5sum", "-c", "/sum"]).ends_with(": OK\n"));
    // One step, its snapshot gone: read in, so the file emptied after
    // takes nothing from it (a mapped page would end it, SIGBUS).
    let changed = Stopping::start(&["branch", &file]);
    std::fs::write(&file, b"").unwrap();
    assert_eq!(pbox(&["exec", &changed, "cat", "/f"]), "changed\n");
    for env in [name, &restored, &branch, &changed, &written, &from_touched] {
        pbox(&["stop", env]);
    }
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    for file in [journal, cut] {
        std::fs::remove_file(file).unwrap();
    }
}

/// A checkpoint names its journal by file name alone, so their directory
/// moved whole still restores and records on.
#[test]
fn a_checkpoint_moves_with_its_journal() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let (dir, moved) = (format!("{tmp}/moving-{pid}"), format!("{tmp}/moved-{pid}"));
    for dir in [&dir, &moved] {
        let _ = std::fs::remove_dir_all(dir);
    }
    std::fs::create_dir_all(&dir).unwrap();
    let name = Stopping::run(&["--journal", &format!("{dir}/journal"), &reference("busybox")]);
    pbox(&["exec", &name, "sh", "-c", "echo kept > /f"]);
    pbox(&["checkpoint", &name, "kept"]);
    pbox(&["stop", &name]);
    std::fs::rename(&dir, &moved).unwrap();
    let file = format!("{moved}/journal.kept.checkpoint");
    let restored = Stopping::start(&["restore", &file]);
    let branch = Stopping::start(&["branch", &restored]);
    assert_eq!(pbox(&["exec", &branch, "cat", "/f"]), "kept\n");
    pbox(&["stop", &branch]);
    let replayed = pbox(&["replay", &format!("{moved}/journal.{}", &*branch)]);
    assert!(replayed.contains("kept\n"), "{replayed}");
    pbox(&["stop", &restored]);
    // And `--at` its index finds it beside the journal moved: it reads
    // no journal, so one its owner can't read branches.
    let header = picobox_host::checkpoint::header(&mut std::fs::File::open(&file).unwrap());
    let at = header.unwrap().2.to_string();
    let journal = format!("{moved}/journal");
    let mode = |mode| std::fs::set_permissions(&journal, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o200);
    let branch = Stopping::start(&["branch", &journal, "--at", &at]);
    mode(0o600);
    assert_eq!(pbox(&["exec", &branch, "cat", "/f"]), "kept\n");
    pbox(&["stop", &branch]);
    std::fs::remove_dir_all(&moved).unwrap();
}

/// A snapshot's checkpoint restores to the same state (files, next pid) as
/// the live environment's taken at that point, whatever it did after.
#[test]
fn a_snapshots_checkpoint_is_its_environments() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/snapshotted-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &reference("busybox")]);
    let name: &str = &name;
    pbox(&["exec", name, "sh", "-c", "echo kept > /f"]);
    let snapshot = Stopping::start(&["snapshot", name]);
    let live = pbox(&["checkpoint", name, "of-live"]).trim().to_owned();
    // The checkpoint's own snapshot, stopped: ours is the one left of it.
    let records = std::fs::read_dir(run_dir()).unwrap().map(|e| e.unwrap().path());
    let records = records.filter(|path| path.extension() == Some("json".as_ref()));
    let copies = records.filter_map(|path| {
        let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        (record["parent"]["name"] == name).then(|| record["name"].as_str().unwrap().to_owned())
    });
    assert_eq!(copies.collect::<Vec<_>>(), std::slice::from_ref(&snapshot.0));
    pbox(&["exec", name, "sh", "-c", "echo changed > /f"]);
    let kept = pbox(&["checkpoint", &snapshot, "of-snapshot"]).trim().to_owned();
    let state = |file: &str| {
        let branch = Stopping::start(&["branch", file]);
        let state = pbox(&["exec", &branch, "sh", "-c", "cat /f; echo $$"]);
        pbox(&["stop", &branch]);
        let replayed = pbox(&["replay", &format!("{journal}.{}", &*branch)]);
        assert!(replayed.contains("kept") && !replayed.contains("changed"), "{replayed}");
        state
    };
    let from_live = state(&live);
    assert!(from_live.starts_with("kept\n"), "{from_live}");
    assert_eq!(state(&kept), from_live);
    for env in [name, &snapshot] {
        pbox(&["stop", env]);
    }
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(journal).unwrap();
}

/// `pbox restore` maps its checkpoint; a one-step `pbox branch
/// <checkpoint>` reads it in and maps none of it.
#[test]
fn only_a_kept_restore_maps_its_checkpoint() {
    let (tmp, pid) = (env!("CARGO_TARGET_TMPDIR"), std::process::id());
    let journal = format!("{tmp}/only-kept-{pid}.pbox");
    let name = Stopping::run(&["--journal", fresh(&journal), &reference("busybox")]);
    pbox(&["exec", &name, "sh", "-c", "echo kept > /f"]);
    let file = pbox(&["checkpoint", &name, "kept"]).trim().to_owned();
    let path = std::fs::canonicalize(&file).unwrap().to_string_lossy().into_owned();
    let maps = |env: &str| {
        let pid = record(env)["pid"].as_u64().unwrap();
        std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap()
    };
    let kept = Stopping::start(&["restore", &file]);
    assert!(maps(&kept).contains(&path), "a kept restore doesn't map its checkpoint");
    let one = Stopping::start(&["branch", &file]);
    assert!(!maps(&one).contains(&path), "a one-step branch maps its checkpoint");
    for env in [&name, &kept, &one] {
        pbox(&["stop", env]);
    }
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
    std::fs::remove_file(&journal).unwrap();
}
