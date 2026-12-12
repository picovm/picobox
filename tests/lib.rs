//! What the tests share, and the benchmarks take their images, docker's and podman's commands,
//! and the repo's root from: the images (containers.json, pulled and
//! mapped as `nook run` does), docker's and podman's runs and exports of them, and running
//! a VM in-process with a host that feeds it input and keeps its output
//! (`Captured`).

use host::journal::{self, Header, Record, Replay};
use host::store::EARLIEST;
use host::{Exit, Host, Mmap, Run, Vm};
use kernook_image::{Builder, Node};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// How much of `vm`'s guest RAM and disk the host holds now and can't take
/// back, in bytes: its own pages (anonymous: not the image's pages in the
/// page cache, shared, but its copies of those it wrote), less what was
/// freed lazily. Each is several mappings (huge pages or not, the image or
/// not): all of them count.
pub fn resident(vm: &Vm) -> usize {
    let smaps = smaps(vm);
    (kb(&smaps, "Anonymous") - kb(&smaps, "LazyFree")) << 10
}

/// The sum of `field` (in kB) over the mappings in `smaps`.
pub fn kb(smaps: &str, field: &str) -> usize {
    let values = smaps.lines().filter_map(|l| l.strip_prefix(field)?.strip_prefix(':'));
    values.map(|v| v.trim().trim_end_matches(" kB").parse::<usize>().unwrap()).sum()
}

/// /proc/self/smaps' lines for `vm`'s guest RAM and disk: each of their
/// mappings, and what the host holds of it.
pub fn smaps(vm: &Vm) -> String {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let memory = vm.memory();
    let parse = |hex| usize::from_str_radix(hex, 16).unwrap();
    let mut out = String::new();
    let mut inside = false;
    for line in smaps.lines() {
        let range = line.split_whitespace().next().and_then(|r| r.split_once('-'));
        // Only a mapping's first line has a '-' in its first word.
        if let Some((from, to)) = range {
            inside = memory.iter().any(|m| parse(from) < m.end && parse(to) > m.start);
        }
        if inside {
            out += line;
            out.push('\n');
        }
    }
    out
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
/// (`name@sha256:...`): pulled into data/ on first use, its layers
/// converted and mapped, as `nook run` does; once per process.
pub fn image(reference: &str) -> &'static [Mmap] {
    static CACHE: Mutex<BTreeMap<String, &'static [Mmap]>> = Mutex::new(BTreeMap::new());
    let mut cache = CACHE.lock().unwrap();
    cache.entry(reference.into()).or_insert_with(|| {
        let (_, paths) = host::store::image(&host::store::data_dir(), reference).unwrap();
        paths.iter().map(|p| Mmap::layer(p).unwrap()).collect::<Vec<_>>().leak()
    })
}

/// The name docker and podman need, with the registry.
pub fn qualified(reference: &str) -> String {
    host::store::qualified(reference).unwrap()
}

