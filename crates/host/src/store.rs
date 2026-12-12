//! The data directory (`data_dir`): images pulled from their registries,
//! each file as the registry serves it and named by its digest (the source
//! of truth: compressed, layers stored once), and our layers converted from
//! them (a cache, each layer once, whatever images share it), with each
//! image's index, which merges its layers.
//!
//! ```text
//! oci/                   an OCI image layout, which other tools read too
//!                        (`podman pull oci:<dir>:<reference>`):
//!   index.json           each reference in full (docker.io/library/
//!                        busybox:musl) and its manifest's descriptor
//!   blobs/sha256/<hex>   manifests, configs, layers, by their digest
//! layers/<hex>.<v>       our layer of the layer blob <hex>, as conversion
//!                        version <v> (`LAYER`) writes it: a cache,
//!                        rebuilt when it changes
//! layers/etc.<v>         the layer every image gets on top (`import::etc`)
//! layers/<hex>.index.<v>.<i>  the index of the image of manifest <hex>:
//!                        its layers merged (`kernook_image::write_index`),
//!                        as index version <i> (`INDEX`) writes it
//! ```
//!
//! Every `nook` shares the store, so each file is written aside and renamed
//! into place: no reader, or pull at once, sees one partly written; and
//! index.json, which every pull changes, is changed under a lock
//! (index.lock), held only for that and for `remove`.

