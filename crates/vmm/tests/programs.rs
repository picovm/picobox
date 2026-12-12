//! Runs programs in the VM: the test programs (crates/guest-tests/src/bin/,
//! built by cargo for their own target as an artifact dev-dependency) and
//! busybox from the busybox:musl image (fetched by setup.sh).
//!
//! In the VM, a test program runs as /prog on an image that also holds
//! FIXTURE under /; natively, it runs in a temporary directory holding
//! FIXTURE. Programs use relative paths, so both see the same files.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::{env, fs, os::unix};
use worldline_image::{Builder, Image, Node};
use worldline_vmm::Exit;

const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Path of a test program, e.g. `program!("hello")`.
macro_rules! program {
    ($name:literal) => {
        env!(concat!("CARGO_BIN_FILE_WORLDLINE_GUEST_TESTS_", $name))
    };
}

enum Fixture {
    File(&'static [u8], u32),
    Symlink(&'static str),
}

const FIXTURE: &[(&str, Fixture)] = &[
    ("data/hello.txt", Fixture::File(b"hello world\n", 0o644)),
    ("data/sub/inner.txt", Fixture::File(b"inner\n", 0o600)),
    ("data/link", Fixture::Symlink("hello.txt")),
];

#[derive(Debug, PartialEq)]
struct Outcome {
    output: String,
    exit: Exit,
}

/// Run `cmd` on `image` in the VM twice; both runs must match exactly.
fn vm(image: &[u8], cmd: &[&str]) -> Outcome {
    let run = || {
        let mut output = Vec::new();
        let exit = worldline_vmm::run(image, cmd, &[PATH], &mut output).unwrap();
        Outcome {
            output: String::from_utf8_lossy(&output).into(),
            exit,
        }
    };
    let first = run();
    assert_eq!(first, run(), "{cmd:?}: two runs in the VM differ");
    first
}

fn native(cmd: &mut Command) -> Outcome {
    let result = cmd.output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome {
        output: String::from_utf8_lossy(&result.stdout).into(),
        exit: Exit::Code(code as u8),
    }
}

fn run_in_vm(program: &str) -> Outcome {
    let mut tree = Builder::default();
    tree.insert("prog", Node::file(&fs::read(program).unwrap(), 0o755));
    for (path, f) in FIXTURE {
        let node = match f {
            Fixture::File(data, mode) => Node::file(data, *mode),
            Fixture::Symlink(target) => Node::symlink(target),
        };
        tree.insert(path, node);
    }
    vm(&tree.build(), &["/prog"])
}

fn run_natively(program: &str) -> Outcome {
    let name = program.rsplit('/').next().unwrap();
    let dir = env::temp_dir().join(format!("worldline-{}-{name}", std::process::id()));
    for (path, f) in FIXTURE {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match f {
            Fixture::File(data, mode) => {
                fs::write(&path, data).unwrap();
                fs::set_permissions(&path, unix::fs::PermissionsExt::from_mode(*mode)).unwrap();
            }
            Fixture::Symlink(target) => unix::fs::symlink(target, &path).unwrap(),
        }
    }
    let outcome = native(Command::new(program).current_dir(&dir));
    fs::remove_dir_all(&dir).unwrap();
    outcome
}

/// The program must behave in the VM exactly as it does natively.
fn assert_same_as_host(program: &str) {
    assert_eq!(
        run_in_vm(program),
        run_natively(program),
        "{program}: VM vs. host"
    );
}

fn assert_kernel_panics(program: &str) {
    assert_eq!(run_in_vm(program).exit, Exit::KernelPanic);
}

#[test]
fn hello() {
    assert_same_as_host(program!("hello"));
}

#[test]
fn enosys() {
    assert_same_as_host(program!("enosys"));
}

#[test]
fn regs() {
    assert_same_as_host(program!("regs"));
}

#[test]
fn bigwrite() {
    assert_same_as_host(program!("bigwrite"));
}

#[test]
fn files() {
    assert_same_as_host(program!("files"));
}

#[test]
fn undefined_instruction_panics_kernel() {
    assert_kernel_panics(program!("udf"));
}

#[test]
fn timer_access_panics_kernel() {
    assert_kernel_panics(program!("timer"));
}

/// The busybox:musl image (linux/amd64, pinned), fetched on first use and
/// imported once per test run. Kept in oci/, not target/ (CI's cache prunes
/// target/), under a name with the digest, so a stale cache can't stand in.
fn busybox() -> &'static [u8] {
    static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let hex = "0bea5460e5899381903a36e09247aa910cbe7df2e3cea9c57a0448ae518700a2";
        let oci = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../oci/busybox-{hex}"));
        if !oci.exists() {
            // Fetch next to it and rename, so an interrupted fetch leaves nothing.
            let tmp = oci.with_extension("tmp");
            let _ = fs::remove_dir_all(&tmp);
            fs::create_dir_all(oci.parent().unwrap()).unwrap();
            let status = Command::new("skopeo")
                .args([
                    "copy",
                    "-q",
                    &format!("docker://docker.io/library/busybox@sha256:{hex}"),
                ])
                .arg(format!("oci:{}:musl", tmp.display()))
                .status()
                .expect("skopeo not found: run ./setup.sh");
            assert!(status.success(), "skopeo failed to fetch busybox");
            fs::rename(&tmp, &oci).unwrap();
        }
        worldline_vmm::import(&oci).unwrap().build()
    })
}

