//! The data directory (`data_dir`): images pulled from their registries,
//! each file as the registry serves it and named by its digest (the source
//! of truth: compressed, layers stored once), and our images flattened from
//! them (a cache).
//!
//! ```text
//! refs/<reference>  a reference in full (docker.io/library/busybox:musl)
//!                   -> the hex of its manifest's sha256 digest
//! blobs/<hex>       manifests, configs, layers, by their sha256 digest
//! images/<hex>      our image of manifest <hex>; delete to rebuild (e.g.
//!                   after the format changes)
//! ```
//!
//! Every `wl` shares the store, so each file is written aside and renamed
//! into place: no reader, or pull at once, sees one partly written.

use crate::import;
use ring::digest::{Context, SHA256};
use serde_json::Value;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;
use ureq::Agent;
use ureq::Body;
use ureq::http::{Response, StatusCode};

/// Where images live: one place whatever directory `wl` runs in, as docker's.
pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/share/worldline")
}

/// What Docker sets when an image doesn't.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Fetch `reference` (e.g. `busybox:musl`, or pinned: `busybox@sha256:...`)
/// for linux/amd64, and return its manifest digest.
pub fn pull(data: &Path, reference: &str) -> Result<String, Box<dyn Error>> {
    let reference = Reference::parse(reference)?;
    eprintln!("wl: pulling {}", reference.qualified());
    fs::create_dir_all(data.join("blobs"))?;
    let hex = fetch(data, &reference)?;
    let path = ref_path(data, &reference);
    fs::create_dir_all(path.parent().unwrap())?;
    write_aside(&path, |f| Ok(f.write_all(hex.as_bytes())?))?;
    Ok(hex)
}

/// An image reference, as docker reads one: the registry (Docker Hub if
/// the first part isn't a host), the repository (`library/` before a
/// bare name on Docker Hub), and a tag (`latest` if none) or a digest.
struct Reference {
    registry: String,
    repository: String,
    /// A tag, or a digest (`sha256:...`).
    version: String,
}

