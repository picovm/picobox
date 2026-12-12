//! The registry client: an image's reference, a registry's API (and its
//! pull token), and what a pull fetches into the store's oci/blobs/, each
//! blob checked against its digest.

use super::{blob, complete, here, hex, hexes, sha256, sha256_hex};
use crate::store::write_aside;
use ring::digest::{Context, SHA256};
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use ureq::{Agent, Body, http::Response};

/// An image, named as docker names it: its registry if the name's first
/// part looks like a host (a `.` or `:` in it, or `localhost`), else Docker
/// Hub, with `library/` before a bare name there; and a tag (`latest` if
/// none) or a digest.
pub(crate) struct Reference {
    registry: String,
    repository: String,
    pub(crate) version: Version,
}

/// Which of a repository's images a reference names: a tag, or a
/// manifest's digest (`sha256:<hex>`: its hex here).
pub(crate) enum Version {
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
    pub(crate) fn parse(reference: &str) -> Result<Reference, Box<dyn Error>> {
        // A tag follows the last `:` after the last `/` (`localhost:5000/x`'s is a port).
        let tagged = reference.rsplit_once(':').filter(|(_, tag)| !tag.contains('/'));
        let (name, version) = match reference.split_once('@') {
            // A tag beside the digest (`name:tag@digest`) is dropped, as docker's.
            Some((name, digest)) => {
                let untagged = name.rsplit_once(':').filter(|(_, tag)| !tag.contains('/'));
                (untagged.map_or(name, |(name, _)| name), digest)
            }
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
    pub(crate) fn qualified(&self) -> String {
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
pub(crate) fn fetch(data: &Path, reference: &Reference) -> Result<String, Box<dyn Error>> {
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
pub(crate) fn write_blob(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oci::qualified;
    use std::process;

    #[test]
    fn docker_hub_logins() {
        let dir = std::env::temp_dir().join(format!("pbox-login-{}", process::id()));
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
        // A tag beside a digest, as Polyglot's pinned FROMs have it: the digest
        // names it, as docker's.
        let pinned = format!("docker.io/library/buildpack-deps@{digest}");
        assert_eq!(full(&format!("buildpack-deps:jammy@{digest}")), pinned);
        let port = format!("localhost:5000/x@{digest}");
        assert_eq!(full(&format!("localhost:5000/x:v1@{digest}")), port);
        for bad in ["", "../x", "x/../y", "x/.y", "x:", "x:a b", "x@sha256:ab", "x@sha256:AB"] {
            assert!(qualified(bad).is_err(), "{bad}");
        }
    }
}
