//! What init's tool modes give the host (picobox-init/src/dump.rs and
//! load.rs): `dump [--changed] <path>` writes the path's files to stdout
//! as the file stream (`picobox_init::Head`), for an image of an
//! environment's changes (`Env::image`, `pbox image`; a RUN's layer, `pbox
//! build`'s, by `Env::changes_then_stop`) and a copy of its files out
//! (`Env::read`, `Env::download`, `pbox cp`); `load <dir>` reads one on
//! stdin, for files in (`Env::write`, `Env::upload`). Each is init's own
//! binary, so an image without a shell, cat or tar takes them; what goes
//! in is a command's stdin, so the journal keeps it.

use super::Env;
use super::list::listed;
use crate::oci::{self, blob};
use crate::store;
use picobox_init::*;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Init's tool `args`, as a command.
fn tool(args: &[&str]) -> Vec<String> {
    ["/pbox-init"].iter().chain(args).map(|s| s.to_string()).collect()
}

impl Env {
    /// The data directory the environment is in (its socket is in `run/`).
    fn data(&self) -> &Path {
        self.socket.parent().and_then(Path::parent).expect("a socket in run/")
    }

    /// `pbox image`: name `reference` an image of the environment's files,
    /// its image with a layer of what its run changed (`oci::changes`, then
    /// `oci::layered`), read by `dump --changed /` in a branch, which ends
    /// after: the environment itself goes on untouched. Returns the new
    /// manifest's digest (hex).
    pub fn image(&self, reference: &str) -> Result<String, Box<dyn Error>> {
        let data = self.data();
        let record = listed(&self.socket.with_extension("json"));
        let image = record.ok_or_else(|| format!("{}: no record", self.name()))?.image;
        // A replay's or a restore's is its digest (`Listing::image`).
        let base = match image.strip_prefix("sha256:") {
            Some(hex) => hex.to_owned(),
            None => oci::resolve(data, &image)?.ok_or_else(|| format!("{image}: not pulled"))?,
        };
        let reference = oci::qualified(reference)?;
        let copy = self.branch()?;
        let layer = copy.changes_then_stop(&base)?;
        oci::layered(data, &base, &reference, layer)
    }

    /// What this environment's run changed, as a layer over manifest `base`
    /// (`oci::changes` of `dump --changed /` run here: its stream, and its
    /// listing on stderr, once the dump has ended well), then the
    /// environment stopped.
    pub(crate) fn changes_then_stop(&self, base: &str) -> Result<(String, u64), Box<dyn Error>> {
        let data = self.data();
        let aside = store::aside(&blob(data, "dump"));
        let mut listing = Vec::new();
        let argv = tool(&["dump", "--changed", "/"]);
        let ran = File::create(&aside).and_then(|mut out| {
            self.exec("/", "", &argv, &[], 0, None, None, &mut out, &mut listing)
        });
        let layer = |stream| oci::changes(data, base, stream, &listing);
        let made = match ran {
            Ok((0, ..)) => File::open(&aside).map_err(Box::from).and_then(layer),
            Ok((code, ..)) => Err(failed("dump", code, &listing).into()),
            Err(e) => Err(e.into()),
        };
        let _ = fs::remove_file(&aside);
        let stopped = self.stop();
        let made = made?;
        stopped?;
        Ok(made)
    }

    /// The bytes of the environment's file `path` (`dump <path>`'s one
    /// entry, which must be a file).
    pub fn read(&self, path: &str) -> Result<Vec<u8>, Box<dyn Error>> {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        match self.exec("/", "0", &tool(&["dump", path]), &[], 0, None, None, &mut out, &mut err)? {
            (0, ..) => {}
            (code, ..) => return Err(failed("dump", code, &err).into()),
        }
        let mut stream = &out[..];
        match read_entry(&mut stream)? {
            Some(Entry { head, .. }) if head.kind == FILE => Ok(bytes(&mut stream, head.len)?),
            _ => Err(format!("{path}: not a file").into()),
        }
    }

