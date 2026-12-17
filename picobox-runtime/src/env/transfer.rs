//! What init's tool modes give the host (picobox-init/src/dump.rs and
//! load.rs): `dump [--changed] <path>` writes the path's files to stdout
//! as the file stream (`picobox_abi::init::Head`), for a RUN's layer
//! (`Env::changed`) and copies out (`Env::download`); `cat
//! <path>` writes one file's bytes (`Env::read`); `load <dir>` reads a
//! stream on stdin, for copies in (`Env::upload`, `Env::write`). Each is
//! init's own binary, so an image without a shell or tar takes them; what
//! goes in is a command's stdin, so the journal keeps it.

use super::Env;
use picobox_abi::init::*;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// Init's tool `args`, as a command.
fn tool(args: &[&str]) -> Vec<String> {
    let init = format!("/{}", picobox_abi::init::INIT_NAME);
    [init].into_iter().chain(args.iter().map(|s| s.to_string())).collect()
}

impl Env {
    /// What this environment's run changed (init's `dump --changed /`): the
    /// file stream of each entry it changed, to `out`, and its listing (on
    /// stderr: each changed directory's names), once the dump has ended well.
    pub fn changed(&self, out: &mut File) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut listing = Vec::new();
        let argv = tool(&["dump", "--changed", "/"]);
        match self.exec("/", "", &argv, &[], 0, None, None, out, &mut listing)? {
            (0, ..) => Ok(listing),
            (code, ..) => Err(failed("dump", code, &listing).into()),
        }
    }

    /// The host's `local` into the environment at `path`, owned by root
    /// (`pack`, then `load`: the kernel resolves `path`, through the
    /// environment's symlinks): a directory's contents into the directory
    /// `path`, made if missing; a file as the file `path`, or inside it by
    /// `local`'s own name if `path` is a directory or ends in `/`.
    /// Modes and mtimes are the host's; a hard link arrives as a copy; a
    /// device, fifo or socket is skipped, an error naming it once the rest
    /// is in. The journal's index after it.
    pub fn upload(&self, packed: Packed, path: &str) -> Result<u64, Box<dyn Error>> {
        let at = self.load(path, packed.is_dir, ended(packed.stream))?;
        none_skipped(&packed.skipped)?;
        Ok(at)
    }

    /// `path` here (followed, if a symlink) into `other` at `dest`, as
    /// `upload` puts a host's there, a file by `path`'s last name; owners,
    /// modes, times and hard links as they are here, devices and fifos left
    /// out (init's `dump`, its stream `retarget`ed as it comes, then
    /// `load`). `other`'s journal index after it.
    pub fn copy_to(&self, path: &str, other: &Env, dest: &str) -> Result<u64, Box<dyn Error>> {
        let (dumped, mut out) = io::pipe()?;
        let (input, to_load) = io::pipe()?;
        let argv = tool(&["dump", path]);
        std::thread::scope(|s| {
            let dumping = s.spawn(move || {
                let mut err = Vec::new();
                let ran = self.exec("/", "0", &argv, &[], 0, None, None, &mut out, &mut err);
                drop(out); // the stream's end
                (ran, err)
            });
            let mut dumped = BufReader::new(dumped);
            // The dump's first entry is `path` itself: a directory's
            // contents go into `dest`, a file to or into it.
            let first = read_entry(&mut dumped);
            let is_dir = matches!(&first, Ok(Some(top)) if top.head.kind == DIR);
            let loading = s.spawn(move || {
                other.load(dest, is_dir, Box::new(input)).map_err(|e| e.to_string())
            });
            let mut to_load = BufWriter::new(to_load);
            let top = path.trim_start_matches('/').as_bytes();
            let wrote = first.and_then(|first| retarget(first, &mut dumped, top, &mut to_load));
            // Their ends, so a side still writing or reading fails, not waits.
            drop((dumped, to_load));
            let loaded = loading.join().unwrap();
            let (ran, err) = dumping.join().unwrap();
            // A dump that failed cut its stream short; a load that failed
            // stopped reading it, and so the rewriting and then the dump.
            match (ran, loaded) {
                (Ok((code, ..)), _) if code != 0 => Err(failed("dump", code, &err).into()),
                (_, Err(why)) => Err(why.into()),
                (Err(e), _) => Err(e.into()),
                (Ok(_), Ok(at)) => wrote.map(|()| at).map_err(Box::from),
            }
        })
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

    /// `data` as the file `path` in the environment, replacing what is
    /// there (written through a symlink, as `upload`), root's, 0644, its
    /// mtime now: `upload` of bytes, no host file. The journal's index
    /// after it.
    pub fn write(&self, path: &str, data: &[u8]) -> Result<u64, Box<dyn Error>> {
        let (_, name) = dir_and_name(path);
        if name.is_empty() {
            return Err(format!("{path}: names no file").into());
        }
        let now = UNIX_EPOCH.elapsed().map_or(0, |since| since.as_secs());
        let mut stream = Vec::new();
        put(&mut stream, FILE, 0o644, now, name.as_bytes(), data);
        self.load(path, false, ended(stream))
    }

    /// The bytes of the environment's file `path`, a symlink followed:
    /// `download` to memory (`dump <path>`), as many bytes as its size
    /// says: none of /proc's or /sys's, which are refused.
    pub fn read(&self, path: &str) -> Result<Vec<u8>, Box<dyn Error>> {
        // The kernel's files say no size: refused, not read as empty.
        if ["/proc/", "/sys/"].iter().any(|kernel| path.starts_with(kernel)) {
            return Err(format!("{path}: the kernel's, read it with the image's cat").into());
        }
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let argv = tool(&["dump", path]);
        match self.exec("/", "0", &argv, &[], 0, None, None, &mut out, &mut err)? {
            (0, ..) => {}
            (code, ..) => return Err(failed("dump", code, &err).into()),
        }
        let mut dumped = &out[..];
        match read_entry(&mut dumped)? {
            Some(Entry { head, .. }) if head.kind == FILE => Ok(bytes(&mut dumped, head.len)?),
            _ => Err(format!("{path}: not a file").into()),
        }
    }

    /// Init's `load` of the stream `input` at `path`: a directory's
    /// entries into the directory `path`, a file's one entry as `path`
    /// (`load <dir> <name>`) or, for a `path` ending in `/`, inside it.
    /// As root (as docker cp's), by its uid: an image may have no
    /// /etc/passwd. The journal's index after it.
    fn load(
        &self,
        path: &str,
        is_dir: bool,
        input: Box<dyn Read + Send>,
    ) -> Result<u64, Box<dyn Error>> {
        let (dir, name) = if is_dir { (path, "") } else { dir_and_name(path) };
        let argv = match name {
            "" => tool(&["load", dir]),
            name => tool(&["load", dir, name]),
        };
        let mut err = Vec::new();
        let sink = &mut io::sink();
        match self.exec("/", "0", &argv, &[], 0, None, Some(input), sink, &mut err)? {
            (0, at, _) => Ok(at),
            (code, ..) => Err(failed("load", code, &err).into()),
        }
    }
}

