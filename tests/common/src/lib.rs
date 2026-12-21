//! What the tests share: the images (pulled and opened as `pbox run`
//! does), running a VM in-process with a host that feeds it input and
//! keeps its output (`Captured`).

use picobox_abi::*;
use picobox_oci::{Changeset, Kind, LayerBuilder, Node};
use picobox_runtime::counts::{self, Count, timed_counter};
use picobox_runtime::image::EARLIEST;
use picobox_runtime::journal::{self, Header};
use picobox_runtime::record::Recorder;
use picobox_runtime::replay::Replay;
use picobox_runtime::{BootConfig, Exec, Image, ImageFile};
use picobox_vmm::live::{HostIo, Input, Live};
use picobox_vmm::{Exit, Ran, Responder, Vm};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

/// The test process's data directory, `<tmp>/pbox-test-<pid>/picobox`
/// (short, so its sockets' paths stay well under sun_path's 108 bytes), so
/// one process's `pbox ps`, which removes the records and sockets of
/// servers gone, can't take those another's case still checks for. Its
/// images are the tests' store's,
/// `${XDG_DATA_HOME:-~/.local/share}/picobox-test-store`, linked: oci/
/// (names and blobs), layers/, meta/, kernel/ and builds/ are shared, as
/// every `pbox` shares them, and run/ alone is the process's. The first
/// run pulls what the tests need into it; later runs reuse it (rm -rf it
/// to start over). Never the user's data directory, so a test's gc or
/// build can't take the user's images; `command` gives it to a `pbox`.
pub fn data() -> &'static Path {
    static DATA: OnceLock<PathBuf> = OnceLock::new();
    DATA.get_or_init(|| {
        let tmp = std::env::temp_dir();
        // Those of processes gone (a pid ends its directory's name).
        for dir in fs::read_dir(&tmp).unwrap().flatten() {
            let name = dir.file_name();
            let pid = name.to_str().and_then(|name| name.strip_prefix("pbox-test-"));
            if pid.is_some_and(|pid| !Path::new("/proc").join(pid).exists()) {
                let _ = fs::remove_dir_all(dir.path()); // another's, if it can't
            }
        }
        let store = picobox_runtime::store::data_dir().with_file_name("picobox-test-store");
        let home = tmp.join(format!("pbox-test-{}", process::id()));
        let _ = fs::remove_dir_all(&home); // a gone process's of this pid
        let data = home.join("picobox");
        fs::create_dir_all(&data).unwrap();
        for shared in ["oci", "layers", "meta", "kernel", "builds"] {
            fs::create_dir_all(store.join(shared)).unwrap();
            std::os::unix::fs::symlink(store.join(shared), data.join(shared)).unwrap();
        }
        data
    })
}

/// A command whose `pbox` (or binding's) uses `data`: every one the tests
/// run that could reach a data directory.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env("XDG_DATA_HOME", data().parent().unwrap());
    command
}

/// An image's pinned reference, by its name in images.json.
pub fn reference(name: &str) -> String {
    let images: Value = serde_json::from_str(include_str!("../../images/images.json")).unwrap();
    let image = images[name]["image"].as_str();
    image.unwrap_or_else(|| panic!("no image {name}")).into()
}

/// The repository.
pub fn root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// The build's target directory: `CARGO_TARGET_DIR` if it was set for the
/// build, else the repository's target/.
pub fn target() -> PathBuf {
    root().join(option_env!("CARGO_TARGET_DIR").unwrap_or("target"))
}

/// `pbox`, with `pbox-oci` beside it, as it execs that: cargo keeps
/// each binary of the artifact dependency in a directory of its own, so
/// both are hard-linked into one (a symlink's exe would be its target),
/// each link made aside and renamed over the last; once per process.
pub fn pbox() -> &'static Path {
    static PBOX: OnceLock<PathBuf> = OnceLock::new();
    PBOX.get_or_init(|| {
        let dir = Path::new(env!("OUT_DIR")).join("pbox");
        fs::create_dir_all(&dir).unwrap();
        let bins = [
            ("pbox", env!("CARGO_BIN_FILE_PICOBOX_pbox")),
            ("pbox-oci", env!("CARGO_BIN_FILE_PICOBOX_pbox-oci")),
        ];
        for (name, built) in bins {
            let aside = dir.join(format!("{name}.{}", std::process::id()));
            let _ = fs::remove_file(&aside); // a gone process's of this pid
            fs::hard_link(built, &aside).unwrap();
            fs::rename(&aside, dir.join(name)).unwrap();
            // Left if the two were one file already (rename does nothing).
            let _ = fs::remove_file(&aside);
        }
        dir.join("pbox")
    })
}

