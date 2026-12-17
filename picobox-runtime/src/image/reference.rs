//! An image's reference, as docker names it, and as the names have it.

use super::sha256_hex;
use std::error::Error;

/// An image, named as docker names it: its registry if the name's first
/// part looks like a host (a `.` or `:` in it, or `localhost`), else Docker
/// Hub, with `library/` before a bare name there; and a tag (`latest` if
/// none) or a digest.
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub version: Version,
}

/// Which of a repository's images a reference names: a tag, or a
/// manifest's digest (`sha256:<hex>`: its hex here).
pub enum Version {
    Tag(String),
    Digest(String),
}

impl Version {
    /// As a registry's URLs and the names spell it: the tag, or
    /// `sha256:<hex>`.
    pub fn spelled(&self) -> String {
        match self {
            Version::Tag(tag) => tag.clone(),
            Version::Digest(hex) => format!("sha256:{hex}"),
        }
    }
}

impl Reference {
    pub fn parse(reference: &str) -> Result<Reference, Box<dyn Error>> {
        let (name, digest) = match reference.split_once('@') {
            Some((name, digest)) => (name, Some(digest)),
            None => (reference, None),
        };
        // A tag follows the last `:` after the last `/` (`localhost:5000/x`'s
        // is a port); beside a digest (`name:tag@digest`) it is dropped, as
        // docker's.
        let tagged = name.rsplit_once(':').filter(|(_, tag)| !tag.contains('/'));
        let (name, tag) = tagged.unwrap_or((name, "latest"));
        let version = digest.unwrap_or(tag);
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
    pub fn qualified(&self) -> String {
        let at = match self.version {
            Version::Tag(_) => ':',
            Version::Digest(_) => '@',
        };
        format!("{}/{}{at}{}", self.registry, self.repository, self.version.spelled())
    }
}

pub const DOCKER_HUB: &str = "docker.io";

#[cfg(test)]
mod tests {
    use crate::image::qualified;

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
        // A tag beside a digest, as pinned FROMs have it: the digest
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
