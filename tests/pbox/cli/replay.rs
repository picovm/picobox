//! Replaying a journal, at an index or a checkpoint, and the stdin it
//! records.

use super::*;

/// The events `journal` holds so far: an index after the commands that
/// have returned.
fn index(journal: &str) -> usize {
    let bytes = picobox_runtime::journal::read(journal.as_ref()).unwrap();
    picobox_runtime::journal::events(picobox_runtime::journal::parse(&bytes).unwrap().1).count()
}

/// `cmd` run in environment `name`, by `pbox exec --index`: the index it
/// reports after the command.
fn exec_at(name: &str, cmd: &str) -> String {
    let file = format!("{}/index-{}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    pbox(&["exec", "--index", &file, name, "sh", "-c", cmd]);
    let at = std::fs::read_to_string(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    at.trim().to_owned()
}

/// `pbox load <journal> --at <index>` makes a snapshot of a recorded
/// environment there: branched after the first of two commands, the copy
/// has what that one left, and its journal replays the first command and
/// its own. `pbox exec --index` reports such an index. Past the last event
/// is an error, and a foreground `pbox run` can't go on live.
#[test]
fn replay_a_recording_at() {
    let (name, journal) = recorded("branch");
    let name: &str = &name;
    let one = exec_at(name, "echo one > /f");
    // A live copy counts on from its original's, as its journal does.
    let copy = Stopping::start(&["branch", name]);
    let copied = exec_at(&copy, "true");
    assert!(copied.parse::<usize>().unwrap() > one.parse().unwrap(), "{copied} after {one}");
    pbox(&["exec", name, "sh", "-c", "echo two >> /f"]);
    pbox(&["stop", name]);
    // The response at `one` is the read for the next command, none yet.
    let shown = pbox(&["journal", &journal]);
    let next = shown.lines().find(|l| l.split_whitespace().next() == Some(&one[..]));
    let next: Vec<&str> = next.unwrap().split_whitespace().collect();
    assert_eq!(next[2..6], ["RECV", "on", "0", "-11"], "{one}: {shown}");
    let at_one = Stopping::start(&["load", &journal, "--at", &one]);
    let branch = Stopping::start(&["branch", &at_one]);
    let branch: &str = &branch;
    let branched = format!("{journal}.{branch}");
    assert_eq!(pbox(&["exec", branch, "cat", "/f"]), "one\n");
    pbox(&["save", branch, "before-three"]);
    let three = exec_at(branch, "echo three >> /f");
    assert!(three.parse::<usize>().unwrap() > one.parse().unwrap(), "{three} after {one}");
    assert_eq!(pbox(&["exec", branch, "cat", "/f"]), "one\nthree\n");
    pbox(&["stop", branch]);
    let replay = pbox_command().args(["replay", &branched]).output().unwrap();
    assert!(replay.status.success(), "{}", String::from_utf8_lossy(&replay.stderr));
    let replayed = String::from_utf8(replay.stdout).unwrap();
    assert!(replayed.contains("one\n") && replayed.contains("one\nthree\n"), "{replayed}");
    assert!(!replayed.contains("two"), "{replayed}");
    // The checkpoint covers the parent. Only the copy's suffix is needed.
    let moved = format!("{journal}.away");
    std::fs::rename(&journal, &moved).unwrap();
    let again = Stopping::start(&["branch", &branched, "--at", &three]);
    std::fs::rename(&moved, &journal).unwrap();
    let again: &str = &again;
    assert!(index(&format!("{journal}.{again}")) >= three.parse().unwrap());
    assert_eq!(pbox(&["exec", again, "cat", "/f"]), "one\nthree\n");

    let start = Stopping::start(&["branch", &journal, "--at", "0"]);
    let start: &str = &start;
    assert_eq!(pbox(&["exec", start, "sh", "-c", "test -e /f || echo none"]), "none\n");
    let past = (index(&journal) + 1).to_string();
    let before = branches_of(&journal);
    let past = pbox_command().args(["load", &journal, "--at", &past]).output().unwrap();
    assert!(!past.status.success());
    let why = String::from_utf8_lossy(&past.stderr);
    assert!(why.contains("no event"), "{why}");
    // A failed branch leaves no journal of its own.
    assert_eq!(branches_of(&journal), before);
    let huge = pbox_command().args(["load", &journal, "--at", &usize::MAX.to_string()]).output();
    assert!(String::from_utf8_lossy(&huge.unwrap().stderr).contains("no event"));
    // The journal of a foreground `pbox run` can't go on live.
    let run = format!("{journal}.run");
    fresh(&run);
    pbox(&["run", "--journal", &run, &reference("busybox"), "echo", "hi"]);
    let not = pbox_command().args(["load", &run, "--at", "0"]).output().unwrap();
    let why = String::from_utf8_lossy(&not.stderr);
    assert!(why.contains("not a live environment's journal"), "{why}");
}

/// A journal or checkpoint is never written over, so a checkpoint still
/// branches from the journal prefix it was taken at.
#[test]
fn a_journal_is_never_recorded_over() {
    let (name, journal) = recorded("kept");
    let name: &str = &name;
    let again = format!("{}/kept-{}-again.pbox", env!("CARGO_TARGET_TMPDIR"), std::process::id());
    fresh(&again);
    pbox(&["exec", name, "sh", "-c", "echo one > /f"]);
    let checkpoint = pbox(&["save", name, "one"]).trim().to_owned();
    let onto = pbox_command().args(["save", name, "one"]).output().unwrap();
    pbox(&["stop", name]);
    let why = String::from_utf8_lossy(&onto.stderr);
    assert!(!onto.status.success() && why.contains("written to a new name"), "{why}");
    let over = ["run", "--journal", &journal, &reference("busybox"), "true"];
    let over = pbox_command().args(over).output().unwrap();
    let why = String::from_utf8_lossy(&over.stderr);
    assert!(!over.status.success() && why.contains("exists"), "{why}");
    pbox(&["run", "--journal", &again, &reference("busybox"), "echo", "two"]);
    let branch = Stopping::start(&["branch", &checkpoint]);
    let branch: &str = &branch;
    assert_eq!(pbox(&["exec", branch, "cat", "/f"]), "one\n");
    pbox(&["stop", branch]);
    let branched = format!("{journal}.{branch}");
    assert!(pbox(&["replay", &branched]).contains("one\n"));
    for file in [journal, again, branched, checkpoint] {
        std::fs::remove_file(file).unwrap();
    }
}

/// A checkpoint points at its journal so far: a branch of it records on
/// from there, and its journal replays from boot. `pbox load <journal> --at` past
/// the checkpoint starts from it, passing over one past the index.
#[test]
fn replay_at_a_checkpoint() {
    let (id, journal) = recorded("recorded");
    let id: &str = &id;
    let one = pbox(&["exec", id, "sh", "-c", "echo one > /f; cat /f"]);
    let checkpoint = format!("{journal}.one.checkpoint");
    assert_eq!(pbox(&["save", id, "one"]), format!("{checkpoint}\n"));
    pbox(&["exec", id, "sh", "-c", "echo two >> /f"]);
    let two = index(&journal).to_string();
    // One past the index, and cut short, is passed over by the index it
    // holds: never read.
    let after = format!("{journal}.after.checkpoint");
    pbox(&["save", id, "after"]);
    let bytes = std::fs::read(&after).unwrap();
    std::fs::write(&after, &bytes[..bytes.len() - 16]).unwrap();
    pbox(&["stop", id]);
    let branch = Stopping::start(&["branch", &checkpoint]);
    let branch: &str = &branch;
    let three = pbox(&["exec", branch, "sh", "-c", "echo three >> /f; cat /f"]);
    pbox(&["stop", branch]);
    assert_eq!((&one[..], &three[..]), ("one\n", "one\nthree\n"));
    let replay = pbox_command().args(["replay", &format!("{journal}.{branch}")]).output().unwrap();
    assert!(replay.status.success(), "{}", String::from_utf8_lossy(&replay.stderr));
    // Each command's output, then its exit (`<name> <status>`).
    let replayed = String::from_utf8(replay.stdout).unwrap();
    let outputs: String =
        replayed.lines().filter(|l| !l.ends_with(" 0")).map(|l| l.to_owned() + "\n").collect();
    assert_eq!(outputs, one + &three, "{replayed}");
    let at_two = Stopping::start(&["load", &journal, "--at", &two]);
    let at = Stopping::start(&["branch", &at_two]);
    let at: &str = &at;
    assert_eq!(pbox(&["exec", at, "cat", "/f"]), "one\ntwo\n");
    pbox(&["stop", at]);
    let replayed = pbox(&["replay", &format!("{journal}.{at}")]);
    assert!(replayed.contains("one\n") && !replayed.contains("three"), "{replayed}");
    drop(at_two);
    // A checkpoint cut short fails `--at` past it, so it was read; at 0,
    // before it, the branch boots.
    let bytes = std::fs::read(&checkpoint).unwrap();
    std::fs::write(&checkpoint, &bytes[..bytes.len() - 16]).unwrap();
    let cut = pbox_command().args(["load", &journal, "--at", &two]).output().unwrap();
    assert!(!cut.status.success());
    // One pointing at another journal (a byte of the name changed) is
    // passed over: the branch boots.
    let header = 4 + u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    let mut other = bytes[..bytes.len() - 16].to_vec();
    other[header - 2] ^= 1;
    std::fs::write(&checkpoint, other).unwrap();
    let booted = Stopping::start(&["branch", &journal, "--at", &two]);
    assert_eq!(pbox(&["exec", &booted, "cat", "/f"]), "one\ntwo\n");
    Stopping::start(&["load", &journal, "--at", "0"]);
    for file in [journal, checkpoint, after] {
        std::fs::remove_file(file).unwrap();
    }
}

/// The parent's checkpoint at the cut can supply a grandchild's whole
/// prefix. Even a later checkpoint below the requested index is outside it.
#[test]
fn replay_inherits_only_shared_checkpoints() {
    let (root, journal) = recorded("inherited");
    pbox(&["exec", &root, "sh", "-c", "echo root > /f"]);
    let shared = pbox(&["save", &root, "shared"]);
    let fork = checkpoint(shared.trim()).index;
    pbox(&["exec", &root, "sh", "-c", "echo wrong > /f"]);
    let later = pbox(&["save", &root, "later"]);
    pbox(&["stop", &root]);
    let child = Stopping::start(&["branch", later.trim()]);
    let parent = format!("{journal}.{}", &*child);
    // Rewind to before the child's fork, then pass the later checkpoint's index.
    let leaf = Stopping::start(&["branch", &parent, "--at", &fork.to_string()]);
    pbox(&["stop", &child]);
    pbox(&["exec", &leaf, "sh", "-c", "echo leaf >> /f"]);
    // Back-to-back commands can skip idle polls. Advance by journal
    // position rather than assuming a fixed number of events per command.
    let path = format!("{journal}.{}", &*leaf);
    let later = checkpoint(later.trim()).index;
    let mut at = index(&path) as u64;
    while at <= later {
        pbox(&["exec", &leaf, "true"]);
        let next = index(&path) as u64;
        assert!(next > at);
        at = next;
    }
    pbox(&["stop", &leaf]);
    // Only the checkpoint and the two branch journals are needed.
    std::fs::remove_file(&journal).unwrap();
    for (n, expected) in [(fork, "root\n"), (at, "root\nleaf\n")] {
        let copy = Stopping::start(&["branch", &path, "--at", &n.to_string()]);
        assert_eq!(pbox(&["exec", &copy, "cat", "/f"]), expected);
        let bytes = std::fs::read(format!("{journal}.{}", &*copy)).unwrap();
        let len = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert!(bytes[4..4 + len].ends_with(leaf.as_bytes()));
    }
    for file in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(file)).unwrap();
    }
}