/// `reference` into podman's storage from nook's store (an OCI layout, pulled
/// into first if need be), so podman downloads nothing; but from its
/// registry if its manifest is Docker's (SWE-bench's and Terminal-Bench's), which
/// podman reads only from a registry, and converting it would change its
/// digest. Before `container_run`, and not inside anything timed (half a
/// second, even when podman has it). Podman's storage refuses a pull while
/// it is busy ("database is locked": other runs and pulls, the benchmarks'
/// workers' and other users' of this host), so a pull tries again. Podman's
/// error if it can't (rootless podman can't unpack some images: too few
/// ids in its user namespace).
pub fn podman_pull(reference: &str) -> Result<(), String> {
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
    for _ in 0..20 {
        let out = Command::new("podman").args(["pull", "-q", &source]).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            return Ok(());
        }
        if !err.contains("database is locked") {
            return Err(format!("{source}: {err}"));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    Err(format!("{source}: podman's storage stayed locked"))
}

const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// `reference` (pinned) into the storage of `runtime`, docker or podman,
/// before a run and outside anything timed: podman's from nook's store
/// (`podman_pull`); docker's from its registry (it reads no OCI layout),
/// unless it has it: Docker Hub counts each pull against a limit.
pub fn container_pull(runtime: &str, reference: &str) -> Result<(), String> {
    if runtime == "podman" {
        return podman_pull(reference);
    }
    let name = qualified(reference);
    let have = Command::new("docker").args(["image", "inspect", &name]).output().unwrap();
    if have.status.success() {
        return Ok(());
    }
    let out = Command::new("docker").args(["pull", "-q", &name]).output().unwrap();
    if !out.status.success() {
        return Err(format!("{name}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

/// `runtime run` (docker or podman) with `flags` of `reference` (see
/// `container_pull`), with the network as by default; the command goes after.
pub fn container_run(runtime: &str, flags: &[&str], reference: &str) -> Command {
    let mut c = Command::new(runtime);
    c.arg("run").args(flags);
    c.arg(qualified(reference));
    c
}

/// The files of a container `runtime` creates from `reference`, as a tar.
pub fn container_export(runtime: &str, reference: &str) -> Vec<u8> {
    let cli = |args: &[&str]| {
        let out = Command::new(runtime).args(args).output().unwrap();
        assert!(out.status.success(), "{runtime} {args:?}");
        out.stdout
    };
    container_pull(runtime, reference).unwrap();
    let id = String::from_utf8(cli(&["create", &qualified(reference)])).unwrap();
    let tar = cli(&["export", id.trim()]);
    cli(&["rm", id.trim()]);
    tar
}

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub output: String,
    pub exit: Exit,
}

/// A VM's host for tests: stdin from `input`, in chunks, where `None`
/// pauses the VM (and none left is its end); the output, errors, and
/// kernel's messages kept; no real time (the network is the VM's).
#[derive(Default)]
pub struct Captured {
    pub input: VecDeque<Option<Vec<u8>>>,
    pub output: Vec<u8>,
    pub errors: Vec<u8>,
    pub log: Vec<u8>,
}

impl Captured {
    /// Stdin all at once, or none.
    pub fn stdin(stdin: Option<&[u8]>) -> Captured {
        let input = stdin.map(|s| Some(s.to_vec())).into_iter().collect();
        Captured { input, ..Captured::default() }
    }

    /// Stdin a line at a time; when they run out, the VM pauses.
    pub fn lines(lines: &[&str]) -> Captured {
        let input = lines.iter().map(|l| Some(l.as_bytes().to_vec())).chain([None]).collect();
        Captured { input, ..Captured::default() }
    }
}

impl Host for Captured {
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.output.extend(bytes);
        Ok(())
    }
    fn stderr(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.errors.extend(bytes);
        Ok(())
    }
    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.log.extend(bytes);
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(next) = self.input.front_mut() else { return Ok(0) };
        let Some(chunk) = next else {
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
    /// No real time: the same run twice reads the same clock.
    fn now(&mut self) -> io::Result<u64> {
        Ok(0)
    }
}

/// A fresh VM to run `cmd` on `image`, as a test does: the earliest wall
/// clock, the usual RAM, stdin if `stdin`, and the kernel's log (tests read it).
pub fn boot(image: &[Mmap], cmd: &[&str], env: &[&str], cwd: &str, stdin: bool) -> Vm {
    host::boot(image, &test_run(cmd, env, cwd, stdin), true).unwrap()
}

fn test_run(cmd: &[&str], env: &[&str], cwd: &str, stdin: bool) -> Run {
    let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    Run {
        cmd: strings(cmd),
        env: strings(env),
        cwd: cwd.into(),
        time: EARLIEST,
        stdin,
        memory: host::RAM_SIZE,
    }
}

/// Run `cmd` on `image` in the VM, recorded, and replay it; both must
/// match exactly. Two live runs needn't: the network brings in the host's
/// time and which socket is ready first.
pub fn vm(image: &[Mmap], cmd: &[&str]) -> Outcome {
    let env = [&format!("PATH={}", host::store::DEFAULT_PATH)[..]];
    vm_log(image, cmd, &env, "/", None).0
}

/// The same, with an environment, a directory, and stdin (or none), and
/// returning the kernel's messages too.
pub fn vm_log(
    image: &[Mmap],
    cmd: &[&str],
    env: &[&str],
    cwd: &str,
    stdin: Option<&[u8]>,
) -> (Outcome, String) {
    let header = Header { image: String::new(), run: test_run(cmd, env, cwd, stdin.is_some()) };
    let mut journal = Vec::new();
    let record = Record::new(Captured::stdin(stdin), &mut journal, &header).unwrap();
    let first = run_on(image, &header.run, record, Record::finish);
    let (_, records) = journal::parse(&journal).unwrap();
    let replay = Replay::new(Captured::default(), records);
    let again = run_on(image, &header.run, replay, Replay::finish);
    assert_eq!(first, again, "{cmd:?}: a run in the VM and its replay differ");
    // Shown for failing tests, or all with `-- --nocapture`.
    let (out, log) = &first;
    print!("$ {}\n{}{log}[{:?}]\n", cmd.join(" "), out.output, out.exit);
    first
}

/// Run `cmd` on `image` in the VM once: what it printed and how it ended,
/// and the kernel's messages.
pub fn run(
    image: &[Mmap],
    cmd: &[&str],
    env: &[&str],
    cwd: &str,
    stdin: Option<&[u8]>,
) -> (Outcome, String) {
    let run = test_run(cmd, env, cwd, stdin.is_some());
    run_on(image, &run, Captured::stdin(stdin), |host, _| Ok(host))
}

/// Run `run` on `image`, served by `host`, a `Captured` or a journal
/// wrapping one, which `finish` unwraps.
fn run_on<H: Host>(
    image: &[Mmap],
    run: &Run,
    mut host: H,
    finish: impl FnOnce(H, &Exit) -> io::Result<Captured>,
) -> (Outcome, String) {
    let mut vm = host::boot(image, run, true).unwrap();
    let exit = vm.run(&mut host).unwrap();
    let host = finish(host, &exit).unwrap();
    let output = String::from_utf8_lossy(&host.output).into();
    (Outcome { output, exit }, String::from_utf8_lossy(&host.log).into_owned())
}

/// What the kernel logged as missing in `log` (syscalls, /proc and /sys
/// paths, control messages), each once, sorted.
pub fn missing(log: &str) -> Vec<String> {
    let mut missing: Vec<String> =
        log.lines().filter_map(|l| l.strip_prefix("missing ")).map(str::to_owned).collect();
    missing.sort();
    missing.dedup();
    missing
}

/// What the cpuid guest program prints: the VMM's pinned CPU (its
/// arch.rs). GenuineIntel, family 6, model 0x3f (Haswell), x86-64-v3,
/// ERMS, and XSAVEOPT, with OSXSAVE and the APIC bit as KVM sets them;
/// XCR0 x87, SSE, and AVX.
pub const PINNED_CPUID: &str = "\
    0x0.0: d 756e6547 6c65746e 49656e69\n\
    0x1.0: 306f2 800 3ed83203 78bab7d\n\
    0x2.0: ff01 0 0 0\n\
    0x4.0: 121 1c0003f 3f 0\n\
    0x4.1: 122 1c0003f 3f 0\n\
    0x4.2: 143 1c0003f 1ff 0\n\
    0x4.3: 163 4c0003f 4fff 0\n\
    0x7.0: 0 328 0 0\n\
    0xd.0: 7 340 340 0\n\
    0xd.1: 1 0 0 0\n\
    0xd.2: 100 240 0 0\n\
    0x80000000.0: 80000008 0 0 0\n\
    0x80000001.0: 0 0 21 2c100800\n\
    0x80000006.0: 0 0 1006040 0\n\
    0x80000008.0: 3027 0 0 0\n\
    xcr0: 0x7\n";

/// A guest program of tests/guest/src/bin (files, threads, ...): its path.
/// build.rs builds them, for the bare-metal target.
pub fn guest(name: &str) -> PathBuf {
    PathBuf::from(env!("KERNOOK_GUEST")).join(name)
}

/// What a file of an image made by `image_of` (or a layer by `layer_of`)
/// is.
#[derive(Clone, Copy)]
pub enum Content<'a> {
    /// Its bytes and mode.
    File(&'a [u8], u32),
    /// A symlink, to this.
    Symlink(&'a str),
    /// A directory, with this mode.
    Dir(u32),
    /// A hard link to this path, earlier in the layer.
    Link(&'a str),
    /// A whiteout: the name is gone from lower layers.
    Whiteout,
    /// What lower layers have under this directory is hidden.
    Opaque,
}

/// A layer of `files` (each its path, and what it is), at
/// target/images/<name>.layer, mapped as `nook run` maps a layer.
pub fn layer_of(name: &str, files: &[(&str, Content)]) -> Mmap {
    let dir = root().join("target/images");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.layer"));
    let mut tree = Builder::new(fs::File::create(&path).unwrap()).unwrap();
    for (at, content) in files {
        let node = match content {
            Content::File(data, mode) => Node::new(tree.file(*data).unwrap(), *mode),
            Content::Symlink(target) => Node::symlink(target),
            Content::Dir(mode) => Node::dir(*mode),
            Content::Link(target) => tree.get(target).unwrap().clone(),
            Content::Whiteout => {
                tree.whiteout(at);
                continue;
            }
            Content::Opaque => {
                tree.opaque(at);
                continue;
            }
        };
        tree.insert(at, node);
    }
    tree.finish().unwrap();
    Mmap::layer(&path).unwrap()
}

/// An image of one layer of `files` (`layer_of`).
pub fn image_of(name: &str, files: &[(&str, Content)]) -> Vec<Mmap> {
    vec![layer_of(name, files)]
}

/// Run `cmd` on the host with `stdin` as its input.
pub fn native(cmd: &mut Command, stdin: &str) -> Outcome {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let result = child.wait_with_output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome { output: String::from_utf8_lossy(&result.stdout).into(), exit: Exit::Code(code as u8) }
}
