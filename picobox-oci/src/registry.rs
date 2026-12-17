//! The registry client: a registry's API (and its
//! pull token), and what a pull fetches into the store's oci/blobs/, each
//! blob checked against its digest.

use super::{amd64, sha256};
use picobox_runtime::image::{
    DOCKER_HUB, Reference, Version, blob, hexes, is_complete, is_here, sha256_hex,
};
use picobox_runtime::store::write_aside;
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use ureq::{Agent, Body, http::Response};

const GITHUB: &str = "ghcr.io";

/// A registry's API for one repository: Docker Hub's with a pull token (for
/// the login `docker_hub_login` finds, if any, else anonymous), GitHub's
/// (ghcr.io's) with an anonymous one, another's (Microsoft's, which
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
        // A login lifts the limit on anonymous pulls (429s when pulling many images).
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
    // needs no registry (Docker Hub limits pulls).
    if let Version::Digest(hex) = &reference.version
        && is_complete(data, hex)?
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
    if let Some(digest) = amd64(&manifest)? {
        (bytes, hex, manifest) = get(digest)?;
    }
    let missing = hexes(&manifest)?.into_iter().filter(|hex| !is_here(data, hex));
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
    super::store_blob(data, wanted, body, "the registry served")
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