/// The config of `reference` in the data directory `data` (the tests'
/// `data()`, or a caller's own), pulled first if it isn't (as `image`).
pub fn config(data: &Path, reference: &str) -> picobox_runtime::image::Config {
    cached_image(data, reference);
    let hex = picobox_runtime::image::resolve(data, reference).unwrap().unwrap();
    let manifest = picobox_runtime::image::read_json(data, &hex).unwrap();
    picobox_runtime::image::config(data, &manifest).unwrap()
}

/// An image pinned by the digest of its linux/amd64 manifest
/// (`name@sha256:...`): pulled into the tests' store on first use, its layers
/// converted and merged into its metadata, and opened, as `pbox run`
/// does; once per process.
pub fn image(reference: &str) -> &'static Image {
    cached_image(data(), reference)
}

/// `image` from the data directory `data`, once per process.
fn cached_image(data: &Path, reference: &str) -> &'static Image {
    type Cache = BTreeMap<(PathBuf, String), &'static Image>;
    static CACHE: Mutex<Cache> = Mutex::new(BTreeMap::new());
    let mut cache = CACHE.lock().unwrap();
    cache
        .entry((data.into(), reference.into()))
        .or_insert_with(|| Box::leak(Box::new(picobox_oci::image(data, reference).unwrap().1)))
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
    pub console: Vec<u8>,
}

impl Captured {
    /// A live host with stdin a line at a time; when they run out, the VM
    /// pauses.
    pub fn lines(lines: &[&str]) -> Live<Captured> {
        let input = lines.iter().map(|l| Some(l.as_bytes().to_vec())).chain([None]).collect();
        Live::new(Captured { input, ..Captured::default() })
    }
}

impl HostIo for Captured {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        let to = match channel {
            Channel::STDOUT => &mut self.output,
            Channel::STDERR => &mut self.errors,
            // A served command's end (init's EXITED message, b'e', its
            // code last), shown in the output as a line of its own; init's
            // other messages and writes to fd 0 dropped.
            Channel::CONTROL => {
                if bytes.first() == Some(&b'e')
                    && let Some(code) = bytes.last_chunk::<4>()
                {
                    let code = i32::from_le_bytes(*code);
                    self.output.extend(format!("= {code}\n").as_bytes());
                }
                return Ok(());
            }
            _ => &mut self.console, // CONSOLE
        };
        to.extend(bytes);
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
        let Some(next) = self.input.front_mut() else { return Ok(Input::Read(0)) };
        let Some(chunk) = next else {
            self.input.pop_front();
            return Ok(Input::Pause);
        };
        let n = buf.len().min(chunk.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        chunk.drain(..n);
        if chunk.is_empty() {
            self.input.pop_front();
        }
        Ok(Input::Read(n))
    }
    /// No real time: the same run twice reads the same clock.
    fn now(&mut self) -> io::Result<u64> {
        Ok(0)
    }
}

/// A live host whose stdin is a pipe, as a live environment's is: what
/// the test writes to the pipe's other end comes as written, and while it
/// holds that end open and writes nothing, a reader waits (in the idle
/// wait's POLL, in real time: `Net::poll`). Its output, errors and the
/// console are kept in `captured`; its clock reads 0, as `Captured`'s.
pub struct Piped {
    pub captured: Captured,
    stdin: io::PipeReader,
}

impl Piped {
    /// The host, and its stdin's other end.
    pub fn new() -> (Piped, io::PipeWriter) {
        let (stdin, writer) = io::pipe().unwrap();
        // SAFETY: no memory involved.
        assert_eq!(unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) }, 0);
        (Piped { captured: Captured::default(), stdin }, writer)
    }
}