/// The image's busybox binary, as a host file, to run natively.
fn busybox_on_host() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let img = Image::new(busybox()).unwrap();
        let bin = img.child(&img.root(), b"bin").unwrap();
        let file = img.child(&bin, b"busybox").unwrap();
        // Named busybox: it picks the applet by argv[0] otherwise.
        let dir = env::temp_dir().join(format!("worldline-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("busybox");
        fs::write(&path, img.data(&file)).unwrap();
        fs::set_permissions(&path, unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        path
    })
}

#[test]
fn busybox_applets() {
    let cmds: &[&[&str]] = &[
        &["echo", "hi"],
        &["seq", "3"],
        &["false"],
        &["expr", "6", "*", "7"],
        &["basename", "/a/b.txt", ".txt"],
        &["sh", "-c", "x=6; echo $((x * 7)); exit 3"],
        &["printf", "%s-%d\\n", "a", "1"],
    ];
    for cmd in cmds {
        let host = native(Command::new(busybox_on_host()).args(*cmd));
        assert_eq!(vm(busybox(), cmd), host, "{cmd:?}: VM vs. host");
    }
}

/// File-reading applets see the image.
#[test]
fn busybox_files() {
    let img = Image::new(busybox()).unwrap();
    let root = img.root();
    let names: Vec<String> = img
        .children(&root)
        .map(|e| String::from_utf8(img.name(&e).to_vec()).unwrap() + "\n")
        .collect();
    assert_eq!(vm(busybox(), &["ls", "/"]).output, names.concat());

    let etc = img.child(&root, b"etc").unwrap();
    let passwd = img.data(&img.child(&etc, b"passwd").unwrap());
    let cat = vm(busybox(), &["cat", "/etc/passwd"]);
    assert_eq!((cat.output.as_bytes(), cat.exit), (passwd, Exit::Code(0)));
}

#[test]
fn tls() {
    assert_same_as_host(program!("tls"));
}

#[test]
fn writes() {
    assert_same_as_host(program!("writes"));
}

/// Redirections, with shell builtins only (no fork yet).
#[test]
fn busybox_shell_writes() {
    let script =
        "echo hi > /tmp/x; echo more >> /tmp/x; while read l; do echo \"<$l>\"; done < /tmp/x";
    let out = vm(busybox(), &["sh", "-c", script]);
    assert_eq!(out.output, "<hi>\n<more>\n");
}