    /// `data` as the environment's file `path`, of `mode`, owned by `user`
    /// (as `exec`'s; empty, root), its directory made if missing (`load`).
    pub fn write(
        &self,
        path: &str,
        data: &[u8],
        mode: u32,
        user: &str,
    ) -> Result<(), Box<dyn Error>> {
        let (dir, name) = dir_and_name(path);
        let mut stream = Vec::new();
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        put(&mut stream, FILE, mode, now, name.as_bytes(), data);
        self.load(dir, user, stream)
    }

    /// The host's `local` into the environment at `path`, owned by `user`
    /// (as `write`'s): a file as the file `path`, a directory's contents
    /// into the directory `path`, made if missing (`pack`, then `load`).
    /// Modes and mtimes are the host's; a hard link arrives as a copy; a
    /// device, fifo or socket is skipped, an error naming it once the rest
    /// is in.
    pub fn upload(&self, local: &Path, path: &str, user: &str) -> Result<(), Box<dyn Error>> {
        // `local` itself followed, if a symlink: what it names is copied.
        let local = fs::canonicalize(local)?;
        let (dir, name) = if local.is_dir() { (path, "") } else { dir_and_name(path) };
        let mut stream = Vec::new();
        let mut skipped = Vec::new();
        pack(&local, name.as_bytes(), &mut stream, &mut skipped)?;
        self.load(dir, user, stream)?;
        none_skipped(skipped)
    }

    /// The environment's `path` copied out to the host's `local` (`dump
    /// <path>`, then `unpack`): a file as the file `local`, a directory's
    /// contents into the directory `local`, made if missing.
    pub fn download(&self, path: &str, local: &Path) -> Result<(), Box<dyn Error>> {
        let (stream, mut out) = io::pipe()?;
        let mut err = Vec::new();
        let argv = tool(&["dump", path]);
        std::thread::scope(|s| {
            let unpacking = s.spawn(|| unpack(stream, path, local).map_err(|e| e.to_string()));
            let ran = self.exec("/", "0", &argv, &[], 0, None, None, &mut out, &mut err);
            drop(out); // the stream's end, for `unpack`
            let unpacked = unpacking.join().unwrap();
            // A dump that failed cut its stream short; an unpack that
            // failed stopped reading it, so the exec's output found no reader.
            match (ran, unpacked) {
                (Ok((0, ..)), unpacked) => Ok(unpacked?),
                (Ok((code, ..)), _) => Err(failed("dump", code, &err).into()),
                (Err(_), Err(why)) => Err(why.into()),
                (Err(e), Ok(())) => Err(e.into()),
            }
        })
    }

    /// Init's `load <dir>` of `stream` (its end added) as `user` (or root).
    fn load(&self, dir: &str, user: &str, mut stream: Vec<u8>) -> Result<(), Box<dyn Error>> {
        stream.extend([END; ENTRY]);
        let input = Box::new(io::Cursor::new(stream));
        let argv = tool(&["load", dir]);
        let mut err = Vec::new();
        let sink = &mut io::sink();
        // Root (as docker cp's) unless named, by its uid: an image may have no /etc/passwd.
        let user = if user.is_empty() { "0" } else { user };
        match self.exec("/", user, &argv, &[], 0, None, Some(input), sink, &mut err)? {
            (0, ..) => Ok(()),
            (code, ..) => Err(failed("load", code, &err).into()),
        }
    }
}

/// A tool's failure: its exit code and what it said.
fn failed(tool: &str, code: i32, stderr: &[u8]) -> String {
    format!("{tool} failed ({code}): {}", String::from_utf8_lossy(stderr).trim_end())
}

/// `path`'s directory (`/` for none) and its last name.
fn dir_and_name(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((dir, name)) => (dir, name),
        None => ("/", path),
    }
}

/// An entry of the file stream: its head and its path; its data follows.
pub struct Entry {
    pub head: Head,
    pub path: PathBuf,
}