/// A checkpoint is there whole or not at all: one whose writer dies
/// midway (a file size limit), its client gone too, leaves no file that
/// `pbox load <journal> --at` would take and fail to read.
#[test]
fn a_checkpoint_cut_short_is_never_there() {
    use picobox_abi::control::head;
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    let (id, journal) = recorded("cut");
    let id: &str = &id;
    pbox(&["exec", id, "true"]);
    let at = index(&journal).to_string();
    pbox(&["stop", id]);
    // Far short of a checkpoint: past it, its writer gets SIGXFSZ.
    let small = || {
        let limit = libc::rlimit { rlim_cur: 64 << 10, rlim_max: 64 << 10 };
        unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) };
        Ok(())
    };
    let mut replay = pbox_command();
    replay.args(["load", &journal, "--at", &at]);
    unsafe { replay.pre_exec(small) };
    let snapshot = String::from_utf8(replay.output().unwrap().stdout).unwrap();
    let snapshot = Stopping(snapshot.trim().to_owned());
    let socket = tests_common::data().join(format!("run/{}.sock", snapshot.0));
    let mut client = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    client.write_all(&[&head(b'c', 3)[..], b"cut"].concat()).unwrap();
    // To its end, the writer's: as a client killed, nothing is removed.
    client.read_to_end(&mut Vec::new()).unwrap();
    let checkpoint = format!("{journal}.cut.checkpoint");
    assert!(!std::path::Path::new(&checkpoint).exists(), "{checkpoint}");
    Stopping::start(&["load", &journal, "--at", &at]);
    std::fs::remove_file(journal).unwrap();
}

