//! What the tests share, and the benchmarks take their images, podman's commands,
//! and the repo's root from: the images (containers.json, pulled and
//! mapped as `wl run` does), podman's runs and exports of them, and running
//! a VM in-process with a host that feeds it input and keeps its output
//! (`Captured`, `Script`).

use host::store::EARLIEST;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use worldline_image::{Builder, Node};
use worldline_vmm::{Exit, Host, Mmap, Net, Run, Vm};

/// How much of `vm`'s guest RAM the host holds now and can't take back, in
/// bytes: resident, less what was freed lazily. RAM is several mappings
/// (huge pages or not): all of them count.
pub fn resident(vm: &Vm) -> usize {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let ram = vm.ram();
    let mut kb = 0;
    let mut inside = false;
    for line in smaps.lines() {
        let mut fields = line.split_whitespace();
        let (name, value) = (fields.next().unwrap_or(""), fields.next().unwrap_or(""));
        let parse = |hex| usize::from_str_radix(hex, 16).unwrap();
        match name.split_once('-') {
            Some((from, to)) => inside = parse(from) < ram.end && parse(to) > ram.start,
            None if inside && name == "Rss:" => kb += value.parse::<usize>().unwrap(),
            None if inside && name == "LazyFree:" => kb -= value.parse::<usize>().unwrap(),
            None => {}
        }
    }
    kb << 10
}

/// containers.json: for each image, its pinned reference and the cases.
pub fn spec() -> Value {
    serde_json::from_str(include_str!("containers.json")).unwrap()
}

/// An image's pinned reference, by its name in containers.json.
pub fn reference(name: &str) -> String {
    spec()[name]["image"].as_str().unwrap().into()
}

/// The repository.
pub fn root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").canonicalize().unwrap()
}

/// The config of `reference`, which must have been pulled.
pub fn config(reference: &str) -> host::store::Config {
    let hex = host::store::resolve(&host::store::data_dir(), reference).unwrap().unwrap();
    host::store::config(&host::store::data_dir(), &hex).unwrap()
}

/// An image pinned by the digest of its linux/amd64 manifest
/// (`name@sha256:...`): pulled into data/ on first use, flattened, and
/// mapped, as `wl run` does; once per process.
pub fn image(reference: &str) -> &'static Mmap {
    static CACHE: Mutex<BTreeMap<String, &'static Mmap>> = Mutex::new(BTreeMap::new());
    let mut cache = CACHE.lock().unwrap();
    cache.entry(reference.into()).or_insert_with(|| {
        let (_, path) = host::store::image(&host::store::data_dir(), reference).unwrap();
        Box::leak(Box::new(Mmap::image(&path).unwrap()))
    })
}

/// The name podman needs, with the registry.
pub fn qualified(reference: &str) -> String {
    host::store::qualified(reference).unwrap()
}

/// `reference` into podman's storage from wl's store (an OCI layout, pulled
/// into first if need be), so podman downloads nothing; but from its
/// registry if its manifest is Docker's (Terminal-Bench's images), which
/// podman reads only from a registry, and converting it would change its
/// digest. Before `podman_run`, and not inside anything timed (half a
/// second, even when podman has it).
pub fn podman_pull(reference: &str) {
    let data = host::store::data_dir();
    let hex = match host::store::resolve(&data, reference).unwrap() {
        Some(hex) => hex,
        None => host::store::pull(&data, reference).unwrap(),
    };
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(host::store::blob(&data, &hex)).unwrap()).unwrap();
    let source = if manifest["mediaType"] == DOCKER_MANIFEST {
        qualified(reference)
    } else {
        format!("oci:{}:{}", data.join("oci").display(), qualified(reference))
    };
    let out = Command::new("podman").args(["pull", "-q", &source]).output().unwrap();
    assert!(out.status.success(), "{source}: {}", String::from_utf8_lossy(&out.stderr));
}

const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// `podman run` with `flags`, offline unless `net`, of `reference` (see
/// `podman_pull`); the command to run in it goes after.
pub fn podman_run(flags: &[&str], net: bool, reference: &str) -> Command {
    let mut c = Command::new("podman");
    c.arg("run").args(flags);
    if !net {
        c.arg("--network=none");
    }
    c.arg(qualified(reference));
    c
}

/// The files of a container podman creates from `reference`, as a tar.
pub fn podman_export(reference: &str) -> Vec<u8> {
    let podman = |args: &[&str]| {
        let out = Command::new("podman").args(args).output().unwrap();
        assert!(out.status.success(), "podman {args:?}");
        out.stdout
    };
    podman_pull(reference);
    let id = String::from_utf8(podman(&["create", &qualified(reference)])).unwrap();
    let tar = podman(&["export", id.trim()]);
    podman(&["rm", id.trim()]);
    tar
}

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub output: String,
    pub exit: Exit,
}

/// A VM's host for tests: stdin from a buffer, the output and the
/// kernel's messages kept, and the network.
#[derive(Default)]
pub struct Captured<'a> {
    pub stdin: &'a [u8],
    pub output: Vec<u8>,
    pub log: Vec<u8>,
    pub net: Net,
}

impl Host for Captured<'_> {
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.output.extend(bytes);
        Ok(())
    }
    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.log.extend(bytes);
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.stdin.len());
        buf[..n].copy_from_slice(&self.stdin[..n]);
        self.stdin = &self.stdin[n..];
        Ok(n)
    }
    fn net(&mut self, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        Ok(self.net.call(request, answer))
    }
}