impl HostIo for Piped {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.captured.output(channel, bytes)
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
        match self.stdin.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Input::NoneYet),
            read => read.map(Input::Read),
        }
    }
    fn stdin_fd(&self) -> Option<i32> {
        Some(self.stdin.as_raw_fd())
    }
    fn now(&mut self) -> io::Result<u64> {
        self.captured.now()
    }
}

impl From<Piped> for Captured {
    fn from(piped: Piped) -> Captured {
        piped.captured
    }
}

/// `PATH` as an image's config gives it by default, as an environment
/// variable.
pub static PATH: LazyLock<String> =
    LazyLock::new(|| picobox_abi::control::DEFAULT_PATH.to_str().unwrap().into());

/// A VM for `run` on `image`, as a test makes one: the kernel's console
/// on (tests read it).
pub fn boot(image: &Image, run: &BootConfig) -> Vm {
    picobox_runtime::boot(data(), image, run, true).unwrap()
}

/// A run of `cmd` as a test makes one: the earliest wall clock and the
/// usual RAM.
pub fn test_run(cmd: &[&str], env: &[&str], cwd: &str) -> BootConfig {
    let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    BootConfig {
        exec: Exec { cwd: cwd.into(), user: String::new(), argv: strings(cmd), env: strings(env) },
        boot_time_ns: EARLIEST,
        ram: picobox_runtime::RAM_SIZE,
        serve: false,
    }
}

/// `argv` as a command in an environment: the environment's directory and
/// user, no variables of its own.
pub fn exec(argv: &[&str]) -> Exec {
    Exec { argv: argv.iter().map(|a| a.to_string()).collect(), ..Exec::default() }
}

/// An EXEC of `argv` (`exec`) as a client sends it, no flags.
pub fn exec_message(argv: &[&str]) -> Vec<u8> {
    exec(argv).message(0)
}

/// Run `cmd` on `image` in the VM, recorded, and replay it; both must
/// match exactly. Two live runs needn't: the network brings in the host's
/// time and which socket is ready first.
pub fn vm(image: &Image, cmd: &[&str]) -> Outcome {
    vm_console(image, cmd, &[&PATH], "/", None).0
}

/// The same, with an environment, a directory, and stdin (or none), and
/// returning the kernel's messages too.
pub fn vm_console(
    image: &Image,
    cmd: &[&str],
    env: &[&str],
    cwd: &str,
    stdin: Option<&[u8]>,
) -> (Outcome, String) {
    let header = Header { image: String::new(), run: test_run(cmd, env, cwd) };
    vm_header(image, &header, stdin)
}

/// The same, of the run `header` (`pbox run`'s plan, say).
pub fn vm_header(image: &Image, header: &Header, stdin: Option<&[u8]>) -> (Outcome, String) {
    // Stdin all at once, or none.
    let input = stdin.map(|s| Some(s.to_vec())).into_iter().collect();
    let host = Captured { input, ..Captured::default() };
    let (first, journal) = record(image, header, host, true);
    let again = replay(image, &journal, true);
    let cmd = header.run.exec.argv.join(" ");
    assert_eq!(first, again, "{cmd}: a run in the VM and its replay differ");
    // Shown for failing tests, or all with `-- --nocapture`.
    let (out, log) = &first;
    print!("$ {cmd}\n{}{log}[{:?}]\n", out.output, out.exit);
    first
}

/// Run the Python program `script` on the python image (`python3 -c`), as
/// `vm` runs a command.
pub fn python(script: &str) -> Outcome {
    vm(image(&reference("python")), &["python3", "-c", script])
}

/// Run `cmd` on `image` once, with the host's trace (`picobox_runtime::run_with`'s): a line per
/// syscall after the kernel's console: the outcome, and the console; None
/// without a PMU (`has_pmu`).
pub fn vm_trace(image: &Image, cmd: &[&str]) -> Option<(Outcome, String)> {
    if !has_pmu() {
        return None;
    }
    let mut host = Live::new(Captured::default());
    let mut vm = boot(image, &test_run(cmd, &[], "/"));
    let mut trace = Vec::new();
    let trace_to = Some(&mut trace as &mut dyn io::Write);
    let exit = exited(picobox_runtime::run_with(&mut vm, &mut host, trace_to).unwrap().0);
    let (outcome, log) = outcome(&host.source, exit);
    Some((outcome, log + &String::from_utf8_lossy(&trace)))
}