/// `stream`'s next entry, or None at its end.
pub fn read_entry(stream: &mut impl Read) -> io::Result<Option<Entry>> {
    let mut head = [0; ENTRY];
    stream.read_exact(&mut head)?;
    let head = Head::of(&head);
    if head.kind == END {
        return Ok(None);
    }
    let path = bytes(stream, head.path_len.into())?;
    Ok(Some(Entry { head, path: OsString::from_vec(path).into() }))
}

/// `stream`'s next `len` bytes (read as they come: the guest says `len`).
pub fn bytes(stream: &mut impl Read, len: u64) -> io::Result<Vec<u8>> {
    let mut got = Vec::new();
    stream.take(len).read_to_end(&mut got)?;
    if got.len() as u64 != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(got)
}

/// An entry to `stream`, root's (load makes each its runner's).
pub(crate) fn put(stream: &mut Vec<u8>, kind: u8, mode: u32, mtime: u64, path: &[u8], data: &[u8]) {
    let (path_len, len) = (path.len() as u32, data.len() as u64);
    stream.extend(Head { kind, mode, uid: 0, gid: 0, mtime, path_len, len }.bytes());
    stream.extend(path);
    stream.extend(data);
}

/// The host's `local` into `stream` as `path` (empty: the destination
/// itself, so a directory as its contents alone): a directory as each of
/// its entries by name, between two entries of its own (the last for its
/// mtime, which what goes in changes); a symlink as a link; a hard
/// link as a copy; a device, fifo or socket left out, its path in
/// `skipped`.
fn pack(
    local: &Path,
    path: &[u8],
    stream: &mut Vec<u8>,
    skipped: &mut Vec<String>,
) -> io::Result<()> {
    let meta = fs::symlink_metadata(local)?;
    let (mode, mtime) = (meta.mode() & 0o7777, meta.mtime().max(0) as u64);
    let kind = meta.file_type();
    if kind.is_dir() {
        let named = !path.is_empty();
        if named {
            put(stream, DIR, mode, mtime, path, b"");
        }
        let mut children = fs::read_dir(local)?.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|child| child.file_name());
        for child in children {
            let name = child.file_name();
            let child_path =
                if named { [path, b"/", name.as_bytes()].concat() } else { name.into_vec() };
            pack(&child.path(), &child_path, stream, skipped)?;
        }
        if named {
            put(stream, DIR, mode, mtime, path, b"");
        }
    } else if kind.is_symlink() {
        let target = fs::read_link(local)?;
        put(stream, SYMLINK, mode, mtime, path, target.as_os_str().as_bytes());
    } else if kind.is_file() {
        put(stream, FILE, mode, mtime, path, &fs::read(local)?);
    } else {
        skipped.push(local.display().to_string());
    }
    Ok(())
}

/// An error naming what a copy `skipped`, if anything.
fn none_skipped(skipped: Vec<String>) -> Result<(), Box<dyn Error>> {
    if skipped.is_empty() {
        return Ok(());
    }
    Err(format!("skipped, not a file, directory or symlink: {}", skipped.join(", ")).into())
}