/// `pbox load <journal> --at` a checkpoint's own index reads no journal, so it
/// works with the journal unreadable; one past the index reads it.
#[test]
fn replay_at_a_checkpoints_index_reads_no_journal() {
    let (id, journal) = recorded("unread");
    pbox(&["exec", &id, "sh", "-c", "echo kept > /f"]);
    let file = pbox(&["save", &id, "kept"]).trim().to_owned();
    pbox(&["exec", &id, "sh", "-c", "echo changed > /f"]);
    pbox(&["stop", &id]);
    let at = checkpoint(&file).index;
    let mode = |mode| std::fs::set_permissions(&journal, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o200);
    let past = pbox_command().args(["load", &journal, "--at", &(at + 1).to_string()]).output();
    let snapshot = Stopping::start(&["load", &journal, "--at", &at.to_string()]);
    mode(0o600);
    assert!(!past.unwrap().status.success(), "replayed past the checkpoint unread");
    let branch = Stopping::start(&["branch", &snapshot]);
    assert_eq!(pbox(&["exec", &branch, "cat", "/f"]), "kept\n");
    pbox(&["stop", &branch]);
    let replayed = pbox(&["replay", &format!("{journal}.{}", &*branch)]);
    assert!(replayed.contains("kept\n") && !replayed.contains("changed"), "{replayed}");
    for branch in branches_of(&journal) {
        std::fs::remove_file(std::path::Path::new(&journal).with_file_name(branch)).unwrap();
    }
    std::fs::remove_file(journal).unwrap();
}

