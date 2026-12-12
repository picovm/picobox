//! The image config, read on the host and passed in the boot block.

use super::{blob, digest, sha256_hex};
use crate::{RAM_SIZE, Run};
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::path::Path;

/// What Docker sets when an image doesn't.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
