//! The data directory, `data/`: images pulled with skopeo into one OCI
//! layout shared by all of them (the source of truth: compressed, layers
//! stored once), and our images flattened from them (a cache).
//!
//! ```text
//! data/oci/index.json          reference (as given, e.g. busybox:musl) -> manifest digest
//! data/oci/blobs/sha256/<hex>  manifests, configs, layers
//! data/images/<hex>            our image of manifest <hex>; delete to rebuild
//!                              (e.g. after the format changes)
//! ```

use crate::import;
use serde_json::Value;
use std::error::Error;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

/// What Docker sets when an image doesn't.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Fetch `reference` (e.g. `busybox:musl`, or pinned: `busybox@sha256:...`)
/// for this host's platform, and return its manifest digest.
pub fn pull(data: &Path, reference: &str) -> Result<String, Box<dyn Error>> {
    let oci = data.join("oci");
    fs::create_dir_all(&oci)?;
    let status = Command::new("skopeo")
        .args(["copy", "-q"])
        .arg(format!("docker://{reference}"))
        .arg(format!("oci:{}:{reference}", oci.display()))
        .status()
        .map_err(|e| format!("skopeo: {e} (run ./setup.sh)"))?;
    if !status.success() {
        return Err(format!("skopeo failed to pull {reference}").into());
    }
    resolve(data, reference)?.ok_or_else(|| format!("{reference} missing after pull").into())
}

/// The manifest digest of `reference`, if pulled.
pub fn resolve(data: &Path, reference: &str) -> Result<Option<String>, Box<dyn Error>> {
    let index = data.join("oci/index.json");
    if !index.exists() {
        return Ok(None);
    }
    let index: Value = serde_json::from_slice(&fs::read(index)?)?;
    let manifests = index["manifests"].as_array().ok_or("bad index.json")?;
    Ok(manifests
        .iter()
        .find(|m| m["annotations"]["org.opencontainers.image.ref.name"] == reference)
        .and_then(|m| m["digest"].as_str()?.strip_prefix("sha256:"))
        .map(String::from))
}

/// How an image says to start it (the OCI image config).
pub struct Config {
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
}

impl Config {
    /// The command to run, as `docker run [--entrypoint E] IMAGE [ARGS]`
    /// decides it: the entrypoint, then the arguments or else the image's
    /// command (which an `--entrypoint` drops).
    pub fn argv(&self, args: &[&str], entrypoint: Option<&str>) -> Vec<String> {
        let mut argv = match entrypoint {
            Some(e) => vec![e.to_owned()],
            None => self.entrypoint.clone(),
        };
        match (args.is_empty(), entrypoint) {
            (false, _) => argv.extend(args.iter().map(|a| a.to_string())),
            (true, None) => argv.extend(self.cmd.iter().cloned()),
            (true, Some(_)) => {}
        }
        argv
    }
}

/// The config of `reference`, which must have been pulled. Docker's
/// defaults fill in what it leaves out: PATH, HOME, and `/`.
pub fn config(data: &Path, reference: &str) -> Result<Config, Box<dyn Error>> {
    let hex = resolve(data, reference)?.ok_or_else(|| format!("{reference} not pulled"))?;
    let blob = |hex: &str| -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_slice(&fs::read(
            data.join("oci/blobs/sha256").join(hex),
        )?)?)
    };
    let manifest = blob(&hex)?;
    let digest = manifest["config"]["digest"]
        .as_str()
        .ok_or("manifest without a config")?;
    let config = &blob(digest.trim_start_matches("sha256:"))?["config"];
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| Some(s.as_str()?.to_owned()))
            .collect()
    };
    let mut env = strings(&config["Env"]);
    for (name, default) in [("PATH", DEFAULT_PATH), ("HOME", "/root")] {
        if !env.iter().any(|e| e.starts_with(&format!("{name}="))) {
            env.push(format!("{name}={default}"));
        }
    }
    let cwd = config["WorkingDir"]
        .as_str()
        .filter(|d| !d.is_empty())
        .unwrap_or("/");
    Ok(Config {
        entrypoint: strings(&config["Entrypoint"]),
        cmd: strings(&config["Cmd"]),
        env,
        cwd: cwd.into(),
    })
}

/// Our image of `reference`: pulled and flattened on first use.
pub fn image(data: &Path, reference: &str) -> Result<PathBuf, Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    flatten(data, &hex)
}

/// Flatten manifest `hex` into data/images/, unless already there.
pub fn flatten(data: &Path, hex: &str) -> Result<PathBuf, Box<dyn Error>> {
    let path = data.join("images").join(hex);
    if !path.exists() {
        // Written aside and renamed, so a partial image never stands in.
        fs::create_dir_all(data.join("images"))?;
        let tmp = path.with_extension(format!("tmp{}", process::id()));
        import(data, hex, BufWriter::new(File::create(&tmp)?))?;
        fs::rename(&tmp, &path)?;
    }
    Ok(path)
}