/// Unpack `stream`, what `dump <path>` writes (its entries named from
/// `/`), as `dest`: a file as the file `dest`, a directory's contents into
/// the directory `dest` (made if missing), each entry of its mode and
/// mtime (a symlink's but its own), owned by this process's user. A
/// directory's mode is set once all in it is written, so one without
/// write permission is filled first. A device or fifo is skipped, an
/// error naming it once the rest is written. Nothing goes outside
/// `dest`: a path not under `path`, with `..`, or through a symlink the
/// stream made fails.
pub(crate) fn unpack(stream: impl Read, path: &str, dest: &Path) -> Result<(), Box<dyn Error>> {
    let source = Path::new(path.trim_start_matches('/'));
    let mut stream = BufReader::new(stream);
    let mut dirs = Vec::new();
    let mut skipped = Vec::new();
    while let Some(Entry { head, path }) = read_entry(&mut stream)? {
        let target = place(dest, source, &path)?;
        let mtime = UNIX_EPOCH.checked_add(Duration::from_secs(head.mtime));
        let mtime = mtime.ok_or("an mtime out of range")?;
        let mode = fs::Permissions::from_mode(head.mode);
        match head.kind {
            DIR => {
                match fs::create_dir(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_dir(&target) => {}
                    Err(e) => return Err(e.into()),
                }
                dirs.push((target, mode, mtime));
            }
            FILE => {
                let mut file = File::create(&target)?;
                if io::copy(&mut (&mut stream).take(head.len), &mut file)? != head.len {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
                }
                file.set_permissions(mode)?;
                file.set_modified(mtime)?;
            }
            SYMLINK => {
                let to = OsString::from_vec(bytes(&mut stream, head.len)?);
                std::os::unix::fs::symlink(to, &target)?;
            }
            LINK => {
                let to = bytes(&mut stream, head.len)?;
                fs::hard_link(place(dest, source, Path::new(OsStr::from_bytes(&to)))?, &target)?;
            }
            _ => {
                bytes(&mut stream, head.len)?;
                skipped.push(path.display().to_string());
            }
        }
    }
    for (dir, mode, mtime) in dirs.into_iter().rev() {
        File::open(&dir)?.set_modified(mtime)?;
        fs::set_permissions(dir, mode)?;
    }
    none_skipped(skipped)
}

/// Whether `path` is a directory itself, not a symlink to one.
fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Where entry `path` (named from `/`) of a dump of `source` goes, `base`
/// standing for `source`: an error if it is not under `source`, has `..`,
/// or passes through a symlink (one an earlier entry made).
fn place(base: &Path, source: &Path, path: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let outside = || format!("{}: not under {}", path.display(), source.display());
    let rel = path.strip_prefix(source).map_err(|_| outside())?;
    let mut target = base.to_owned();
    for part in rel.components() {
        // `base` too: an entry for the source itself may be a symlink.
        if fs::symlink_metadata(&target).is_ok_and(|m| m.is_symlink()) {
            return Err(outside().into());
        }
        match part {
            Component::Normal(name) => target.push(name),
            Component::CurDir => {}
            _ => return Err(outside().into()),
        }
    }
    // Nor the entry's own: a file written there would follow it.
    if fs::symlink_metadata(&target).is_ok_and(|m| m.is_symlink()) {
        return Err(outside().into());
    }
    Ok(target)
}