/// Run `cmd` on `image` once, as `vm_trace` does: the outcome, and its
/// guest instructions (perf's `instructions:G`), the same every run; None
/// without a PMU.
pub fn vm_instructions(image: &Image, cmd: &[&str]) -> Option<(Outcome, u64)> {
    if !has_pmu() {
        return None;
    }
    let mut host = Live::new(Captured::default());
    let mut vm = boot(image, &test_run(cmd, &[&PATH], "/"));
    let counter = timed_counter().expect("perf's counter (./setup.sh allows it)");
    let exit = exited(picobox_runtime::run(&mut vm, &mut host).unwrap());
    let count = counts::read(&Some(counter)).instructions;
    let Count::Counted(instructions) = count else { panic!("the guest's instructions: {count:?}") };
    Some((outcome(&host.source, exit).0, instructions))
}

/// Run `run` on `image`, served by `host`, a live `Captured` or a journal
/// wrapping one, which `finish` unwraps: the outcome, and the kernel's console
/// (if `console`).
pub fn run_on<H: Responder>(
    image: &Image,
    run: &BootConfig,
    console: bool,
    mut host: H,
    finish: impl FnOnce(H, &Exit) -> io::Result<Captured>,
) -> (Outcome, String) {
    let mut vm = picobox_runtime::boot(data(), image, run, console).unwrap();
    let exit = exited(picobox_runtime::run(&mut vm, &mut host).unwrap());
    outcome(&finish(host, &exit).unwrap(), exit)
}

/// How a run that wasn't paused ended.
pub fn exited(ran: Ran) -> Exit {
    let Ran::Exited(exit) = ran else { panic!("the run paused") };
    exit
}

/// What a run `host` served printed and how it ended, and the kernel's console.
fn outcome(host: &Captured, exit: Exit) -> (Outcome, String) {
    let output = String::from_utf8_lossy(&host.output).into();
    (Outcome { output, exit }, String::from_utf8_lossy(&host.console).into_owned())
}

/// Run `header`'s run on `image`, served by `host` (a `Captured`, or a
/// `Piped`) and recorded: the outcome and the kernel's console, and the
/// journal.
pub fn record<H: HostIo + Into<Captured>>(
    image: &Image,
    header: &Header,
    host: H,
    console: bool,
) -> ((Outcome, String), Vec<u8>) {
    let mut journal = Vec::new();
    let mut live = Live::new(host);
    live.net.listen_at = Some(LISTEN_AT);
    let record = Recorder::new(live, &mut journal, header, None).unwrap();
    let finish = |record: Recorder<Live<H>, _>, _: &Exit| record.finish().map(|l| l.source.into());
    (run_on(image, &header.run, console, record, finish), journal)
}

/// Where the tests' VMs' servers are on the host (as an environment's are at
/// its own address).
pub const LISTEN_AT: std::net::Ipv4Addr = std::net::Ipv4Addr::new(127, 0, 9, 9);

/// A port on the host's `LISTEN_AT`, for a guest to listen on: held, by a
/// socket bound and never listening, until the process ends, so no other
/// case or process is given it and takes a `connect_to_guest` meant for
/// the guest. SO_REUSEADDR, as the VMM's listener has it, lets the guest
/// listen there all the same, and any other guest: so one below those a
/// guest picks itself (a bind to port 0, from 32768 up).
pub fn free_port() -> u16 {
    let (socket, port) = (20000..32768).find_map(|port| bound_to(LISTEN_AT, port)).unwrap();
    let on: libc::c_int = 1;
    let len = size_of_val(&on) as libc::socklen_t;
    // SAFETY: the kernel reads `on`.
    let set = unsafe {
        let (level, name) = (libc::SOL_SOCKET, libc::SO_REUSEADDR);
        libc::setsockopt(socket.as_raw_fd(), level, name, (&raw const on).cast(), len)
    };
    assert_eq!(set, 0, "{}", io::Error::last_os_error());
    std::mem::forget(socket);
    port
}