impl Reference {
    fn parse(reference: &str) -> Result<Reference, Box<dyn Error>> {
        // A tag before a digest says nothing more.
        fn untagged(name: &str) -> (&str, Option<&str>) {
            match name.rsplit_once(':') {
                Some((name, tag)) if !tag.contains('/') => (name, Some(tag)),
                _ => (name, None),
            }
        }
        let (name, version) = match reference.split_once('@') {
            Some((name, digest)) => (untagged(name).0, digest),
            None => match untagged(reference) {
                (name, Some(tag)) => (name, tag),
                (name, None) => (name, "latest"),
            },
        };
        let (registry, repository) = match name.split_once('/') {
            Some((host, rest)) if host.contains(['.', ':']) || host == "localhost" => (host, rest),
            _ => ("docker.io", name),
        };
        let registry = if registry == "index.docker.io" { "docker.io" } else { registry };
        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_owned()
        };
        // It names a file under refs/: plain names only.
        let plain = |s: &str, extra: &str| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
        };
        let version_ok = if version.starts_with("sha256:") {
            sha256_hex(version).is_ok()
        } else {
            plain(version, "._-")
        };
        if !plain(registry, ".-:") || !repository.split('/').all(|c| plain(c, "._-")) || !version_ok
        {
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
/// A registry's API for one repository, logged in anonymously once it
/// asks.
#[derive(Clone)]
struct Registry {
    agent: Agent,
    base: String,
    token: Option<String>,
}

impl Registry {
    fn new(reference: &Reference) -> Registry {
        // Docker Hub's API isn't at docker.io.
        let host = match &reference.registry[..] {
            "docker.io" => "registry-1.docker.io",
            host => host,
        };
        // A registry that stops answering fails the pull, not hangs it.
        let wait = Some(Duration::from_secs(60));
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(wait)
            .timeout_recv_response(wait)
            .build();
        Registry {
            agent: config.into(),
            base: format!("https://{host}/v2/{}", reference.repository),
            token: None,
        }
    }

    /// GET `path` (`manifests/<version>`, `blobs/<digest>`) as `accept`.
    fn get(&mut self, path: &str, accept: &str) -> Result<Response<Body>, Box<dyn Error>> {
        let url = format!("{}/{path}", self.base);
        let mut request = self.agent.get(&url).header("Accept", accept);
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = request.call()?;
        if response.status() == StatusCode::UNAUTHORIZED && self.token.is_none() {
            self.token = Some(self.login(&response)?);
            return self.get(path, accept);
        }
        if !response.status().is_success() {
            return Err(format!("{url}: {}", response.status()).into());
        }
        Ok(response)
    }

    /// A token, for no one in particular, from where `refused`'s challenge
    /// says.
    fn login(&self, refused: &Response<Body>) -> Result<String, Box<dyn Error>> {
        let header = refused.headers().get("WWW-Authenticate").ok_or("401 without a challenge")?;
        let params = challenge(header.to_str()?).ok_or("not a bearer challenge")?;
        let realm =
            params.iter().find(|(k, _)| *k == "realm").ok_or("challenge without a realm")?;
        let query = params.iter().filter(|(k, _)| *k != "realm").copied();
        let mut response = self.agent.get(realm.1).query_pairs(query).call()?;
        if !response.status().is_success() {
            return Err(format!("{}: {}", realm.1, response.status()).into());
        }
        let answer: Value = serde_json::from_slice(&response.body_mut().read_to_vec()?)?;
        let token = answer["token"].as_str().or(answer["access_token"].as_str());
        Ok(token.ok_or("no token")?.to_owned())
    }
}

/// A bearer challenge's parameters: `Bearer realm="https://...",
/// service="...",scope="repository:a/b:pull,push"` (a quoted value may
/// hold a comma).
fn challenge(header: &str) -> Option<Vec<(&str, &str)>> {
    let mut rest = header.strip_prefix("Bearer ")?;
    let mut params = Vec::new();
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let (value, after) = match after.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"')?,
            None => after.split_once(',').unwrap_or((after, "")),
        };
        params.push((key.trim(), value));
        rest = after.trim_start_matches([',', ' ']);
    }
    Some(params)
}

/// The manifest of `reference` for linux/amd64 and what it names (its
/// config and layers, those missing fetched at once) into blobs/, as the
/// registry serves them, so that a manifest's digest is the registry's,
/// each digest checked. Returns the manifest's.
fn fetch(data: &Path, reference: &Reference) -> Result<String, Box<dyn Error>> {
    const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
        application/vnd.docker.distribution.manifest.list.v2+json, \
        application/vnd.oci.image.manifest.v1+json, \
        application/vnd.docker.distribution.manifest.v2+json";
    let mut registry = Registry::new(reference);
    let mut get = |version: &str| -> Result<(Vec<u8>, String, Value), Box<dyn Error>> {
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
        sha256_hex(digest)?;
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
                let mut registry = registry.clone();
                s.spawn(move || {
                    // Once more if the connection drops: layers run to GBs.
                    fetch_blob(&mut registry, digest, &path)
                        .or_else(|_| fetch_blob(&mut registry, digest, &path))
                        .map_err(|e| e.to_string())
                })
            })
            .collect();
        fetches.into_iter().try_for_each(|f| f.join().unwrap())
    })?;
    // The manifest last: one in blobs/ has all it names.
    write_aside(&blob(data, &hex), |f| Ok(f.write_all(&bytes)?))?;
    Ok(hex)
}