/// `stream` with its end, as `load` reads it.
fn ended(mut stream: Vec<u8>) -> Box<dyn Read + Send> {
    stream.extend([END; ENTRY]);
    Box::new(io::Cursor::new(stream))
}

/// `dump <top>`'s entries, `first` the first, to `to` as `load` takes
/// them at the destination: each path made relative to `top`, a hard
/// link's first name too, the top a file's own name (a directory's left
/// out); devices and fifos left out; each directory again last, for the
/// mtime what went in changed; then the stream's end.
fn retarget(
    first: Option<Entry>,
    dumped: &mut impl Read,
    top: &[u8],
    to: &mut impl Write,
) -> io::Result<()> {
    let own = top.rsplit(|&b| b == b'/').next().unwrap_or_default();
    let under = |path: &[u8]| path[top.len() + 1..].to_vec();
    let mut dirs = Vec::new();
    let mut next = first;
    while let Some(Entry { head, path }) = next {
        let data = bytes(dumped, head.len)?;
        next = read_entry(dumped)?;
        let path = path.as_os_str().as_bytes();
        let name = match head.kind {
            OTHER => continue,
            DIR if path == top => continue,
            _ if path == top => own.to_vec(),
            _ => under(path),
        };
        let data = if head.kind == LINK { under(&data) } else { data };
        let head = Head { path_len: name.len() as u32, len: data.len() as u64, ..head };
        let entry = [&head.bytes()[..], &name, &data].concat();
        if head.kind == DIR {
            dirs.extend(&entry);
        }
        to.write_all(&entry)?;
    }
    to.write_all(&dirs)?;
    to.write_all(&[END; ENTRY])?;
    to.flush()
}