use crate::{Mmap, RAM_SIZE, Run, import};
use kernook_image::Image;
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};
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
    let layout = data.join("oci/oci-layout");
    if !layout.exists() {
        write_aside(&layout, |f| Ok(f.write_all(br#"{"imageLayoutVersion":"1.0.0"}"#)?))?;
    }
    loop {
        let (hex, descriptor) = fetch(data, &reference)?;
        // An eviction at once (`remove`) may have taken a layer the fetch
        // found here: then it fetches again.
        let _lock = lock_index(data)?;
        if complete(data, &hex)? {
            edit_index(data, |manifests| name(manifests, &reference.qualified(), descriptor))?;
            return Ok(hex);
        }
    }
}

/// The annotation an OCI layout's index names a manifest by.
const REF_NAME: &str = "org.opencontainers.image.ref.name";

/// Name manifest `descriptor` `name` in index.json's `manifests`, in place
/// of what had that name.
fn name(manifests: &mut Vec<Value>, name: &str, mut descriptor: Value) {
    manifests.retain(|m| m["annotations"][REF_NAME] != name);
    descriptor["annotations"] = json!({ REF_NAME: name });
    manifests.push(descriptor);
}

/// index.json's lock, held until dropped: for each change to it, and for
/// `remove`.
fn lock_index(data: &Path) -> io::Result<File> {
    let lock = File::create(data.join("oci/index.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Change the manifests index.json names with `edit` (its lock held).
fn edit_index(data: &Path, edit: impl FnOnce(&mut Vec<Value>)) -> Result<(), Box<dyn Error>> {
    let mut index = match index(data)? {
        Some(index) => serde_json::from_str(&index)?,
        None => json!({"schemaVersion": 2, "manifests": []}),
    };
    edit(index["manifests"].as_array_mut().unwrap());
    write_aside(&data.join("oci/index.json"), |f| Ok(f.write_all(&serde_json::to_vec(&index)?)?))
}

/// Take in the image another tool wrote as an OCI layout of its own at
/// `layout` (`podman push <image> oci:<dir>`, whose one manifest it is):
/// its blobs move into the store's and its manifest is named `reference`,
/// as a pull names it, under the index's lock (so an eviction at once
/// can't take a blob moved in before it is named).
pub fn adopt(data: &Path, layout: &Path, reference: &str) -> Result<(), Box<dyn Error>> {
    let reference = qualified(reference)?;
    let index: Value = serde_json::from_slice(&fs::read(layout.join("index.json"))?)?;
    let descriptor = index["manifests"][0].clone();
    fs::create_dir_all(data.join("oci/blobs/sha256"))?;
    let _lock = lock_index(data)?;
    for entry in fs::read_dir(layout.join("blobs/sha256"))? {
        let entry = entry?;
        fs::rename(entry.path(), data.join("oci/blobs/sha256").join(entry.file_name()))?;
    }
    edit_index(data, |manifests| name(manifests, &reference, descriptor))
}

/// The blobs (hex) manifest `hex` names, its config and layers; None if
/// the manifest isn't here.
fn named(data: &Path, hex: &str) -> Result<Option<Vec<String>>, Box<dyn Error>> {
    let manifest: Value = match fs::read(blob(data, hex)) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let descriptors = manifest["layers"].as_array().unwrap().iter().chain([&manifest["config"]]);
    let digests = descriptors.map(|d| Ok(sha256_hex(d["digest"].as_str().unwrap())?.to_owned()));
    Ok(Some(digests.collect::<Result<_, Box<dyn Error>>>()?))
}

/// Whether manifest `hex` and all it names are here.
fn complete(data: &Path, hex: &str) -> Result<bool, Box<dyn Error>> {
    let named = named(data, hex)?;
    Ok(named.is_some_and(|hexes| hexes.iter().all(|h| blob(data, h).exists())))
}

/// The OCI layout's index.json (only nook writes it); None if no image was
/// pulled yet.
fn index(data: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(data.join("oci/index.json")) {
        Ok(index) => Ok(Some(index)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// An image, named as docker names it: its registry if the name's first
/// part looks like a host (a `.` or `:` in it, or `localhost`), else Docker
/// Hub, with `library/` before a bare name there; and a tag (`latest` if
/// none) or a digest.
struct Reference {
    registry: String,
    repository: String,
    /// A tag, or a digest (`sha256:...`).
    version: String,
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
        // It goes into registry URLs and index.json: plain names only.
        let plain = |s: &str| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        };
        let version_ok = if version.starts_with("sha256:") {
            sha256_hex(version).is_ok()
        } else {
            plain(version)
        };
        let host_ok = registry.split(':').all(plain);
        if !host_ok || !repository.split('/').all(plain) || !version_ok {
            return Err(format!("bad image reference {reference}").into());
        }
        Ok(Reference { registry: registry.into(), repository, version: version.into() })
    }

    /// The reference in full: `docker.io/library/busybox:musl`.
    fn qualified(&self) -> String {
        let at = if self.version.starts_with("sha256:") { '@' } else { ':' };
        format!("{}/{}{at}{}", self.registry, self.repository, self.version)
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
        let token_for = |login: Option<&str>| {
            let mut request = (agent.get("https://auth.docker.io/token"))
                .query("service", "registry.docker.io")
                .query("scope", &scope);
            if let Some(login) = login {
                request = request.header("Authorization", format!("Basic {login}"));
            }
            request.call()
        };
        // A login lifts the limit on anonymous pulls (429s in SWE-bench runs).
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let login = docker_hub_login(&home.join(".docker/config.json"));
        let mut response = match token_for(login.as_deref()) {
            Err(ureq::Error::StatusCode(401)) if login.is_some() => {
                eprintln!(
                    "nook: Docker Hub rejected the login in ~/.docker/config.json; pulling anonymously"
                );
                token_for(None)?
            }
            answer => answer?,
        };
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
/// each digest checked. Returns the manifest's digest (hex) and descriptor.
fn fetch(data: &Path, reference: &Reference) -> Result<(String, Value), Box<dyn Error>> {
    const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
        application/vnd.docker.distribution.manifest.list.v2+json, \
        application/vnd.oci.image.manifest.v1+json, \
        application/vnd.docker.distribution.manifest.v2+json";
    // A manifest pinned by its digest and here already, with all it names,
    // needs no registry (Docker Hub limits pulls: the benchmarks pin each image
    // it pulled).
    if let Some(hex) = reference.version.strip_prefix("sha256:")
        && complete(data, hex)?
    {
        let bytes = fs::read(blob(data, hex))?;
        return Ok((
            hex.to_owned(),
            descriptor(&serde_json::from_slice(&bytes)?, hex, bytes.len()),
        ));
    }
    let registry = Registry::new(reference)?;
    let get = |version: &str| -> Result<(Vec<u8>, String, Value), Box<dyn Error>> {
        let bytes =
            registry.get(&format!("manifests/{version}"), ACCEPT)?.body_mut().read_to_vec()?;
        let hex = sha256(&bytes);
        if version.starts_with("sha256:") && hex != sha256_hex(version)? {
            return Err(format!("{version}: the registry served other bytes").into());
        }
        let manifest = serde_json::from_slice(&bytes)?;
        Ok((bytes, hex, manifest))
    };
    let (mut bytes, mut hex, mut manifest) = get(&reference.version)?;
    // An index of platforms, one of which is ours.
    if let Some(platforms) = manifest["manifests"].as_array() {
        let amd64 = platforms
            .iter()
            .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == "amd64");
        let digest = amd64.and_then(|m| m["digest"].as_str()).ok_or("no linux/amd64 image")?;
        (bytes, hex, manifest) = get(digest)?;
    }
    let layers = manifest["layers"].as_array().ok_or("manifest without layers")?;
    let mut missing = Vec::new();
    for descriptor in layers.iter().chain([&manifest["config"]]) {
        let digest = descriptor["digest"].as_str().ok_or("descriptor without a digest")?;
        let path = blob(data, sha256_hex(digest)?);
        if !path.exists() {
            missing.push((digest, path));
        }
    }
    thread::scope(|s| {
        let fetches: Vec<_> = (missing.into_iter())
            .map(|(digest, path)| {
                let registry = &registry;
                s.spawn(move || fetch_blob(registry, digest, &path).map_err(|e| e.to_string()))
            })
            .collect();
        fetches.into_iter().try_for_each(|f| f.join().unwrap())
    })?;
    // The manifest last: one in blobs/ has all it names.
    write_aside(&blob(data, &hex), |f| Ok(f.write_all(&bytes)?))?;
    let descriptor = descriptor(&manifest, &hex, bytes.len());
    Ok((hex, descriptor))
}

/// What index.json says of manifest `hex`, `len` bytes long.
fn descriptor(manifest: &Value, hex: &str, len: usize) -> Value {
    let media_type = manifest["mediaType"].as_str().unwrap_or(OCI_MANIFEST);
    json!({"mediaType": media_type, "digest": format!("sha256:{hex}"), "size": len})
}

/// A manifest's media type, where it doesn't say (OCI's may not).
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

/// Blob `digest` into `path`, if it is what the digest says.
fn fetch_blob(registry: &Registry, digest: &str, path: &Path) -> Result<(), Box<dyn Error>> {
    let mut body = registry.get(&format!("blobs/{digest}"), "*/*")?.into_body().into_reader();
    write_aside(path, |f| {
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
        if hex(hash.finish()) != sha256_hex(digest)? {
            return Err(format!("{digest}: the registry served other bytes").into());
        }
        Ok(())
    })
}

/// The hex of the sha256 of `bytes`.
fn sha256(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&SHA256, bytes))
}

fn hex(digest: ring::digest::Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The hex of a sha256 digest (`sha256:<hex>`), which names its blob.
pub(crate) fn sha256_hex(digest: &str) -> Result<&str, Box<dyn Error>> {
    let hex = digest.strip_prefix("sha256:").filter(|h| {
        h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    hex.ok_or_else(|| format!("not a sha256 digest: {digest}").into())
}

/// `reference` in full (`docker.io/library/busybox:musl`), as podman takes it.
pub fn qualified(reference: &str) -> Result<String, Box<dyn Error>> {
    Ok(Reference::parse(reference)?.qualified())
}

/// Where the blob of sha256 digest `hex` is kept.
pub fn blob(data: &Path, hex: &str) -> PathBuf {
    data.join("oci/blobs/sha256").join(hex)
}

/// Write `path` with `write`, into a file of this writer's alone beside it
/// and then renamed into place.
fn write_aside(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut tmp = OsString::from(path);
    tmp.push(format!(".tmp{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    write(&mut File::create(&tmp)?)?;
    Ok(fs::rename(&tmp, path)?)
}

/// The manifest digest of `reference`, if pulled. Every run asks, so its
/// name is looked for in index.json's text, not parsed out of it (parsed,
/// 2,320 images took 2.5 ms): as `name` and serde_json write it, a
/// descriptor's annotations are its name alone, and its first key (keys
/// sorted), its digest after them.
pub fn resolve(data: &Path, reference: &str) -> Result<Option<String>, Box<dyn Error>> {
    let annotations = json!({ REF_NAME: Reference::parse(reference)?.qualified() }).to_string();
    let Some(index) = index(data)? else { return Ok(None) };
    let Some(at) = index.find(&annotations) else { return Ok(None) };
    let (_, digest) = index[at..].split_once(r#""digest":""#).unwrap();
    Ok(Some(sha256_hex(digest.split('"').next().unwrap())?.to_owned()))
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
    /// with the usual RAM and no stdin.
    pub fn run(self, cmd: Vec<String>) -> Run {
        let Config { env, cwd, created, .. } = self;
        Run { cmd, env, cwd, time: created, stdin: false, memory: RAM_SIZE }
    }
}

/// The config of manifest `hex`. Docker's defaults fill in what it leaves
/// out: PATH, HOME, and `/`.
pub fn config(data: &Path, hex: &str) -> Result<Config, Box<dyn Error>> {
    let json = |hex: &str| -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_slice(&fs::read(blob(data, hex))?)?)
    };
    let manifest = json(hex)?;
    // The pull checked the manifest.
    let digest = manifest["config"]["digest"].as_str().unwrap();
    let blob = json(sha256_hex(digest).unwrap())?;
    let config = &blob["config"];
    let strings = |v: &Value| -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(|s| Some(s.as_str()?.to_owned())).collect()
    };
    let mut env = strings(&config["Env"]);
    for (name, default) in [("PATH", DEFAULT_PATH), ("HOME", "/root")] {
        if !env.iter().any(|e| e.starts_with(&format!("{name}="))) {
            env.push(format!("{name}={default}"));
        }
    }
    let cwd = config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/");
    Ok(Config {
        entrypoint: strings(&config["Entrypoint"]),
        cmd: strings(&config["Cmd"]),
        env,
        cwd: cwd.into(),
        created: blob["created"].as_str().and_then(unix_ns).unwrap_or(0).max(EARLIEST),
    })
}

/// An RFC 3339 time in UTC (`2026-08-15T06:00:59.266462882Z`, as image
/// configs have), in ns since 1970.
fn unix_ns(time: &str) -> Option<u64> {
    let (date, clock) = time.strip_suffix('Z')?.split_once('T')?;
    let num = |s: &str| s.parse::<i64>().ok();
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
    let ns = format!("{frac:0<9}").get(..9)?.parse::<u64>().ok()?;
    Some(u64::try_from(secs).ok()? * 1_000_000_000 + ns)
}

/// The manifest digest of `reference` and our files of it (`layers`):
/// pulled and converted on first use.
pub fn image(data: &Path, reference: &str) -> Result<(String, Vec<PathBuf>), Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    let layers = layers(data, &hex)?;
    Ok((hex, layers))
}

/// What conversion writes: bump it when that changes (the format, or what
/// `import` adds), since layers are kept under it.
const LAYER: u32 = 7;

/// What `write_index` writes: bump it when that changes, since indexes
/// are kept under it (and `LAYER`, as they are made of the layers).
const INDEX: u32 = 10;

/// Our layer of the layer blob `hex` (or `etc`).
fn converted(data: &Path, hex: &str) -> PathBuf {
    data.join("layers").join(format!("{hex}.{LAYER}"))
}

/// The index of the image of manifest `hex`.
fn indexed(data: &Path, hex: &str) -> PathBuf {
    data.join("layers").join(format!("{hex}.index.{LAYER}.{INDEX}"))
}

/// Our files of the image of manifest `hex`, as a VM's disk has them: its
/// layers, oldest first, then the one every image gets on top
/// (`import::etc`), then its index; each made unless already there.
pub fn layers(data: &Path, hex: &str) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let manifest: Value = serde_json::from_slice(&fs::read(blob(data, hex))?)?;
    fs::create_dir_all(data.join("layers"))?;
    let mut paths = Vec::new();
    for descriptor in manifest["layers"].as_array().unwrap() {
        let path = converted(data, sha256_hex(descriptor["digest"].as_str().unwrap())?);
        if !path.exists() {
            eprintln!("nook: converting a layer to our format (once per layer)");
            write_aside(&path, |f| {
                import::layer(data, descriptor, BufWriter::new(f))?;
                Ok(())
            })?;
        }
        paths.push(path);
    }
    let etc = converted(data, "etc");
    if !etc.exists() {
        write_aside(&etc, |f| {
            import::etc(BufWriter::new(f))?;
            Ok(())
        })?;
    }
    paths.push(etc);
    let index = indexed(data, hex);
    if !index.exists() {
        let layers = paths.iter().map(|p| Mmap::layer(p)).collect::<io::Result<Vec<_>>>()?;
        let layers: Vec<Image> = layers.iter().map(|l| Image::new(l)).collect();
        write_aside(&index, |f| Ok(kernook_image::write_index(&layers, BufWriter::new(f))?))?;
    }
    paths.push(index);
    Ok(paths)
}

/// Delete image `hex`, under index.json's lock: its names in index.json,
/// then the manifest, then its config and layers (as pulled, and as we
/// converted them) that no other manifest named there needs (`images.md`
/// says why that is safe; a pull names a manifest under the lock, once it
/// has all it names).
pub fn remove(data: &Path, hex: &str) -> Result<(), Box<dyn Error>> {
    let _lock = lock_index(data)?;
    let digest = format!("sha256:{hex}");
    let mut others = Vec::new();
    edit_index(data, |manifests| {
        manifests.retain(|m| m["digest"] != digest.as_str());
        others = manifests.iter().map(|m| m["digest"].as_str().unwrap().to_owned()).collect();
    })?;
    let ours = named(data, hex)?.unwrap_or_default();
    remove_if_there(&indexed(data, hex))?;
    remove_if_there(&blob(data, hex))?;
    let mut kept = HashSet::new();
    for other in &others {
        kept.extend(named(data, sha256_hex(other)?)?.unwrap_or_default());
    }
    for hex in ours.iter().filter(|h| !kept.contains(*h)) {
        remove_if_there(&converted(data, hex))?;
        remove_if_there(&blob(data, hex))?;
    }
    Ok(())
}

/// `nook rmi`, as `docker rmi`: name `reference` goes, and once no name is
/// left, the image, with its blobs (`remove`).
pub fn untag(data: &Path, reference: &str) -> Result<(), Box<dyn Error>> {
    let reference = qualified(reference)?;
    let hex = resolve(data, &reference)?.ok_or(format!("no image {reference}"))?;
    let digest = format!("sha256:{hex}");
    let mut named = false;
    {
        let _lock = lock_index(data)?;
        edit_index(data, |manifests| {
            manifests.retain(|m| m["annotations"][REF_NAME] != reference.as_str());
            named = manifests.iter().any(|m| m["digest"] == digest.as_str());
        })?;
    }
    if named { Ok(()) } else { remove(data, &hex) }
}

/// Delete `path`, if it is there (it may never have been converted, and
/// two `nook rmi`s at once may remove the same layer).
fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pulls at once each name their image in index.json, and none is lost
    /// (it is changed under a lock).
    #[test]
    fn an_adopted_layout_is_named_and_its_blobs_moved_in() {
        let tmp = std::env::temp_dir().join(format!("nook-adopt-{}", process::id()));
        let (data, layout) = (tmp.join("data"), tmp.join("layout"));
        fs::create_dir_all(layout.join("blobs/sha256")).unwrap();
        let hex = format!("{:064x}", 7);
        fs::write(layout.join("blobs/sha256").join(&hex), "manifest").unwrap();
        let index = json!({"manifests": [{ "digest": format!("sha256:{hex}"), "size": 8 }]});
        fs::write(layout.join("index.json"), index.to_string()).unwrap();
        adopt(&data, &layout, "localhost/built/one").unwrap();
        assert_eq!(resolve(&data, "localhost/built/one").unwrap(), Some(hex.clone()));
        assert_eq!(fs::read(blob(&data, &hex)).unwrap(), b"manifest");
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn names_at_once_all_land() {
        let data = std::env::temp_dir().join(format!("nook-index-{}", process::id()));
        fs::create_dir_all(data.join("oci")).unwrap();
        let hex = |i: usize| format!("{i:064x}");
        thread::scope(|s| {
            for i in 0..32 {
                let data = &data;
                s.spawn(move || {
                    let descriptor = json!({ "digest": format!("sha256:{}", hex(i)) });
                    let name_it = |m: &mut Vec<Value>| {
                        name(m, &qualified(&format!("busybox:{i}")).unwrap(), descriptor)
                    };
                    let _lock = lock_index(data).unwrap();
                    edit_index(data, name_it).unwrap()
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
        let descriptor = |i: usize| {
            let digest = format!("sha256:{}", hex(i));
            json!({ "mediaType": OCI_MANIFEST, "digest": digest, "size": i })
        };
        let n = 2500;
        edit_index(&data, |m| {
            for i in 0..n {
                name(m, &qualified(&format!("sweb.eval:{i}")).unwrap(), descriptor(i));
            }
            name(m, &qualified("sweb.eval:7").unwrap(), descriptor(n));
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

    /// A pull pinned to a manifest already stored names it in index.json
    /// without asking the registry (this digest isn't on Docker Hub, so a
    /// request would fail).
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
        assert_eq!(resolve(&data, &pinned).unwrap(), Some(hex));
        fs::remove_dir_all(&data).unwrap();
    }

    /// Removing an image keeps what another image needs: its name, its
    /// manifest, and the layer they share, as pulled and ours.
    #[test]
    fn remove_keeps_what_others_need() {
        let data = std::env::temp_dir().join(format!("nook-remove-{}", process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        fs::create_dir_all(data.join("layers")).unwrap();
        let store = |bytes: &[u8]| {
            let hex = sha256(bytes);
            fs::write(blob(&data, &hex), bytes).unwrap();
            fs::write(converted(&data, &hex), b"").unwrap();
            fs::write(indexed(&data, &hex), b"").unwrap();
            hex
        };
        let (shared, own, config) = (store(b"shared"), store(b"own"), store(b"config"));
        let manifest = |layers: &[&str]| {
            let layers: Vec<Value> =
                layers.iter().map(|h| json!({ "digest": format!("sha256:{h}") })).collect();
            let config = json!({ "digest": format!("sha256:{config}") });
            let hex =
                store(&serde_json::to_vec(&json!({"layers": layers, "config": config})).unwrap());
            pull(&data, &format!("busybox@sha256:{hex}")).unwrap(); // here: names it
            hex
        };
        let (gone, kept) = (manifest(&[&shared, &own]), manifest(&[&shared]));
        let pinned = |hex: &str| format!("busybox@sha256:{hex}");
        remove(&data, &gone).unwrap();
        for hex in [&gone, &own] {
            assert!(!blob(&data, hex).exists());
        }
        assert!(!converted(&data, &own).exists());
        assert!(!indexed(&data, &gone).exists());
        assert!(indexed(&data, &kept).exists());
        assert!(converted(&data, &shared).exists());
        assert!(complete(&data, &kept).unwrap());
        assert_eq!(resolve(&data, &pinned(&gone)).unwrap(), None);
        assert_eq!(resolve(&data, &pinned(&kept)).unwrap(), Some(kept.clone()));
        // A pull that found a layer here which is then evicted fetches again.
        fs::remove_file(blob(&data, &shared)).unwrap();
        assert!(!complete(&data, &kept).unwrap());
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
    }

    /// The sources each cached format comes from, by their digest: a
    /// change to one fails this until its version is bumped (or, for a
    /// change that writes the same bytes, the digest is pinned anew).
    #[test]
    fn a_format_change_bumps_its_version() {
        let digest = |sources: &[&str]| sha256(sources.concat().as_bytes())[..16].to_owned();
        let layer = [
            include_str!("../../image/src/lib.rs"),
            include_str!("../../image/src/builder.rs"),
            include_str!("import.rs"),
        ];
        let index =
            [include_str!("../../image/src/index.rs"), include_str!("../../image/src/merge.rs")];
        assert_eq!((LAYER, digest(&layer).as_str()), (7, "813d2400306e2d9a"));
        assert_eq!((INDEX, digest(&index).as_str()), (10, "937e3e91f2d38f0d"));
    }
}