/// A fresh VM to run `cmd` on `image`, as a test does: the earliest wall
/// clock, the usual RAM, stdin if `stdin`, and the kernel's log (tests read it).
pub fn boot<'a>(image: &'a Mmap, cmd: &[&str], env: &[&str], cwd: &str, stdin: bool) -> Vm<'a> {
    let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    let run = Run {
        cmd: strings(cmd),
        env: strings(env),
        cwd: cwd.into(),
        time: EARLIEST,
        stdin,
        memory: worldline_vmm::RAM_SIZE,
    };
    host::boot(image, &run, true).unwrap()
}

/// Run `cmd` on `image` in the VM twice; both runs must match exactly.
pub fn vm(image: &Mmap, cmd: &[&str]) -> Outcome {
    let env = [&format!("PATH={}", host::store::DEFAULT_PATH)[..]];
    vm_log(image, cmd, &env, "/", None).0
}

/// The same, with an environment, a directory, and stdin (or none), and
/// returning the kernel's messages too.
pub fn vm_log(
    image: &Mmap,
    cmd: &[&str],
    env: &[&str],
    cwd: &str,
    stdin: Option<&[u8]>,
) -> (Outcome, String) {
    let first = run(image, cmd, env, cwd, stdin);
    assert_eq!(first, run(image, cmd, env, cwd, stdin), "{cmd:?}: two runs in the VM differ");
    // Shown for failing tests, or all with `-- --nocapture`.
    let (out, log) = &first;
    print!("$ {}\n{}{log}[{:?}]\n", cmd.join(" "), out.output, out.exit);
    first
}

/// Run `cmd` on `image` in the VM once: what it printed and how it ended,
/// and the kernel's messages.
pub fn run(
    image: &Mmap,
    cmd: &[&str],
    env: &[&str],
    cwd: &str,
    stdin: Option<&[u8]>,
) -> (Outcome, String) {
    let mut vm = boot(image, cmd, env, cwd, stdin.is_some());
    let mut host = Captured { stdin: stdin.unwrap_or_default(), ..Captured::default() };
    let exit = vm.run(&mut host).unwrap();
    let output = String::from_utf8_lossy(&host.output).into();
    (Outcome { output, exit }, String::from_utf8_lossy(&host.log).into_owned())
}

/// A guest program of tests/guest/src/bin (hello, ops, ...): its path.
/// They are built the first time one is asked for, for the bare-metal
/// target, into target/guest/ (a directory of their own: the `cargo test`
/// running this holds target/'s lock), static and not position-independent:
/// they run where they are linked, with no loader to apply relocations.
pub fn guest(name: &str) -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let dir = BUILT.get_or_init(|| {
        let dir = root().join("target/guest");
        let mut cargo = Command::new(env!("CARGO"));
        cargo.args(["build", "--release", "-p", "worldline-guest-tests"]);
        cargo.args(["--target", "x86_64-unknown-none", "--target-dir"]).arg(&dir);
        cargo.env("CARGO_ENCODED_RUSTFLAGS", "-Crelocation-model=static").env_remove("RUSTFLAGS");
        assert!(
            cargo.current_dir(root()).status().unwrap().success(),
            "building the guest programs"
        );
        dir.join("x86_64-unknown-none/release")
    });
    dir.join(name)
}

/// What a file of an image made by `image_of` is.
#[derive(Clone, Copy)]
pub enum Content<'a> {
    /// Its bytes and mode.
    File(&'a [u8], u32),
    /// A symlink, to this.
    Symlink(&'a str),
}

/// An image of `files` (each its path in the image, and what it is), at
/// target/images/<name>.image, mapped as `wl run` maps an image.
pub fn image_of(name: &str, files: &[(&str, Content)]) -> Mmap {
    let dir = root().join("target/images");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.image"));
    let mut tree = Builder::new(fs::File::create(&path).unwrap()).unwrap();
    for (at, content) in files {
        let node = match content {
            Content::File(data, mode) => Node::new(tree.file(*data).unwrap(), *mode),
            Content::Symlink(target) => Node::symlink(target),
        };
        tree.insert(at, node);
    }
    tree.finish().unwrap();
    Mmap::image(&path).unwrap()
}

/// Stdin in chunks, where `None` pauses the VM; the output kept.
#[derive(Default)]
pub struct Script {
    pub input: VecDeque<Option<Vec<u8>>>,
    pub output: Vec<u8>,
}

impl Host for Script {
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.output.extend(bytes);
        Ok(())
    }
    fn log(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(Some(chunk)) = self.input.front_mut() else {
            self.input.pop_front();
            return Err(io::ErrorKind::Interrupted.into());
        };
        let n = buf.len().min(chunk.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        chunk.drain(..n);
        if chunk.is_empty() {
            self.input.pop_front();
        }
        Ok(n)
    }
    fn net(&mut self, _: &[u8], _: &mut [u8]) -> io::Result<usize> {
        unreachable!()
    }
}

impl Script {
    /// Stdin a line at a time; when they run out, the VM pauses.
    pub fn lines(lines: &[&str]) -> Script {
        let input = lines.iter().map(|l| Some(l.as_bytes().to_vec())).collect();
        Script { input, output: Vec::new() }
    }
}

/// Run `cmd` on the host with `stdin` as its input.
pub fn native(cmd: &mut Command, stdin: &str) -> Outcome {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let result = child.wait_with_output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome { output: String::from_utf8_lossy(&result.stdout).into(), exit: Exit::Code(code as u8) }
}