/// What `ready` gives once it gives something, looked at each 10 ms: None
/// after 30 s.
pub fn within_30_s<T>(mut ready: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if let Some(got) = ready() {
            return Some(got);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    None
}

/// `within_30_s`, the case failing with `what` it waited for.
pub fn wait_for<T>(what: &str, ready: impl FnMut() -> Option<T>) -> T {
    within_30_s(ready).unwrap_or_else(|| panic!("waited 30 s for {what}"))
}

/// Replay `journal` on `image`: the outcome, and the kernel's console. A
/// replay that errors keeps the journal (in `target`'s tmp/failed-journals)
/// to look at again.
pub fn replay(image: &Image, journal: &[u8], console: bool) -> (Outcome, String) {
    let (header, _) = journal::parse(journal).unwrap();
    let mut replay = Replay::new(Captured::default(), journal).unwrap();
    let mut vm = picobox_runtime::boot(data(), image, &header.run, console).unwrap();
    let ran = picobox_runtime::run(&mut vm, &mut replay);
    let ran =
        ran.unwrap_or_else(|e| panic!("{e}: the journal kept at {}", save_failed_journal(journal)));
    let exit = exited(ran);
    outcome(&replay.finish().unwrap(), exit)
}

/// `journal` written to `target`'s tmp/failed-journals: its path.
fn save_failed_journal(journal: &[u8]) -> String {
    let dir = target().join("tmp/failed-journals");
    fs::create_dir_all(&dir).unwrap();
    let name = format!("{}-{:?}.journal", std::process::id(), std::thread::current().id());
    let path = dir.join(name.replace(['(', ')'], ""));
    fs::write(&path, journal).unwrap();
    path.display().to_string()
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
/// cpu.rs). GenuineIntel, family 6, model 0x3f (Haswell), x86-64-v3,
/// ERMS, and XSAVEOPT, with OSXSAVE and the APIC bit as KVM sets them;
/// XCR0 x87, SSE, and AVX.
pub const PINNED_CPUID: &str = "\
    0x0.0: 13 756e6547 6c65746e 49656e69\n\
    0x1.0: 306f2 800 3ed83203 78bab7d\n\
    0x2.0: 21302c01 ec 0 0\n\
    0x4.0: 121 1c0003f 3f 0\n\
    0x4.1: 122 1c0003f 3f 0\n\
    0x4.2: 143 1c0003f 1ff 0\n\
    0x4.3: 163 5c0003f 3fff 0\n\
    0x7.0: 0 328 0 0\n\
    0xd.0: 7 340 340 0\n\
    0xd.1: 1 0 0 0\n\
    0xd.2: 100 240 0 0\n\
    0x80000000.0: 80000008 0 0 0\n\
    0x80000001.0: 0 0 21 2c100800\n\
    0x80000006.0: 0 0 1006040 0\n\
    0x80000008.0: 3027 0 0 0\n\
    xcr0: 0x7\n";

/// A test program of tests/syscalls/src/bin (files, threads, ...): its path.
/// Cargo builds them for the bare-metal target; build.rs links each under
/// its case's name.
pub fn guest(name: &str) -> PathBuf {
    PathBuf::from(env!("PICOBOX_GUEST")).join(name)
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

/// The build the tests are of; what the two builds write goes apart by it.
pub const BUILD: &str = if cfg!(debug_assertions) { "debug" } else { "release" };

fn images() -> PathBuf {
    let dir = target().join("images").join(BUILD);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A layer of `files` (each its path, and what it is), its blocks at
/// `target`'s images/<BUILD>/<name>.layer (opened as `pbox run` opens a layer)
/// and its changeset beside them, written `aside` and renamed over
/// the last, as another copy of the test binary may have it mapped.
pub fn layer_of(name: &str, files: &[(&str, Content)]) -> ImageFile {
    let path = images().join(format!("{name}.layer"));
    let aside = aside(&path);
    let write = |out: &mut fs::File| -> Result<Changeset, Box<dyn std::error::Error>> {
        let mut builder = LayerBuilder::new(out)?;
        for (at, content) in files {
            let node = match content {
                Content::File(data, mode) => Node::new(builder.file(*data)?, *mode),
                Content::Symlink(target) => Node::new(Kind::Symlink(target.to_string()), 0o777),
                Content::Dir(mode) => Node::dir(*mode),
                Content::Link(target) => builder.get(target).unwrap().clone(),
                Content::Whiteout => {
                    builder.whiteout(at);
                    continue;
                }
                Content::Opaque => {
                    builder.opaque(at);
                    continue;
                }
            };
            builder.insert(at, node);
        }
        Ok(builder.finish()?)
    };
    picobox_oci::convert(&aside, write).unwrap();
    let changeset = picobox_runtime::store::changeset;
    fs::rename(changeset(&aside), changeset(&path)).unwrap();
    fs::rename(&aside, &path).unwrap();
    ImageFile::open(path).unwrap()
}

/// A path beside `path` of this call's alone, of its extension: a test's
/// file is named by its test, not its contents, so it is made anew each
/// time and renamed over the last.
fn aside(path: &Path) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let extension = path.extension().unwrap().to_str().unwrap();
    path.with_extension(format!("{}-{n}.{extension}", std::process::id()))
}

/// An image of one layer of `files` (`layer_of`) under ours
/// (`picobox_oci::ours`: /dev, /proc, and /etc's two files), with its metadata.
pub fn image_of(name: &str, files: &[(&str, Content)]) -> Image {
    let path = picobox_oci::ours::ensure(data()).unwrap();
    let ours = ImageFile::open(path).unwrap();
    with_meta(name, vec![layer_of(name, files), ours])
}

/// The named test image with one more layer above init.
pub fn image_with(base: &str, name: &str, files: &[(&str, Content)]) -> Image {
    let (_, Image { mut layers, .. }) = picobox_oci::image(data(), &reference(base)).unwrap();
    layers.push(layer_of(name, files));
    with_meta(name, layers)
}

/// An image of `layers` (oldest first) with metadata at
/// `target`'s images/<BUILD>/<name>.meta, as the store makes an image's
/// (but `aside`).
pub fn with_meta(name: &str, layers: Vec<ImageFile>) -> Image {
    let path = images().join(format!("{name}.meta"));
    let aside = aside(&path);
    picobox_oci::write_meta(&aside, &layers).unwrap();
    fs::rename(&aside, &path).unwrap();
    Image { layers, meta: ImageFile::open(path).unwrap() }
}

/// Where `vm`'s writable guest memory (the kernel's part and RAM) is in
/// this process.
pub fn place(vm: &Vm) -> std::ops::Range<usize> {
    let memory = vm.memory.guest_bytes().as_ptr_range();
    memory.start as usize..memory.end as usize
}

/// Where each of `vm`'s mappings is in this process: the writable part,
/// the image.
fn places(vm: &Vm) -> [std::ops::Range<usize>; 2] {
    let image = vm.image_place();
    [place(vm), image.start as usize..image.end as usize]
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
    let places = places(vm);
    let parse = |hex| usize::from_str_radix(hex, 16).unwrap();
    let mut out = String::new();
    let mut inside = false;
    for line in smaps.lines() {
        let range = line.split_whitespace().next().and_then(|r| r.split_once('-'));
        // Only a mapping's first line has a '-' in its first word.
        if let Some((from, to)) = range {
            let (from, to) = (parse(from), parse(to));
            inside = places.iter().any(|p| from < p.end && to > p.start);
        }
        if inside {
            out += line;
            out.push('\n');
        }
    }
    out
}

/// Where the tests' servers on the host listen, and a guest
/// dials them: not the host's 127.0.0.1, which in the guest is the
/// guest's own loopback (docs/network.md). Docker's bridge, docker0,
/// where the host has it, as a container reaches its host; else the
/// host's address toward the internet (a UDP socket's connect picks it
/// and sends nothing). TEST-NET-1's 192.0.2.1 only names a route.
pub fn host_address() -> std::net::Ipv4Addr {
    if let Some(bridge) = docker_bridge() {
        return bridge;
    }
    let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    udp.connect("192.0.2.1:9").unwrap();
    let std::net::IpAddr::V4(ip) = udp.local_addr().unwrap().ip() else { unreachable!() };
    ip
}

/// docker0's address, if the host has one: Docker's default is
/// 172.17.0.1, but a host may move it (`bip`).
fn docker_bridge() -> Option<std::net::Ipv4Addr> {
    let out = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "docker0"])
        .output()
        .ok()?;
    let line = String::from_utf8(out.stdout).ok()?;
    let cidr = line.split_whitespace().skip_while(|w| *w != "inet").nth(1)?;
    cidr.split('/').next()?.parse().ok()
}

/// A port of the host's `host_address` that refuses connections while
/// the socket returned is held: bound, never listening. (One whose
/// listener was dropped is anyone's to take next.)
pub fn refusing_port() -> (std::os::fd::OwnedFd, u16) {
    bound_to(host_address(), 0).unwrap()
}

/// A socket bound to `ip`'s `port` (0: any) and never listening, and the
/// port; None if it is taken.
fn bound_to(ip: std::net::Ipv4Addr, port: u16) -> Option<(std::os::fd::OwnedFd, u16)> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut at: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    at.sin_family = libc::AF_INET as u16;
    at.sin_port = port.to_be();
    at.sin_addr.s_addr = u32::from(ip).to_be();
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    let addr = (&raw mut at).cast();
    if unsafe { libc::bind(socket.as_raw_fd(), addr, len) } != 0 {
        assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::AddrInUse);
        return None;
    }
    assert_eq!(unsafe { libc::getsockname(socket.as_raw_fd(), addr, &mut len) }, 0);
    Some((socket, u16::from_be(at.sin_port)))
}

