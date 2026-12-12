//! The data directory (`data_dir`): images pulled with skopeo into one OCI
//! layout shared by all of them (the source of truth: compressed, layers
//! stored once), and our images flattened from them (a cache).
//!
//! ```text
//! oci/index.json          reference (as given, e.g. busybox:musl) -> manifest digest
//! oci/blobs/sha256/<hex>  manifests, configs, layers
//! images/<hex>            our image of manifest <hex>; delete to rebuild
//!                         (e.g. after the format changes)
//! ```

use crate::import;
use serde_json::Value;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{self, Command};

/// Where images live: one place whatever directory `wl` runs in, as docker's.
pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/share/worldline")
}

/// What Docker sets when an image doesn't.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Fetch `reference` (e.g. `busybox:musl`, or pinned: `busybox@sha256:...`)
/// for this host's platform, and return its manifest digest.
pub fn pull(data: &Path, reference: &str) -> Result<String, Box<dyn Error>> {
    let oci = data.join("oci");
    fs::create_dir_all(&oci)?;
    // One pull at a time: skopeo rewrites the layout's index.json, so
    // pulls at once (every wl shares the store) lost each other's images.
    let lock = File::create(oci.join(".lock"))?;
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    eprintln!("wl: pulling {reference}");
    let mut skopeo = Command::new("skopeo");
    skopeo.arg("copy");
    // Its progress bars on a terminal; in a script, the line above.
    if !io::stderr().is_terminal() {
        skopeo.arg("-q");
    }
    let status = skopeo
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
    let blob = blob(digest.trim_start_matches("sha256:"))?;
    let config = &blob["config"];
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
        created: (blob["created"].as_str().and_then(unix_ns)).map_or(EARLIEST, |t| t.max(EARLIEST)),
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

/// Our image of `reference`: pulled and flattened on first use.
pub fn image(data: &Path, reference: &str) -> Result<PathBuf, Box<dyn Error>> {
    let hex = match resolve(data, reference)? {
        Some(hex) => hex,
        None => pull(data, reference)?,
    };
    flatten(data, &hex)
}

/// Flatten manifest `hex` into images/, unless already there.
pub fn flatten(data: &Path, hex: &str) -> Result<PathBuf, Box<dyn Error>> {
    let path = data.join("images").join(hex);
    if !path.exists() {
        eprintln!("wl: converting it to our image format (once per image)");
        // Written aside and renamed, so a partial image never stands in.
        fs::create_dir_all(data.join("images"))?;
        let tmp = path.with_extension(format!("tmp{}", process::id()));
        import(data, hex, BufWriter::new(File::create(&tmp)?))?;
        fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339() {
        assert_eq!(unix_ns("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_ns("2026-01-01T00:00:00Z"), Some(EARLIEST));
        let t = unix_ns("2026-08-15T06:00:59.266462882Z").unwrap();
        assert_eq!(t, 1_786_773_659_266_462_882);
        assert_eq!(
            unix_ns("2024-02-29T12:00:00.5Z"),
            Some(1_709_208_000_500_000_000)
        );
        assert_eq!(unix_ns("2026-08-15T06:00:59+02:00"), None);
    }
}