/// `unpack` of fixtures, streams as `dump <path>` writes them.
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// A stream of `entries`: a path (from `/`), its kind, and its data (a
    /// file's bytes, a link's target); a directory 0555, all else 0644,
    /// each of mtime 1000.
    fn stream(entries: &[(&str, u8, &str)]) -> Vec<u8> {
        let mut stream = Vec::new();
        for &(path, kind, data) in entries {
            let mode = if kind == DIR { 0o555 } else { 0o644 };
            put(&mut stream, kind, mode, 1000, path.as_bytes(), data.as_bytes());
        }
        stream.extend([END; ENTRY]);
        stream
    }

    /// A directory of its own for one test.
    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pbox-cp-{test}-{}", std::process::id()));
        remove(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Remove `dir`, its directories made writable first (`unpack` made
    /// them 0555).
    fn remove(dir: &Path) {
        let _ = std::process::Command::new("chmod").args(["-R", "u+w"]).arg(dir).status();
        let _ = fs::remove_dir_all(dir);
    }

    fn read(path: impl AsRef<Path>) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// One file goes to a file: a new one, or one there, replaced; of its
    /// entry's mode and mtime.
    #[test]
    fn a_file_as_a_file() {
        let dir = scratch("file");
        let hosts = stream(&[("etc/hosts", FILE, "127.0.0.1\n")]);
        unpack(&hosts[..], "/etc/hosts", &dir.join("copy")).unwrap();
        fs::write(dir.join("there"), "longer than the file").unwrap();
        unpack(&hosts[..], "/etc/hosts", &dir.join("there")).unwrap();
        for name in ["copy", "there"] {
            assert_eq!(read(dir.join(name)), "127.0.0.1\n");
            let meta = fs::metadata(dir.join(name)).unwrap();
            assert_eq!((meta.mode() & 0o7777, meta.mtime()), (0o644, 1000));
        }
        remove(&dir);
    }

    /// A directory is its contents: in a new directory, or into one there
    /// (what it had kept); with its symlinks, its hard links (to the
    /// tree's own), and its modes and mtimes, one without write
    /// permission filled first.
    #[test]
    fn a_directory_as_its_contents() {
        let dir = scratch("tree");
        let tree = stream(&[
            ("d", DIR, ""),
            ("d/f", FILE, "f"),
            ("d/s", DIR, ""),
            ("d/s/g", FILE, "g"),
            ("d/l", SYMLINK, "s/g"),
            ("d/h", LINK, "d/f"),
        ]);
        fs::create_dir(dir.join("there")).unwrap();
        fs::write(dir.join("there/kept"), "kept").unwrap();
        unpack(&tree[..], "/d", &dir.join("new")).unwrap();
        unpack(&tree[..], "/d/", &dir.join("there")).unwrap();
        assert_eq!(read(dir.join("there/kept")), "kept");
        for at in [dir.join("new"), dir.join("there")] {
            assert_eq!(read(at.join("s/g")), "g");
            assert_eq!(read(at.join("l")), "g");
            assert_eq!(fs::read_link(at.join("l")).unwrap(), Path::new("s/g"));
            assert_eq!(
                fs::metadata(at.join("h")).unwrap().ino(),
                fs::metadata(at.join("f")).unwrap().ino()
            );
            let meta = fs::metadata(&at).unwrap();
            assert_eq!((meta.mode() & 0o7777, meta.mtime()), (0o555, 1000));
        }
        remove(&dir);
    }

    /// A device or fifo is skipped, the error naming it, the rest written.
    #[test]
    fn devices_and_fifos_skipped() {
        let dir = scratch("skipped");
        let tree = stream(&[
            ("d", DIR, ""),
            ("d/p", OTHER, ""),
            ("d/f", FILE, "f"),
            ("d/null", OTHER, ""),
        ]);
        let why = unpack(&tree[..], "/d", &dir.join("d")).unwrap_err().to_string();
        assert!(why.contains("d/p") && why.contains("d/null"), "{why}");
        assert_eq!(read(dir.join("d/f")), "f");
        assert!(!dir.join("d/p").exists() && !dir.join("d/null").exists());
        remove(&dir);
    }

    /// Nothing goes outside the destination: not through a symlink the
    /// stream made, nor by `..`, nor from outside the path dumped.
    #[test]
    fn nothing_outside_the_destination() {
        let dir = scratch("outside");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        let out = outside.to_str().unwrap();
        let through = stream(&[("d", DIR, ""), ("d/l", SYMLINK, out), ("d/l/x", FILE, "x")]);
        assert!(unpack(&through[..], "/d", &dir.join("a")).is_err());
        let itself = stream(&[("d", SYMLINK, out), ("d/x", FILE, "x")]);
        assert!(unpack(&itself[..], "/d", &dir.join("e")).is_err());
        let over = stream(&[("d", DIR, ""), ("d/l", SYMLINK, out), ("d/l", DIR, "")]);
        assert!(unpack(&over[..], "/d", &dir.join("f")).is_err());
        let mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o7777;
        assert_ne!(mode, 0o555, "a directory entry over a symlink chmods its target");
        let up = stream(&[("d", DIR, ""), ("d/../outside/x", FILE, "")]);
        assert!(unpack(&up[..], "/d", &dir.join("b")).is_err());
        let other = stream(&[("e/x", FILE, "x")]);
        assert!(unpack(&other[..], "/d", &dir.join("c")).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        remove(&dir);
    }
}