/// Blob `digest` into `path`, if it is what the digest says.
fn fetch_blob(registry: &mut Registry, digest: &str, path: &Path) -> Result<(), Box<dyn Error>> {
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
        // On disk before it's named: a blob that exists is trusted.
        Ok(f.sync_all()?)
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

/// Where `reference`'s manifest digest is kept.
fn ref_path(data: &Path, reference: &Reference) -> PathBuf {
    data.join("refs").join(reference.qualified())
}

/// Where the blob of sha256 digest `hex` is kept.
pub(crate) fn blob(data: &Path, hex: &str) -> PathBuf {
    data.join("blobs").join(hex)
}

/// Write `path` with `write`: into a file of this writer's alone beside it,
/// renamed into place, or removed if `write` fails.
fn write_aside(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut tmp = OsString::from(path);
    tmp.push(format!(".tmp{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let mut file = File::create(&tmp)?;
    let written = write(&mut file);
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return written;
    }
    Ok(fs::rename(&tmp, path)?)
}

/// The manifest digest of `reference`, if pulled.
pub fn resolve(data: &Path, reference: &str) -> Result<Option<String>, Box<dyn Error>> {
    match fs::read_to_string(ref_path(data, &Reference::parse(reference)?)) {
        Ok(hex) => Ok(Some(hex)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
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
}

/// The config of manifest `hex`. Docker's defaults fill in what it leaves
/// out: PATH, HOME, and `/`.
pub fn config(data: &Path, hex: &str) -> Result<Config, Box<dyn Error>> {
    let json = |hex: &str| -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_slice(&fs::read(blob(data, hex))?)?)
    };
    let manifest = json(hex)?;
    let digest = manifest["config"]["digest"].as_str().ok_or("manifest without a config")?;
    let blob = json(sha256_hex(digest)?)?;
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

/// The manifest digest of `reference` and our image of it: pulled and
/// flattened on first use.
pub fn image(data: &Path, reference: &str) -> Result<(String, PathBuf), Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    let path = flatten(data, &hex)?;
    Ok((hex, path))
}

/// Flatten manifest `hex` into images/, unless already there.
pub fn flatten(data: &Path, hex: &str) -> Result<PathBuf, Box<dyn Error>> {
    let path = data.join("images").join(hex);
    if !path.exists() {
        eprintln!("wl: converting it to our image format (once per image)");
        fs::create_dir_all(data.join("images"))?;
        write_aside(&path, |f| {
            import(data, hex, BufWriter::new(f))?;
            Ok(())
        })?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references() {
        let full = |r: &str| qualified(r).unwrap();
        let digest = format!("sha256:{}", "ab".repeat(32));
        assert_eq!(full("busybox"), "docker.io/library/busybox:latest");
        assert_eq!(full("busybox:musl"), "docker.io/library/busybox:musl");
        assert_eq!(full("docker.io/busybox"), "docker.io/library/busybox:latest");
        assert_eq!(full("index.docker.io/busybox:1"), "docker.io/library/busybox:1");
        assert_eq!(full("alpine/git:v2"), "docker.io/alpine/git:v2");
        assert_eq!(full("ghcr.io/o/r/s:t"), "ghcr.io/o/r/s:t");
        assert_eq!(full("localhost:5000/r"), "localhost:5000/r:latest");
        assert_eq!(
            full(&format!("busybox@{digest}")),
            format!("docker.io/library/busybox@{digest}")
        );
        assert_eq!(
            full(&format!("busybox:1@{digest}")),
            format!("docker.io/library/busybox@{digest}")
        );
        for bad in ["", "../x", "x/../y", "x/.y", "x:", "x:a b", "x@sha256:ab", "x@sha256:AB"] {
            assert!(qualified(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn challenges() {
        let header = r#"Bearer realm="https://auth.io/token",service="reg",scope="repository:a/b:pull,push""#;
        let params = challenge(header).unwrap();
        assert_eq!(
            params,
            [
                ("realm", "https://auth.io/token"),
                ("service", "reg"),
                ("scope", "repository:a/b:pull,push")
            ]
        );
        assert_eq!(challenge("Basic realm=\"x\""), None);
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

    /// A write that fails leaves neither the file nor its temporary.
    #[test]
    fn failed_writes_leave_nothing() {
        let dir = std::env::temp_dir().join(format!("wl-aside-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f");
        assert!(write_aside(&path, |f| Ok(f.write_all(b"x")?)).is_ok());
        assert!(write_aside(&dir.join("g"), |_| Err("no".into())).is_err());
        let left: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(left, ["f"]);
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
}