/// Stdin arrives whole and in order, whether a program reads a byte at a
/// time (a shell's `read`) or in big reads (`cat`); the kernel reads
/// ahead, so a byte at a time is not a host read each.
#[test]
fn stdin_read_ahead() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/stdin.pbox"));
    let input: String = (0..30000).map(|i| format!("{i}\n")).collect();
    // Lines to 20000 (109 KB) by `read`, the rest by `cat`, to the end.
    let script = r#"while read -r l && [ "$l" != 20000 ]; do echo "$l"; done; echo $l; cat"#;
    let mut child = pbox_command()
        .args(["run", "-i", "--journal", journal, &reference("busybox"), "sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    // Written meanwhile: the output, as long, fills its pipe first.
    let mut stdin = child.stdin.take().unwrap();
    let bytes = input.clone().into_bytes();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert_eq!((out.status.code(), out.stdout == input.as_bytes()), (Some(0), true));
    let reads = events(&std::fs::read(journal).unwrap()).len();
    assert!(reads < 10, "{reads} reads of the host");
}

/// An input is one call, so one event: `cat` of one line makes two, the
/// line and the end.
#[test]
fn one_event_per_input() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/input.pbox"));
    let child = pbox_command()
        .args(["run", "-i", "--journal", journal, &reference("busybox"), "cat"])
        .stdin(ready_stdin(b"x\n"))
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!((out.status.code(), &out.stdout[..]), (Some(0), &b"x\n"[..]));
    let inputs = [(2, b"x\n".to_vec()), (0, vec![])];
    assert_eq!(events(&std::fs::read(journal).unwrap()), inputs);
}

/// A run without `-i` reads no stdin: fd 0 is at its end at once, even
/// while the terminal's stays open with input in it (`cat` ends at once,
/// having read nothing), and the end is the journal's one input.
#[test]
fn no_stdin_ends_at_once() {
    let journal = fresh(concat!(env!("CARGO_TARGET_TMPDIR"), "/no-stdin.pbox"));
    let mut child = pbox_command()
        .args(["run", "--journal", journal, &reference("busybox"), "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    let mut open = child.stdin.take().unwrap();
    // Broken if `pbox` has already ended without the input, as it should.
    if let Err(e) = open.write_all(b"x\n") {
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
    }
    // Had cat waited for stdin (still open), test.sh's timeout ends this.
    let out = child.wait_with_output().unwrap();
    drop(open);
    assert_eq!((out.status.code(), &out.stdout[..]), (Some(0), &b""[..]));
    assert_eq!(events(&std::fs::read(journal).unwrap()), [(0, vec![])]);
}

/// Under `pbox run`, the program's fd 0 is read-only, as a pipe's read
/// end: a write to it fails with EBADF (not taken and dropped), and the
/// stdin given still comes whole after it.
#[test]
fn stdin_is_read_only() {
    let script = "echo x 2>&1 >&0; echo rc $?; cat";
    let mut child = pbox_command()
        .args(["run", "-i", &reference("busybox"), "sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map(Owned::new)
        .unwrap();
    child.stdin.take().unwrap().write_all(b"given\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Bad file descriptor"), "{stdout}");
    assert!(stdout.ends_with("rc 1\ngiven\n"), "{stdout}");
}

#[test]
fn an_indexed_load_needs_a_reopenable_parent() {
    let out = pbox_command().args(["load", "/dev/null", "--at", "0"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("regular file"));
}
