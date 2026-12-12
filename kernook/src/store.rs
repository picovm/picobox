//! The data directory (`data_dir`): images pulled from their registries,
//! each file as the registry serves it and named by its digest, and our
//! layers converted from them (each layer once, whatever images share it),
//! with each image's tree, which merges its layers' changesets, made from
//! them alone (no blob read). A layer's blob is kept once it is converted
//! (2026-11-13), so a `CHANGESET` bump
//! converts again from it (until `nook gc --blobs`); a layer whose blob
//! an earlier store removed is pulled (or loaded) again. A `TREE` bump
//! needs no blob.
//!
//! ```text
//! oci/
//!   names                  a line per reference: it in full (docker.io/
//!                          library/busybox:musl), a space, and its
//!                          manifest's digest (hex)
//!   blobs/sha256/<hex>     manifests, configs, and layers, by their
//!                          digest
//! layers/<c>/<hex>         the blocks of the layer blob <hex>, as
//!                          conversion version <c> (`CHANGESET`) writes them
//! layers/<c>/<hex>.json    its changeset, written first, so blocks here
//!                          are a layer converted
//! tree/<c>.<t>/<hex>       the tree of the image of manifest <hex>: its
//!                          layers merged (`kernook_image::write_tree`),
//!                          as tree version <t> (`TREE`) writes it
//! tree/<c>.<t>/ours        our layer over every image (`import::ours`),
//!   and ours.json          kept under `TREE`, so a change to it makes
//!                          trees again, converting no layer
//! ```
//!
//! Every `nook` shares the store, so each file is written aside and renamed
//! into place: no reader, or pull at once, sees one partly written; and
//! the names, which every pull changes, are changed under a lock
//! (names.lock), held only for that and for `gc`. A version
//! is a directory, so `gc` removes an older one's files at once.

use crate::{Layer, RAM_SIZE, Run, import};
use kernook_image::Changeset;
use ring::digest::{Context, SHA256};
use serde_json::Value;
use std::collections::HashSet;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use ureq::Agent;
use ureq::Body;
use ureq::http::Response;

/// Where images live: one place whatever directory `nook` runs in, as docker's.
pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/share/kernook")
}

/// What Docker sets when an image doesn't.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Fetch `reference` (e.g. `busybox:musl`, or pinned: `busybox@sha256:...`)
/// for linux/amd64, and return its manifest digest.
pub fn pull(data: &Path, reference: &str) -> Result<String, Box<dyn Error>> {
    let reference = Reference::parse(reference)?;
    eprintln!("nook: pulling {}", reference.qualified());
    fs::create_dir_all(data.join("oci/blobs/sha256"))?;
    loop {
        let hex = fetch(data, &reference)?;
        // A gc at once may have taken a layer the fetch
        // found here: then it fetches again.
        let _lock = lock_names(data)?;
        if complete(data, &hex)? {
            edit_names(data, |manifests| name(manifests, &reference.qualified(), &hex))?;
            return Ok(hex);
        }
    }
}

/// Name manifest `hex` `name`, in place of what had that name.
fn name(names: &mut Vec<(String, String)>, name: &str, hex: &str) {
    names.retain(|(n, _)| n != name);
    names.push((name.into(), hex.into()));
}