/// `/proc/<pid>/stat`'s fields after the name's ")", the state (field 3)
/// first; None once the process is gone.
pub fn stat_fields(pid: impl std::fmt::Display) -> Option<Vec<String>> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    Some(fields.split_whitespace().map(String::from).collect())
}

/// The processes whose command lines hold `args` in a row, each a whole
/// argument (a server's `--name NAME`, which its forks keep).
pub fn pids_with(args: &[&str]) -> Vec<u32> {
    let proc = fs::read_dir("/proc").unwrap();
    let pids = proc.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok());
    let holds = |pid: &u32| {
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let argv: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        let is_args = |w: &[&[u8]]| w.iter().zip(args).all(|(a, b)| *a == b.as_bytes());
        argv.windows(args.len()).any(is_args)
    };
    pids.filter(holds).collect()
}

/// `pbox run -d <args>` ending with this process (`--end-with`), so a
/// killed test run leaves none. Some cases start the default forked server
/// instead, so it stays tested too.
pub fn detached(args: &[&str]) -> Command {
    let owner = std::process::id().to_string();
    let mut run = command(pbox());
    run.args(["run", "-d", "--end-with", &owner]).args(args);
    run
}

/// The name `cmd`, a `pbox run -d --end-with` this process, prints once its
/// environment is up. Its server is waited for by one thread for all
/// (`reap`), so a stopped one leaves no zombie; it ends with the thread
/// that started it (PR_SET_PDEATHSIG), which must outlive its use.
pub fn served(cmd: &mut Command) -> String {
    let mut child = cmd.stdout(process::Stdio::piped()).spawn().unwrap();
    let mut name = String::new();
    child.stdout.take().unwrap().read_to_string(&mut name).unwrap();
    SERVERS.lock().unwrap().push(child);
    REAPER.call_once(|| {
        std::thread::spawn(reap);
    });
    assert!(!name.is_empty(), "{cmd:?} failed");
    name.trim().to_owned()
}

