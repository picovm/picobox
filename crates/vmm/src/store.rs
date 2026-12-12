//! The data directory, `data/`: images pulled with skopeo into one OCI
//! layout shared by all of them (the source of truth: compressed, layers
//! stored once), and our images flattened from them (a cache).
//!
//! ```text
//! data/oci/index.json          reference (as given, e.g. busybox:musl) -> manifest digest
//! data/oci/blobs/sha256/<hex>  manifests, configs, layers
//! data/images/<hex>            our image of manifest <hex>; delete to rebuild
//! ```

use crate::import;
use serde_json::Value;
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command};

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
fn resolve(data: &Path, reference: &str) -> Result<Option<String>, Box<dyn Error>> {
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
        let mut out = BufWriter::new(File::create(&tmp)?);
        import(&data.join("oci"), hex)?.write_to(&mut out)?;
        out.flush()?;
        fs::rename(&tmp, &path)?;
    }
    Ok(path)
}