/// The names' lock, held until dropped: for each change to them, and for
/// `gc`.
fn lock_names(data: &Path) -> io::Result<File> {
    let lock = File::create(data.join("oci/names.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// The names, each a reference and its manifest's hex (none before the
/// first pull).
fn names(data: &Path) -> io::Result<Vec<(String, String)>> {
    let text = if_there(fs::read_to_string(data.join("oci/names")))?.unwrap_or_default();
    let split = |line: &str| line.split_once(' ').map(|(n, h)| (n.into(), h.into())).unwrap();
    Ok(text.lines().map(split).collect())
}

/// Change the names with `edit` (their lock held).
fn edit_names(
    data: &Path,
    edit: impl FnOnce(&mut Vec<(String, String)>),
) -> Result<(), Box<dyn Error>> {
    let mut names = names(data)?;
    edit(&mut names);
    write_names(data, &names)
}

/// Write `names` in place of the names (their lock held).
fn write_names(data: &Path, names: &[(String, String)]) -> Result<(), Box<dyn Error>> {
    let text: String = names.iter().map(|(name, hex)| format!("{name} {hex}\n")).collect();
    write_aside(&data.join("oci/names"), |f| Ok(f.write_all(text.as_bytes())?))
}

/// `nook load`: the image `docker save --platform linux/amd64` writes to
/// `save` (an OCI layout as a tar, its one manifest the image's), its
/// blobs that aren't here written into the store's as they come, each
/// checked against its digest (a stream cut short ends in a short entry,
/// not an error), and its manifest named `reference`, as a pull names it
/// (a reference with a digest must be the manifest's), once all it names
/// is here (a `gc` at once may have taken a blob before it was named: then
/// it fails, to be loaded again).
pub fn load(data: &Path, save: impl Read, reference: &str) -> Result<(), Box<dyn Error>> {
    let parsed = Reference::parse(reference)?;
    let reference = parsed.qualified();
    fs::create_dir_all(data.join("oci/blobs/sha256"))?;
    let mut index = None;
    for entry in tar::Archive::new(save).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_str().ok_or("non-UTF-8 path")?.to_owned();
        if path == "index.json" {
            index = Some(serde_json::from_reader::<_, Value>(&mut entry)?);
        } else if let Some(name) = path.strip_prefix("blobs/sha256/")
            && entry.header().entry_type().is_file()
        {
            let digest = format!("sha256:{name}");
            let hex = sha256_hex(&digest)?;
            if !here(data, hex) {
                write_blob(data, hex, &mut entry, "docker save wrote")?;
            }
        }
    }
    let index = index.ok_or("no index.json: not what docker save writes")?;
    let digest = index["manifests"][0]["digest"].as_str().ok_or("a manifest without a digest")?;
    let hex = sha256_hex(digest)?;
    if let Version::Digest(pinned) = &parsed.version
        && pinned != hex
    {
        return Err(format!("{reference}: what was loaded is {digest}").into());
    }
    let _lock = lock_names(data)?;
    if !complete(data, hex)? {
        return Err(format!("{reference}: a blob it names is gone: load it again").into());
    }
    edit_names(data, |manifests| name(manifests, &reference, hex))
}

/// The blobs (hex) manifest `hex` names, its config and layers; None if
/// the manifest isn't here.
fn named(data: &Path, hex: &str) -> Result<Option<Vec<String>>, Box<dyn Error>> {
    let Some(bytes) = if_there(fs::read(blob(data, hex)))? else { return Ok(None) };
    let manifest: Value = serde_json::from_slice(&bytes)?;
    Ok(Some(hexes(&manifest)?.into_iter().map(str::to_owned).collect()))
}

/// The blobs (hex) `manifest` names, its layers and config.
fn hexes(manifest: &Value) -> Result<Vec<&str>, Box<dyn Error>> {
    let layers = manifest["layers"].as_array().ok_or("manifest without layers")?;
    layers.iter().chain([&manifest["config"]]).map(|d| sha256_hex(digest(d)?)).collect()
}

/// A descriptor's digest, checked: a manifest is the registry's, or a
/// loaded one's (`load`), as docker wrote it.
fn digest(descriptor: &Value) -> Result<&str, Box<dyn Error>> {
    Ok(descriptor["digest"].as_str().ok_or("manifest without a config or a layer's digest")?)
}

/// Whether manifest `hex` and all it names are here.
fn complete(data: &Path, hex: &str) -> Result<bool, Box<dyn Error>> {
    let named = named(data, hex)?;
    Ok(named.is_some_and(|hexes| hexes.iter().all(|h| here(data, h))))
}

/// Whether blob `hex` is here: as pulled, or, a layer, as we converted it.
fn here(data: &Path, hex: &str) -> bool {
    blob(data, hex).exists() || converted(data, hex).exists()
}

/// An image, named as docker names it: its registry if the name's first
/// part looks like a host (a `.` or `:` in it, or `localhost`), else Docker
/// Hub, with `library/` before a bare name there; and a tag (`latest` if
/// none) or a digest.
struct Reference {
    registry: String,
    repository: String,
    version: Version,
}

/// Which of a repository's images a reference names: a tag, or a
/// manifest's digest (`sha256:<hex>`: its hex here).
enum Version {
    Tag(String),
    Digest(String),
}

impl Version {
    /// As a registry's URLs and the names spell it: the tag, or
    /// `sha256:<hex>`.
    fn spelled(&self) -> String {
        match self {
            Version::Tag(tag) => tag.clone(),
            Version::Digest(hex) => format!("sha256:{hex}"),
        }
    }
}

impl Reference {
    fn parse(reference: &str) -> Result<Reference, Box<dyn Error>> {
        // A tag follows the last `:` after the last `/` (`localhost:5000/x`'s is a port).
        let tagged = reference.rsplit_once(':').filter(|(_, tag)| !tag.contains('/'));
        let (name, version) = match reference.split_once('@') {
            Some(pinned) => pinned,
            None => tagged.unwrap_or((reference, "latest")),
        };
        let (registry, name) = match name.split_once('/') {
            Some((host, rest)) if host.contains(['.', ':']) || host == "localhost" => (host, rest),
            _ => (DOCKER_HUB, name),
        };
        let repository = match registry {
            DOCKER_HUB if !name.contains('/') => format!("library/{name}"),
            _ => name.to_owned(),
        };
        // It goes into registry URLs and the names: plain names only.
        let plain = |s: &str| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        };
        let version = if version.starts_with("sha256:") {
            sha256_hex(version).ok().map(|hex| Version::Digest(hex.into()))
        } else {
            plain(version).then(|| Version::Tag(version.into()))
        };
        let names_ok = registry.split(':').all(plain) && repository.split('/').all(plain);
        let Some(version) = version.filter(|_| names_ok) else {
            return Err(format!("bad image reference {reference}").into());
        };
        Ok(Reference { registry: registry.into(), repository, version })
    }

    /// The reference in full: `docker.io/library/busybox:musl`.
    fn qualified(&self) -> String {
        let at = match self.version {
            Version::Tag(_) => ':',
            Version::Digest(_) => '@',
        };
        format!("{}/{}{at}{}", self.registry, self.repository, self.version.spelled())
    }
}

const DOCKER_HUB: &str = "docker.io";
const GITHUB: &str = "ghcr.io";

/// A registry's API for one repository: Docker Hub's with a pull token (for
/// the login `docker_hub_login` finds, if any, else anonymous), GitHub's
/// (AppWorld's image) with an anonymous one, another's (Microsoft's, which
/// has Playwright's images) as it lets anyone pull.
struct Registry {
    agent: Agent,
    base: String,
    token: Option<String>,
}

impl Registry {
    fn new(reference: &Reference) -> Result<Registry, Box<dyn Error>> {
        let agent = Agent::new_with_defaults();
        let (repository, registry) = (&reference.repository, &reference.registry);
        let base = format!("https://{registry}/v2/{repository}");
        let scope = format!("repository:{repository}:pull");
        if registry == GITHUB {
            let mut response = agent.get("https://ghcr.io/token").query("scope", &scope).call()?;
            let answer: Value = serde_json::from_slice(&response.body_mut().read_to_vec()?)?;
            let token = answer["token"].as_str().ok_or("GitHub gave no token")?.to_owned();
            return Ok(Registry { agent, base, token: Some(token) });
        }
        if registry != DOCKER_HUB {
            return Ok(Registry { agent, base, token: None });
        }
        let mut request = (agent.get("https://auth.docker.io/token"))
            .query("service", "registry.docker.io")
            .query("scope", &scope);
        // A login lifts the limit on anonymous pulls (429s in SWE-bench runs).
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        if let Some(login) = docker_hub_login(&home.join(".docker/config.json")) {
            request = request.header("Authorization", format!("Basic {login}"));
        }
        let mut response = request.call()?;
        let answer: Value = serde_json::from_slice(&response.body_mut().read_to_vec()?)?;
        let token = answer["token"].as_str().ok_or("Docker Hub gave no token")?.to_owned();
        let base = format!("https://registry-1.docker.io/v2/{repository}");
        Ok(Registry { agent, base, token: Some(token) })
    }

    /// GET `path` (`manifests/<version>`, `blobs/<digest>`) as `accept`.
    fn get(&self, path: &str, accept: &str) -> Result<Response<Body>, Box<dyn Error>> {
        let url = format!("{}/{path}", self.base);
        let mut request = self.agent.get(&url).header("Accept", accept);
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        Ok(request.call().map_err(|e| format!("{url}: {e}"))?)
    }
}

/// The Docker Hub login `docker login` saved in `config`
/// (`~/.docker/config.json`): base64 `user:token`, as basic auth sends it.
/// None if there is none, or only a credential helper has it.
fn docker_hub_login(config: &Path) -> Option<String> {
    let config: Value = serde_json::from_slice(&fs::read(config).ok()?).ok()?;
    let auth = config["auths"]["https://index.docker.io/v1/"]["auth"].as_str()?;
    Some(auth.to_owned())
}

/// The manifest of `reference` for linux/amd64 and what it names (its
/// config and layers, those missing fetched at once) into oci/blobs/, as the
/// registry serves them, so that a manifest's digest is the registry's,
/// each digest checked. Returns the manifest's digest (hex).
fn fetch(data: &Path, reference: &Reference) -> Result<String, Box<dyn Error>> {
    const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
        application/vnd.docker.distribution.manifest.list.v2+json, \
        application/vnd.oci.image.manifest.v1+json, \
        application/vnd.docker.distribution.manifest.v2+json";
    // A manifest pinned by its digest and here already, with all it names,
    // needs no registry (Docker Hub limits pulls: the benchmarks pin each image
    // it pulled).
    if let Version::Digest(hex) = &reference.version
        && complete(data, hex)?
    {
        return Ok(hex.to_owned());
    }
    let registry = Registry::new(reference)?;
    let get = |version: &str| -> Result<(Vec<u8>, String, Value), Box<dyn Error>> {
        let mut response = registry.get(&format!("manifests/{version}"), ACCEPT)?;
        let bytes = response.body_mut().read_to_vec()?;
        let hex = sha256(&bytes);
        if version.starts_with("sha256:") && hex != sha256_hex(version)? {
            return Err(format!("{version}: the registry served other bytes").into());
        }
        let manifest = serde_json::from_slice(&bytes)?;
        Ok((bytes, hex, manifest))
    };
    let (mut bytes, mut hex, mut manifest) = get(&reference.version.spelled())?;
    // An index of platforms, one of which is ours.
    if let Some(platforms) = manifest["manifests"].as_array() {
        let amd64 = platforms
            .iter()
            .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == "amd64");
        let digest = amd64.and_then(|m| m["digest"].as_str()).ok_or("no linux/amd64 image")?;
        (bytes, hex, manifest) = get(digest)?;
    }
    let missing = hexes(&manifest)?.into_iter().filter(|hex| !here(data, hex));
    thread::scope(|s| {
        let fetches: Vec<_> = missing
            .map(|hex| {
                let registry = &registry;
                s.spawn(move || fetch_blob(registry, data, hex).map_err(|e| e.to_string()))
            })
            .collect();
        fetches.into_iter().try_for_each(|f| f.join().unwrap())
    })?;
    // The manifest last: one in blobs/ has all it names.
    write_aside(&blob(data, &hex), |f| Ok(f.write_all(&bytes)?))?;
    Ok(hex)
}