/// A tool of init's that failed: its name, exit code and what it said,
/// and the guest's errno it ended on, if it said one (`<path>: errno
/// <e>`, its last words), which the binding raises as Python's OSError.
#[derive(Debug)]
pub struct Failed {
    pub why: String,
    pub errno: Option<i32>,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl Error for Failed {}

/// A tool's failure: its exit code and what it said.
fn failed(tool: &str, code: i32, stderr: &[u8]) -> Failed {
    let said = String::from_utf8_lossy(stderr);
    let said = said.trim_end();
    let errno = said.rsplit_once(": errno ").and_then(|(_, errno)| errno.parse().ok());
    Failed { why: format!("{tool} failed ({code}): {said}"), errno }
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

/// A host's file or directory as the stream `upload` sends.
pub struct Packed {
    stream: Vec<u8>,
    is_dir: bool,
    /// What `pack` left out.
    skipped: Vec<String>,
}

impl Packed {
    /// `local` (followed, if a symlink): a directory's entries by their
    /// names under it, a file by `local`'s own name.
    pub fn of(local: &Path) -> io::Result<Packed> {
        let own = local.file_name().unwrap_or_default().as_bytes().to_vec();
        let local = fs::canonicalize(local)?;
        let is_dir = local.is_dir();
        let name = if is_dir { &[][..] } else { &own[..] };
        let (mut stream, mut skipped) = (Vec::new(), Vec::new());
        pack(&local, name, &mut stream, &mut skipped)?;
        Ok(Packed { stream, is_dir, skipped })
    }

    /// Whether it is a directory, then its stream, each mtime 0: the same
    /// for the same files however checked out (a COPY's cache key); an
    /// error if it skipped any.
    pub fn key(&self) -> Result<Vec<u8>, Box<dyn Error>> {
        none_skipped(&self.skipped)?;
        let mut stream = [&[self.is_dir as u8][..], &self.stream].concat();
        let mut at = 1; // past the is_dir byte
        while at < stream.len() {
            let entry = &mut stream[at..at + ENTRY];
            let head_bytes: &[u8; ENTRY] = (&*entry).try_into().unwrap();
            let mut head = Head::of(head_bytes);
            head.mtime = 0;
            entry.copy_from_slice(&head.bytes());
            at += ENTRY + head.path_len as usize + head.len as usize;
        }
        Ok(stream)
    }
}

/// An entry to `stream`, root's (load makes each its runner's).
pub fn put(stream: &mut Vec<u8>, kind: u8, mode: u32, mtime: u64, path: &[u8], data: &[u8]) {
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
fn none_skipped(skipped: &[String]) -> Result<(), Box<dyn Error>> {
    if skipped.is_empty() {
        return Ok(());
    }
    Err(format!("skipped, not a file, directory or symlink: {}", skipped.join(", ")).into())
}

/// Unpack `stream`, what `dump <path>` writes, as `dest`: a file as the
/// file `dest`, a directory's contents into the directory `dest` (made if
/// missing), each entry of its mode and mtime, owned by this process's
/// user. A directory's mode is set once all in it is written, so one
/// without write permission is filled first. A device or fifo is skipped,
/// an error naming it once the rest is written. Nothing goes outside
/// `dest`: a path not under `path`, with `..`, or through a symlink fails.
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
    none_skipped(&skipped)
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