/// The servers `served` started that haven't been waited for.
static SERVERS: Mutex<Vec<std::process::Child>> = Mutex::new(Vec::new());
static REAPER: std::sync::Once = std::sync::Once::new();

/// Waits for `SERVERS` as they end, looking once a second; one whose wait
/// fails is no longer ours to wait for. One thread for all, as a thread a
/// server would make every fork copy thousands of stacks. Not
/// waitpid(-1): it would take the children other threads wait for.
fn reap() {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let mut servers = SERVERS.lock().unwrap();
        servers.retain_mut(|server| matches!(server.try_wait(), Ok(None)));
    }
}

/// Whether the host has a PMU for the guest-instruction counter (perf's
/// `instructions:G`) that the counted runs and the trace open; saying so
/// when not. Only ENOENT is no PMU (no hardware event, as in a hosted CI
/// VM); any other error is a host not set up, which fails.
pub fn has_pmu() -> bool {
    static OPENS: OnceLock<bool> = OnceLock::new();
    let opens = *OPENS.get_or_init(|| match timed_counter() {
        Ok(_) => true,
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => false,
        Err(error) => panic!("perf's counter (./setup.sh allows it): {error}"),
    });
    if !opens {
        eprintln!("skipped: no PMU on this host");
    }
    opens
}