/// The blob of sha256 `wanted` (hex) into the store, if it is what its
/// digest says.
fn fetch_blob(registry: &Registry, data: &Path, wanted: &str) -> Result<(), Box<dyn Error>> {
    let body = registry.get(&format!("blobs/sha256:{wanted}"), "*/*")?.into_body().into_reader();
    write_blob(data, wanted, body, "the registry served")
}

/// The blob of sha256 `wanted` (hex) into the store from `body`, if it is
/// what its digest says (else an error: `from` other bytes).
fn write_blob(
    data: &Path,
    wanted: &str,
    mut body: impl Read,
    from: &str,
) -> Result<(), Box<dyn Error>> {
    write_aside(&blob(data, wanted), |f| {
        let mut hash = Context::new(&SHA256);
        let mut buf = vec![0; 1 << 16];
        loop {
            let n = body.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            f.write_all(&buf[..n])?;
        }
        if hex(hash.finish()) != wanted {
            return Err(format!("sha256:{wanted}: {from} other bytes").into());
        }
        Ok(())
    })
}

/// The hex of the sha256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&SHA256, bytes))
}

fn hex(digest: ring::digest::Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The hex of a sha256 digest (`sha256:<hex>`), which names its blob.
fn sha256_hex(digest: &str) -> Result<&str, Box<dyn Error>> {
    let hex = digest.strip_prefix("sha256:").filter(|h| {
        h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    hex.ok_or_else(|| format!("not a sha256 digest: {digest}").into())
}

/// `reference` in full (`docker.io/library/busybox:musl`), as the names have it.
pub fn qualified(reference: &str) -> Result<String, Box<dyn Error>> {
    Ok(Reference::parse(reference)?.qualified())
}

/// Where the blob of sha256 digest `hex` is kept.
pub fn blob(data: &Path, hex: &str) -> PathBuf {
    data.join("oci/blobs/sha256").join(hex)
}

/// Write `path` with `write`, into a file of this writer's alone beside it
/// and then renamed into place.
pub(crate) fn write_aside(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut tmp = OsString::from(path);
    tmp.push(format!(".tmp{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    // A write that fails part way (a layer that can't be converted)
    // leaves no file beside its place.
    if let Err(e) = write(&mut File::create(&tmp)?) {
        fs::remove_file(&tmp)?;
        return Err(e);
    }
    Ok(fs::rename(&tmp, path)?)
}

/// The manifest digest of `reference`, if pulled: its line found in the
/// names' text, not `names`' pairs made of every line (85 us of a start
/// with 356 names, the measurements).
pub fn resolve(data: &Path, reference: &str) -> Result<Option<String>, Box<dyn Error>> {
    let name = Reference::parse(reference)?.qualified();
    let text = if_there(fs::read_to_string(data.join("oci/names")))?.unwrap_or_default();
    let hex = text.lines().find_map(|line| line.strip_prefix(name.as_str())?.strip_prefix(' '));
    Ok(hex.map(str::to_owned))
}

/// How an image says to start it (the OCI image config).
pub struct Config {
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    /// When the image was made (ns since 1970), but no earlier than
    /// `EARLIEST` (reproducible builds say 1970): the wall clock at boot, so
    /// that no file in the image is from the future.
    pub created: u64,
}

/// 2026-01-01, in ns since 1970.
pub const EARLIEST: u64 = 1_767_225_600_000_000_000;

impl Config {
    /// The command to run, as `docker run [--entrypoint E] IMAGE [ARGS]`
    /// decides it: the entrypoint, then the arguments or else the image's
    /// command (which an `--entrypoint` drops).
    pub fn argv(&self, args: &[&str], entrypoint: Option<&str>) -> Vec<String> {
        let mut argv = match entrypoint {
            Some(e) => vec![e.to_owned()],
            None => self.entrypoint.clone(),
        };
        if !args.is_empty() {
            argv.extend(args.iter().map(|a| a.to_string()));
        } else if entrypoint.is_none() {
            argv.extend(self.cmd.iter().cloned());
        }
        argv
    }

    /// `cmd` (`argv`'s) as `docker run` runs it on this image: in its
    /// environment and directory, the wall clock at boot when it was made,
    /// with the usual RAM.
    pub fn run(self, cmd: Vec<String>) -> Run {
        let Config { env, cwd, created, .. } = self;
        Run { cmd, env, cwd, boot_time_ns: created, seed: 0, ram: RAM_SIZE, serve: false }
    }
}

/// The config of manifest `hex`. Docker's defaults fill in what it leaves
/// out: PATH, HOME, HOSTNAME (the name `uname` and /etc/hosts give), and `/`.
pub fn config(data: &Path, hex: &str) -> Result<Config, Box<dyn Error>> {
    let json = |hex: &str| -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_slice(&fs::read(blob(data, hex))?)?)
    };
    let manifest = json(hex)?;
    let blob = json(sha256_hex(digest(&manifest["config"])?)?)?;
    let config = &blob["config"];
    let strings = |v: &Value| -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(|s| Some(s.as_str()?.to_owned())).collect()
    };
    let mut env = strings(&config["Env"]);
    for (name, default) in [("PATH", DEFAULT_PATH), ("HOME", "/root"), ("HOSTNAME", "kernook")] {
        if !env.iter().any(|e| e.starts_with(&format!("{name}="))) {
            env.push(format!("{name}={default}"));
        }
    }
    let cwd = config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/");
    // None if missing, not RFC 3339, or past 2554.
    let created = blob["created"].as_str().and_then(unix_ns);
    Ok(Config {
        entrypoint: strings(&config["Entrypoint"]),
        cmd: strings(&config["Cmd"]),
        env,
        cwd: cwd.into(),
        created: created.unwrap_or(0).max(EARLIEST),
    })
}

/// An RFC 3339 time in UTC (`2026-08-15T06:00:59.266462882Z`, as image
/// configs have), in ns since 1970; None past what a u64 holds (2554).
fn unix_ns(time: &str) -> Option<u64> {
    let (date, clock) = time.strip_suffix('Z')?.split_once('T')?;
    // Each part an i32, so the i64 sums below can't overflow.
    let num = |s: &str| s.parse::<i32>().ok().map(i64::from);
    let mut d = date.split('-').map(num);
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (hms, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut t = hms.split(':').map(num);
    let (h, min, s) = (t.next()??, t.next()??, t.next()??);
    // Days since 1970 of a civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let secs = days * 86_400 + h * 3600 + min * 60 + s;
    let padded = format!("{frac:0<9}");
    let ns = padded.get(..9)?.parse::<u64>().ok()?;
    let whole = u64::try_from(secs).ok()?.checked_mul(1_000_000_000)?;
    whole.checked_add(ns)
}

/// The manifest digest of `reference` and our files of it, mapped
/// (`layers`): pulled and converted on first use.
pub fn image(data: &Path, reference: &str) -> Result<(String, Vec<Layer>), Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    let layers = layers(data, &hex)?;
    Ok((hex, layers))
}

/// What conversion writes, a layer's blocks and its changeset: bump it
/// when that changes, since layers are kept under it; it converts every
/// layer again, from its blob.
const CHANGESET: u32 = 15;

/// What `write_tree` writes: bump it when that changes (the kernel's
/// format), since trees are kept under it (and `CHANGESET`, as they are
/// made of the changesets); it converts no layer.
const TREE: u32 = 31;

/// The blocks of the layer blob `hex`.
pub fn converted(data: &Path, hex: &str) -> PathBuf {
    data.join(format!("layers/{CHANGESET}/{hex}"))
}

/// Where the changeset of the layer whose blocks are at `blocks` is kept.
pub fn changeset(blocks: &Path) -> PathBuf {
    blocks.with_extension("json")
}

/// The tree of the image of manifest `hex` (or `ours`, our layer's blocks).
pub fn tree_path(data: &Path, hex: &str) -> PathBuf {
    data.join(format!("tree/{CHANGESET}.{TREE}/{hex}"))
}

/// Our files of the image of manifest `hex`, mapped, as a VM boots from
/// them: its layers' blocks, oldest first, then ours (`import::ours`), then
/// its tree (last, as the VMM lays them out in the guest); each made unless
/// already there, the layers to convert at once.
pub fn layers(data: &Path, hex: &str) -> Result<Vec<Layer>, Box<dyn Error>> {
    let manifest: Value = serde_json::from_slice(&fs::read(blob(data, hex))?)?;
    // First: it makes the versions' directories.
    let ours = ours(data)?;
    let descriptors = manifest["layers"].as_array().ok_or("manifest without layers")?;
    // An error as a String: a Box<dyn Error> can't cross threads.
    let open = |descriptor: &Value| layer(data, descriptor).map_err(|e| e.to_string());
    let there = |descriptor: &Value| {
        let hex = digest(descriptor).and_then(sha256_hex);
        hex.is_ok_and(|hex| converted(data, hex).exists())
    };
    // The converted first, here (every run but an image's first: a thread's
    // start and join were 0.12 ms of a start); then the rest, a thread each.
    let mut opened: Vec<_> = descriptors.iter().map(|d| there(d).then(|| open(d))).collect();
    if opened.iter().any(Option::is_none) {
        thread::scope(|s| {
            let unopened = opened.iter_mut().zip(descriptors).filter(|(slot, _)| slot.is_none());
            let mut threads = Vec::new();
            for (slot, descriptor) in unopened {
                threads.push((slot, s.spawn(move || open(descriptor))));
            }
            for (slot, thread) in threads {
                *slot = Some(thread.join().unwrap());
            }
        });
    }
    let mut files = opened.into_iter().map(Option::unwrap).collect::<Result<Vec<_>, _>>()?;
    files.push(ours);
    let tree = tree_path(data, hex);
    if !tree.exists() {
        write_tree(&tree, &files)?;
    }
    files.push(Layer::open(&tree)?);
    Ok(files)
}

/// Write to `path` the tree of `layers` (their blocks, oldest first), from
/// their changesets.
pub fn write_tree(path: &Path, layers: &[Layer]) -> Result<(), Box<dyn Error>> {
    let read = |blocks: &Layer| -> Result<Changeset, Box<dyn Error>> {
        Ok(serde_json::from_slice(&fs::read(changeset(&blocks.path))?)?)
    };
    let changesets = layers.iter().map(read).collect::<Result<Vec<_>, _>>()?;
    let lens = layers.iter().map(|blocks| blocks.len() as u64);
    let layers: Vec<_> = lens.zip(&changesets).collect();
    write_aside(path, |f| Ok(kernook_image::write_tree(&layers, BufWriter::new(f))?))
}

/// Write the layer `write` writes, its blocks to `blocks` and its
/// changeset beside them, the changeset first: blocks there are a layer
/// converted.
fn convert(
    blocks: &Path,
    write: impl FnOnce(&mut File) -> Result<Changeset, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    write_aside(blocks, |f| {
        let json = serde_json::to_vec(&write(f)?)?;
        write_aside(&changeset(blocks), |f| Ok(f.write_all(&json)?))
    })
}

/// Our layer of the layer `descriptor` names, mapped, converted unless
/// already there: under a lock on its blob, so that runs at once (two
/// trials of a new image) convert it once.
fn layer(data: &Path, descriptor: &Value) -> Result<Layer, Box<dyn Error>> {
    let hex = sha256_hex(digest(descriptor)?)?;
    let path = converted(data, hex);
    if !path.exists() {
        let gone = || format!("layer {hex} gone: pull the image again (or load its build)");
        let lock = if_there(File::open(blob(data, hex)))?.ok_or_else(gone)?;
        lock.lock()?;
        // Converted by another while this one waited; or not, and its blob
        // swept by a gc meanwhile (`sweep` holds the lock until it is gone).
        if !path.exists() {
            if !blob(data, hex).exists() {
                return Err(gone().into());
            }
            eprintln!("nook: converting a layer to our format (once per layer)");
            let media_type = descriptor["mediaType"].as_str().unwrap_or("");
            convert(&path, |f| import::layer(&blob(data, hex), media_type, f))?;
        }
    }
    Ok(Layer::open(&path)?)
}

/// Our layer over every image (`import::ours`), mapped, written unless
/// already there: kept under `TREE`, so a change to it makes trees again,
/// and no image's layer is converted again for it.
pub fn ours(data: &Path) -> Result<Layer, Box<dyn Error>> {
    let path = tree_path(data, "ours");
    fs::create_dir_all(converted(data, ""))?;
    fs::create_dir_all(tree_path(data, ""))?;
    if !path.exists() {
        convert(&path, |f| Ok(import::ours(f)?))?;
    }
    Ok(Layer::open(&path)?)
}

/// `nook gc`, the one way anything in the store is deleted: first the
/// names `images` go (none goes, nor anything else, if one isn't there);
/// then what the names left reach at the current versions stays (their
/// manifests, configs, and layers as pulled, our layers of them, their
/// trees, and our layer), but with `blobs` a layer's blob once it is
/// converted (its changeset holds all a tree needs); all else in
/// the current versions' oci/, layers/, and tree/ goes: what no name
/// reaches (an image forgotten, a pull killed part way), and the files a
/// killed write left (`write_aside`'s, of a process gone). Older versions'
/// directories, and meta/ (a store's from before a later change), go whole, but only
/// with no `images`: they are every image's, not those names'. Under the
/// names' lock, so nothing gc takes is named meanwhile (a pull at once
/// fetches again: `pull`); a
/// blob a conversion holds the lock of (`layer`) stays. Returns each path
/// that goes and its size on disk, removed (and the names forgotten)
/// unless `dry_run`.
pub fn gc(
    data: &Path,
    images: &[&str],
    dry_run: bool,
    blobs: bool,
) -> Result<Vec<(PathBuf, u64)>, Box<dyn Error>> {
    let _lock = lock_names(data)?;
    let mut names = names(data)?;
    for image in images {
        let image = qualified(image)?;
        let before = names.len();
        names.retain(|(name, _)| *name != image);
        if names.len() == before {
            return Err(format!("no image {image}").into());
        }
    }
    let dirs = [data.join("oci/blobs"), blob(data, ""), converted(data, ""), tree_path(data, "")];
    let ours = tree_path(data, "ours");
    let mut keep: HashSet<PathBuf> =
        [data.join("oci/names"), data.join("oci/names.lock"), changeset(&ours), ours].into();
    for (_, hex) in &names {
        keep.extend([blob(data, hex), tree_path(data, hex)]);
        for named in named(data, hex)?.unwrap_or_default() {
            let blocks = converted(data, &named);
            // A config has no blocks: its blob always stays.
            if !(blobs && blocks.exists()) {
                keep.insert(blob(data, &named));
            }
            keep.extend([changeset(&blocks), blocks]);
        }
    }
    let (mut gone, mut locks) = (Vec::new(), Vec::new());
    let roots = if images.is_empty() {
        ["oci", "layers", "tree", "meta"].map(|dir| data.join(dir)).to_vec()
    } else {
        vec![data.join("oci"), converted(data, ""), tree_path(data, "")]
    };
    for root in roots {
        if let Some(entries) = if_there(fs::read_dir(root))? {
            sweep(entries, &dirs, &keep, &mut gone, &mut locks)?;
        }
    }
    // Environments' and snapshots' control sockets no server listens on,
    // and records whose servers have gone (`env::listed`): one killed, as
    // `--end-with`'s are, can't remove its own.
    if images.is_empty()
        && let Some(entries) = if_there(fs::read_dir(data.join("run")))?
    {
        for entry in entries {
            let path = entry?.path();
            let kind = path.extension().and_then(|kind| kind.to_str());
            let stale = match kind {
                Some("sock" | "snap") => crate::env::stale(&path),
                Some("json") => crate::env::listed(&path).is_none(),
                _ => false,
            };
            if stale {
                gone.push((path, 0));
            }
        }
    }
    if dry_run {
        return Ok(gone);
    }
    // The names first: a gc stopped part way leaves no name whose files went.
    if !images.is_empty() {
        write_names(data, &names)?;
    }
    for (path, _) in &gone {
        let removed = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        match removed {
            // A record or socket its server removed since, as it stopped.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            removed => removed?,
        }
    }
    Ok(gone)
}

/// Into `gone`, with its size on disk, each of `entries` that isn't one of
/// `dirs` (which it sweeps in turn), in `keep`, a live writer's file, or a
/// file whose lock another holds (a layer's blob, while it is converted:
/// `layer`); into `locks`, each one's lock, held until it is removed.
fn sweep(
    entries: fs::ReadDir,
    dirs: &[PathBuf],
    keep: &HashSet<PathBuf>,
    gone: &mut Vec<(PathBuf, u64)>,
    locks: &mut Vec<File>,
) -> io::Result<()> {
    for entry in entries {
        let path = entry?.path();
        if dirs.contains(&path) {
            sweep(fs::read_dir(&path)?, dirs, keep, gone, locks)?;
        } else if !keep.contains(&path) && !writing(&path) {
            let lock = File::open(&path)?;
            match lock.try_lock() {
                Ok(()) => locks.push(lock),
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            gone.push((path.clone(), disk_size(&path)?));
        }
    }
    Ok(())
}

/// Whether `path` is a file `write_aside` is writing (`.tmp<pid>-<n>`, its
/// process alive).
fn writing(path: &Path) -> bool {
    let name = path.file_name().unwrap().to_string_lossy();
    let Some((_, tmp)) = name.rsplit_once(".tmp") else { return false };
    let pid = tmp.split_once('-').and_then(|(pid, _)| pid.parse::<u32>().ok());
    pid.is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
}

/// The bytes `path` takes on disk, a directory's all its files'.
fn disk_size(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut size = fs::symlink_metadata(path)?.blocks() * 512;
    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            size += disk_size(&entry?.path())?;
        }
    }
    Ok(size)
}

/// `result`, with None for a file that isn't there.
fn if_there<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `resolve` finds a name's own line, not one whose name it begins.
    #[test]
    fn resolve_finds_the_whole_name() {
        let data = std::env::temp_dir().join(format!("nook-resolve-{}", process::id()));
        fs::create_dir_all(data.join("oci")).unwrap();
        let latest = "docker.io/library/busybox:latest";
        let names = [(format!("{latest}2"), "b".into()), (latest.into(), "a".into())];
        write_names(&data, &names).unwrap();
        assert_eq!(resolve(&data, "busybox").unwrap().as_deref(), Some("a"));
        assert_eq!(resolve(&data, "busybox:latest2").unwrap().as_deref(), Some("b"));
        assert_eq!(resolve(&data, "busybox:musl").unwrap(), None);
        fs::remove_dir_all(&data).unwrap();
    }

    /// Pulls at once each name their image, and none is lost
    /// (it is changed under a lock).
    #[test]
    fn names_at_once_all_land() {
        let data = std::env::temp_dir().join(format!("nook-index-{}", process::id()));
        fs::create_dir_all(data.join("oci")).unwrap();
        let hex = |i: usize| format!("{i:064x}");
        thread::scope(|s| {
            for i in 0..32 {
                let data = &data;
                s.spawn(move || {
                    let name_it = |m: &mut Vec<(String, String)>| {
                        name(m, &qualified(&format!("busybox:{i}")).unwrap(), &hex(i))
                    };
                    let _lock = lock_names(data).unwrap();
                    edit_names(data, name_it).unwrap()
                });
            }
        });
        for i in 0..32 {
            assert_eq!(
                resolve(&data, &format!("busybox:{i}")).unwrap(),
                Some(hex(i)),
                "busybox:{i}"
            );
        }
        fs::remove_dir_all(&data).unwrap();
    }

    /// Among SWE-bench's many images, each name finds its own digest: not
    /// one whose name begins with it, nor one it was named before.
    #[test]
    fn a_name_among_many_finds_its_own() {
        let data = std::env::temp_dir().join(format!("nook-many-{}", process::id()));
        fs::create_dir_all(data.join("oci")).unwrap();
        let hex = |i: usize| format!("{i:064x}");
        let n = 2500;
        edit_names(&data, |m| {
            for i in 0..n {
                name(m, &qualified(&format!("sweb.eval:{i}")).unwrap(), &hex(i));
            }
            name(m, &qualified("sweb.eval:7").unwrap(), &hex(n));
        })
        .unwrap();
        for i in [0, 1, 7, 10, 70, 1234, n - 1] {
            let found = resolve(&data, &format!("sweb.eval:{i}")).unwrap();
            assert_eq!(found, Some(hex(if i == 7 { n } else { i })), "sweb.eval:{i}");
        }
        assert_eq!(resolve(&data, &format!("sweb.eval:{n}")).unwrap(), None);
        assert_eq!(resolve(&data, "sweb.eval").unwrap(), None);
        fs::remove_dir_all(&data).unwrap();
    }

    /// A pull pinned to a manifest already stored names it without asking
    /// the registry (this digest isn't on Docker Hub, so a request would
    /// fail), as a line of the name and the digest.
    #[test]
    fn pinned_and_here_pulls_offline() {
        let data = std::env::temp_dir().join(format!("nook-pinned-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        let config = sha256(b"{}");
        fs::write(blob(&data, &config), b"{}").unwrap();
        let manifest = format!(
            r#"{{"mediaType":"application/vnd.oci.image.manifest.v1+json","layers":[],"config":{{"digest":"sha256:{config}"}}}}"#
        );
        let manifest = manifest.as_bytes();
        let hex = sha256(manifest);
        fs::write(blob(&data, &hex), manifest).unwrap();
        let pinned = format!("busybox@sha256:{hex}");
        assert_eq!(pull(&data, &pinned).unwrap(), hex);
        assert_eq!(resolve(&data, &pinned).unwrap(), Some(hex.clone()));
        let names = fs::read_to_string(data.join("oci/names")).unwrap();
        assert_eq!(names, format!("{} {hex}\n", qualified(&pinned).unwrap()));
        fs::remove_dir_all(&data).unwrap();
    }

    /// A manifest of `layers` and `config` (each a blob's hex).
    fn manifest(layers: &[&str], config: &str) -> Value {
        let layers: Vec<Value> =
            layers.iter().map(|h| json!({ "digest": format!("sha256:{h}") })).collect();
        json!({"layers": layers, "config": { "digest": format!("sha256:{config}") }})
    }

    /// A layer converted is here though its blob is gone: a pinned pull of
    /// an image whose layers are all ours stays offline (this digest isn't on
    /// Docker Hub), and one sharing a layer with it fetches only the layer
    /// neither has (the one not `here`).
    #[test]
    fn converted_layers_need_no_blob() {
        let data = std::env::temp_dir().join(format!("nook-converted-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap(); // makes the versions' directories
        let config = sha256(b"{}");
        fs::write(blob(&data, &config), b"{}").unwrap();
        let (shared, own, other) = (sha256(b"shared"), sha256(b"own"), sha256(b"other"));
        for hex in [&shared, &own] {
            fs::write(converted(&data, hex), b"").unwrap();
        }
        let first = serde_json::to_vec(&manifest(&[&shared, &own], &config)).unwrap();
        let hex = sha256(&first);
        fs::write(blob(&data, &hex), &first).unwrap();
        assert_eq!(pull(&data, &format!("busybox@sha256:{hex}")).unwrap(), hex);
        assert!(here(&data, &shared) && !here(&data, &other));
        fs::remove_dir_all(&data).unwrap();
    }

    /// `gc` of an image frees exactly what no other image needs: its name,
    /// manifest, tree, and the layer it alone has, as pulled and ours, not
    /// the layer and config they share; a dry run first forgets nothing and
    /// removes nothing. A name not there fails it, doing nothing.
    #[test]
    fn gc_of_an_image_frees_its_own() {
        let data = std::env::temp_dir().join(format!("nook-remove-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap(); // makes the versions' directories
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            hex
        };
        let layer = |bytes: &[u8]| {
            let hex = store(bytes);
            fs::write(converted(&data, &hex), b"").unwrap();
            fs::write(changeset(&converted(&data, &hex)), b"").unwrap();
            hex
        };
        let (shared, own, config) = (layer(b"shared"), layer(b"own"), store(b"config"));
        let manifest = |layers: &[&str]| {
            let hex = store(&serde_json::to_vec(&manifest(layers, &config)).unwrap());
            pull(&data, &format!("busybox@sha256:{hex}")).unwrap(); // here: names it
            fs::write(tree_path(&data, &hex), b"").unwrap();
            hex
        };
        let (gone, kept) = (manifest(&[&shared, &own]), manifest(&[&shared]));
        let pinned = |hex: &str| format!("busybox@sha256:{hex}");
        let own_blocks = converted(&data, &own);
        let mut goes = [blob(&data, &gone), tree_path(&data, &gone), blob(&data, &own)].to_vec();
        goes.extend([changeset(&own_blocks), own_blocks]);
        goes.sort();
        let swept = |dry_run| {
            let gone = gc(&data, &[&pinned(&gone)], dry_run, false).unwrap();
            let mut gone: Vec<PathBuf> = gone.into_iter().map(|g| g.0).collect();
            gone.sort();
            gone
        };
        assert_eq!(swept(true), goes);
        assert!(goes.iter().all(|path| path.exists()), "a dry run removed a file");
        assert_eq!(resolve(&data, &pinned(&gone)).unwrap(), Some(gone.clone()));
        assert_eq!(swept(false), goes);
        assert!(goes.iter().all(|path| !path.exists()));
        assert!(tree_path(&data, &kept).exists() && converted(&data, &shared).exists());
        assert!(complete(&data, &kept).unwrap());
        assert_eq!(resolve(&data, &pinned(&gone)).unwrap(), None);
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A name not there (now `gone`) fails the gc, the names before it kept.
        assert!(gc(&data, &[&pinned(&kept), &pinned(&gone)], false, false).is_err());
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A pull that found a layer here which is then evicted (as pulled
        // and ours) fetches again.
        fs::remove_file(blob(&data, &shared)).unwrap();
        fs::remove_file(converted(&data, &shared)).unwrap();
        assert!(!complete(&data, &kept).unwrap());
        fs::remove_dir_all(&data).unwrap();
    }

    /// With `blobs`, a named layer's blob goes once the layer is converted;
    /// an unconverted one's, and a config's, stay. A blob whose lock a
    /// conversion holds (`layer`) stays though no name reaches it, until
    /// the conversion lets go.
    #[test]
    fn gc_blobs_leaves_conversions_alone() {
        let data = std::env::temp_dir().join(format!("nook-gc-blobs-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            hex
        };
        let (done, pending, config) = (store(b"done"), store(b"pending"), store(b"config"));
        let converting = store(b"converting");
        fs::write(converted(&data, &done), b"").unwrap();
        fs::write(changeset(&converted(&data, &done)), b"").unwrap();
        let named = store(&serde_json::to_vec(&manifest(&[&done, &pending], &config)).unwrap());
        pull(&data, &format!("busybox@sha256:{named}")).unwrap(); // here: names it
        let conversion = File::open(blob(&data, &converting)).unwrap();
        conversion.lock().unwrap();
        let paths = |gone: Vec<(PathBuf, u64)>| gone.into_iter().map(|g| g.0).collect::<Vec<_>>();
        assert_eq!(paths(gc(&data, &[], false, true).unwrap()), [blob(&data, &done)]);
        assert!(complete(&data, &named).unwrap());
        drop(conversion);
        assert_eq!(paths(gc(&data, &[], false, true).unwrap()), [blob(&data, &converting)]);
        assert!([&named, &pending, &config].iter().all(|hex| blob(&data, hex).exists()));
        fs::remove_dir_all(&data).unwrap();
    }

    /// A conversion that waited on a blob's lock while a gc swept the blob
    /// fails "pull again" (not converting a file that is gone).
    #[test]
    fn a_conversion_after_a_sweep_says_pull_again() {
        let data = std::env::temp_dir().join(format!("nook-swept-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let hex = sha256(b"swept");
        fs::write(blob(&data, &hex), b"swept").unwrap();
        let sweep = File::open(blob(&data, &hex)).unwrap();
        sweep.lock().unwrap();
        let descriptor = json!({ "digest": format!("sha256:{hex}") });
        let waited = std::thread::scope(|scope| {
            let conversion =
                scope.spawn(|| layer(&data, &descriptor).map(drop).map_err(|e| e.to_string()));
            std::thread::sleep(std::time::Duration::from_millis(100)); // it waits on the lock
            fs::remove_file(blob(&data, &hex)).unwrap();
            drop(sweep);
            conversion.join().unwrap()
        });
        let why = waited.unwrap_err();
        assert!(why.contains("pull the image again"), "{why}");
        assert!(!converted(&data, &hex).exists());
        fs::remove_dir_all(&data).unwrap();
    }

    /// `nook gc` keeps what the names reach at the current versions and
    /// removes the rest: an older version's directory, an image no name
    /// has, and a killed write's file, but not a live one's; a dry run
    /// removes nothing.
    #[test]
    fn gc_keeps_what_the_names_reach() {
        let data = std::env::temp_dir().join(format!("nook-gc-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        ours(&data).unwrap();
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            hex
        };
        let (layer, config, unnamed) = (store(b"layer"), store(b"config"), store(b"unnamed"));
        for hex in [&layer, &unnamed] {
            fs::write(converted(&data, hex), b"").unwrap();
            fs::write(changeset(&converted(&data, hex)), b"").unwrap();
        }
        let named = store(&serde_json::to_vec(&manifest(&[&layer], &config)).unwrap());
        pull(&data, &format!("busybox@sha256:{named}")).unwrap(); // here: names it
        fs::write(tree_path(&data, &named), b"").unwrap();
        let old = [data.join("layers/1"), data.join("meta/1.2")];
        for dir in &old {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(&named), b"old").unwrap();
        }
        let killed = converted(&data, &format!("{layer}.tmp{}-0", u32::MAX));
        let live = converted(&data, &format!("{layer}.tmp{}-0", process::id()));
        fs::write(&killed, b"").unwrap();
        fs::write(&live, b"").unwrap();
        let mut goes: Vec<PathBuf> = old.into();
        let unnamed_blocks = converted(&data, &unnamed);
        goes.extend([blob(&data, &unnamed), changeset(&unnamed_blocks), unnamed_blocks, killed]);
        goes.sort();
        let mut gone: Vec<PathBuf> =
            gc(&data, &[], true, false).unwrap().into_iter().map(|g| g.0).collect();
        gone.sort();
        assert_eq!(gone, goes);
        assert!(goes.iter().all(|path| path.exists()), "a dry run removes nothing");
        gc(&data, &[], false, false).unwrap();
        assert!(goes.iter().all(|path| !path.exists()));
        let kept = [blob(&data, &named), blob(&data, &config), blob(&data, &layer)];
        assert!(kept.iter().all(|path| path.exists()));
        assert!(converted(&data, &layer).exists() && tree_path(&data, &named).exists());
        assert!(changeset(&converted(&data, &layer)).exists());
        assert!(tree_path(&data, "ours").exists() && live.exists());
        assert!(complete(&data, &named).unwrap());
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn docker_hub_logins() {
        let dir = std::env::temp_dir().join(format!("nook-login-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.json");
        assert_eq!(docker_hub_login(&config), None, "no file");
        let login = |json: &str| {
            fs::write(&config, json).unwrap();
            docker_hub_login(&config)
        };
        let hub = r#"{"auths":{"https://index.docker.io/v1/":{"auth":"dTp0"}}}"#;
        assert_eq!(login(hub).as_deref(), Some("dTp0"));
        let helper = r#"{"auths":{"https://index.docker.io/v1/":{}},"credsStore":"desktop"}"#;
        assert_eq!(login(helper), None, "a credential helper's");
        assert_eq!(login(r#"{"auths":{"ghcr.io":{"auth":"dTp0"}}}"#), None, "another registry's");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn references() {
        let full = |r: &str| qualified(r).unwrap();
        let digest = format!("sha256:{}", "ab".repeat(32));
        assert_eq!(full("busybox"), "docker.io/library/busybox:latest");
        assert_eq!(full("busybox:musl"), "docker.io/library/busybox:musl");
        assert_eq!(full("alpine/git:v2"), "docker.io/alpine/git:v2");
        let playwright = "mcr.microsoft.com/playwright/python:latest";
        assert_eq!(full("mcr.microsoft.com/playwright/python"), playwright);
        assert_eq!(full("localhost:5000/x"), "localhost:5000/x:latest");
        assert_eq!(
            full(&format!("busybox@{digest}")),
            format!("docker.io/library/busybox@{digest}")
        );
        for bad in ["", "../x", "x/../y", "x/.y", "x:", "x:a b", "x@sha256:ab", "x@sha256:AB"] {
            assert!(qualified(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn digests() {
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(sha256_hex(&format!("sha256:{}", sha256(b""))).is_ok());
        assert!(sha256_hex(&format!("sha512:{}", sha256(b""))).is_err());
    }

    #[test]
    fn rfc3339() {
        assert_eq!(unix_ns("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_ns("2026-01-01T00:00:00Z"), Some(EARLIEST));
        let t = unix_ns("2026-08-15T06:00:59.266462882Z").unwrap();
        assert_eq!(t, 1_786_773_659_266_462_882);
        assert_eq!(unix_ns("2024-02-29T12:00:00.5Z"), Some(1_709_208_000_500_000_000));
        assert_eq!(unix_ns("2026-08-15T06:00:59+02:00"), None);
        // Past what u64 ns hold (2554), or i32's years: none, not an overflow.
        assert_eq!(unix_ns("9999-12-31T23:59:59Z"), None);
        assert_eq!(unix_ns("999999999999999999-01-01T00:00:00Z"), None);
    }

    /// The sources each cached format comes from, by their digest: a
    /// change to one fails this until its version is bumped (or, for a
    /// change that writes the same bytes, the digest is pinned anew).
    #[test]
    fn a_format_change_bumps_its_version() {
        let digest = |sources: &[&str]| sha256(sources.concat().as_bytes())[..16].to_owned();
        // A layer's blocks and changeset: the kernel's format is not here,
        // so a change to it makes trees again, converting no layer.
        let layer = [include_str!("../../kernook-image/src/builder.rs"), include_str!("import.rs")];
        // import.rs too: our layer is kept under TREE (`ours`), so a change
        // to it alone needs `TREE`'s bump, not `CHANGESET`'s.
        let tree = [
            include_str!("../../kernook-image/src/lib.rs"),
            include_str!("../../kernook-image/src/tree.rs"),
            include_str!("../../kernook-image/src/merge.rs"),
            include_str!("import.rs"),
        ];
        assert_eq!((CHANGESET, digest(&layer).as_str()), (15, "f74a1cc43c634647"));
        assert_eq!((TREE, digest(&tree).as_str()), (31, "ffb198fbc1c01eb0"));
    }
}