/// Whether the host lets this process open ping sockets: its effective gid or a
/// supplementary group within `ping_group_range` (setup.sh admits its user's).
pub fn can_ping() -> bool {
    let range = std::fs::read_to_string("/proc/sys/net/ipv4/ping_group_range").unwrap();
    let range: Vec<u32> = range.split_whitespace().map(|gid| gid.parse().unwrap()).collect();
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let gids = |field: &str| -> Vec<u32> {
        let line = status.lines().find(|line| line.starts_with(field)).unwrap();
        line[field.len()..].split_whitespace().map(|gid| gid.parse().unwrap()).collect()
    };
    let effective = gids("Gid:")[1];
    let mut groups = gids("Groups:");
    groups.push(effective);
    groups.iter().any(|gid| (range[0]..=range[1]).contains(gid))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No test reaches the user's data directory: only `data` asks for it
    /// (for the tests' store beside it), and a program the tests run is
    /// one of these, which never open a data directory, or goes through
    /// `command`.
    #[test]
    fn the_tests_never_reach_the_users_data_directory() {
        let plain = ["\"sh\"", "\"sleep\"", "\"pkill\"", "\"ip\""];
        let plain = [&plain[..], &["\"cat\"", "\"chmod\"", "\"curl\"", "\"git\""]].concat();
        // A native test program, `command`'s own, and observe.rs's copy of
        // pbox, its environment cleared and XDG_DATA_HOME set by hand.
        let plain = [&plain[..], &["program", "&copy"]].concat();
        // Split, so these lines aren't what they look for.
        let (ask, new) = (concat!("store::", "data_dir()"), concat!("Command::", "new("));
        let mut dirs = vec![root().join("tests")];
        let mut asked = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = fs::read_to_string(&path).unwrap();
                    for (n, line) in text.lines().enumerate() {
                        let at = format!("{}:{}", path.display(), n + 1);
                        if line.contains(ask) {
                            asked.push(at.clone());
                        }
                        for (i, _) in line.match_indices(new) {
                            let rest = &line[i + new.len()..];
                            let program = rest.split(')').next().unwrap();
                            assert!(plain.contains(&program), "{at}: run with `command`");
                        }
                    }
                }
            }
        }
        assert_eq!(asked.len(), 1, "only `data` asks for the data directory: {asked:?}");
    }

    /// `pbox --version`'s "-dirty" covers every crate of the system: the
    /// pathspecs picobox-runtime's build.rs asks git about (`sources`) take
    /// in the manifest of each crate at the top (the tests' are under
    /// tests/), each tracked.
    #[test]
    fn the_commit_covers_every_crate() {
        let build = fs::read_to_string(root().join("picobox-runtime/build.rs")).unwrap();
        // The list, however rustfmt wraps it: from its name to its end.
        let list = build.split("let sources").nth(1).unwrap().split("];").next().unwrap();
        let sources: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
        let mut git = std::process::Command::new("git");
        let listed = git.current_dir(root()).args(["ls-files", "--"]).args(&sources).output();
        let listed = listed.unwrap();
        assert!(listed.status.success());
        let listed = String::from_utf8(listed.stdout).unwrap();
        for dir in fs::read_dir(root()).unwrap() {
            let name = dir.unwrap().file_name().into_string().unwrap();
            if root().join(&name).join("Cargo.toml").is_file() {
                let manifest = format!("{name}/Cargo.toml");
                assert!(listed.lines().any(|f| f == manifest), "build.rs's sources miss {name}/");
            }
        }
    }
}
