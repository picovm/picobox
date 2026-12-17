//! What init's tool modes give the host (picobox-init/src/dump.rs and
//! load.rs), each a tar: `dump <path>` writes the path's files, for copies
//! out (`Env::download`, `Env::read`), and `dump --changed` what the run
//! changed as a layer, for a RUN's (`Env::changed`); `load <path>` reads
//! one on stdin, for copies in (`Env::upload`, `Env::write`), and
//! `Env::copy_to` is one into the other. A tar of a directory names it
//! `.`, what is in it by its names under it, and its entry again after
//! them; one of a file names it by its own name. Each is init's own
//! binary, so an image without a shell or tar takes them; what goes in is
//! a command's stdin, so the journal keeps it.

use super::Env;
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};

use picobox_abi::tar::{self, BLOCK, DIR, FILE, Head, LINK, SYMLINK, padding};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// Init's tool `args`, as a command.
fn tool(args: &[&str]) -> Vec<String> {
    let init = format!("/{}", picobox_abi::INIT_NAME);
    [init].into_iter().chain(args.iter().map(|s| s.to_string())).collect()
}

impl Env {
    /// What this environment's run changed (init's `dump --changed`): a
    /// layer's tar of each entry it changed and a whiteout for each name
    /// gone, to `out`.
    pub fn changed(&self, out: &mut File) -> Result<(), Box<dyn Error>> {
        let mut errors = Vec::new();
        let argv = tool(&["dump", "--changed"]);
        match self.exec("/", "", &argv, &[], 0, None, None, out, &mut errors)? {
            (0, ..) => Ok(()),
            (code, ..) => Err(failed("dump", code, &errors).into()),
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
        let at = self.load(path, Box::new(io::Cursor::new(packed.tar(true))))?;
        none_skipped(&packed.skipped)?;
        Ok(at)
    }

    /// `path` here (followed, if a symlink) into `other` at `dest`, as
    /// `upload` puts a host's there, a file by `path`'s last name; owners,
    /// modes, times and hard links as they are here, devices and fifos left
    /// out (init's `dump` here into its `load` there). `other`'s journal
    /// index after it.
    pub fn copy_to(&self, path: &str, other: &Env, dest: &str) -> Result<u64, Box<dyn Error>> {
        let (dumped, mut out) = io::pipe()?;
        let argv = tool(&["dump", path]);
        std::thread::scope(|s| {
            let dumping = s.spawn(move || {
                let mut err = Vec::new();
                let ran = self.exec("/", "0", &argv, &[], 0, None, None, &mut out, &mut err);
                drop(out); // the tar's end
                (ran, err)
            });
            let loaded = other.load(dest, Box::new(dumped)).map_err(|e| e.to_string());
            let (ran, err) = dumping.join().unwrap();
            // A dump that failed cut its tar short; a load that failed
            // stopped reading it, and so the dump.
            match (ran, loaded) {
                (Ok((code, ..)), _) if code != 0 => Err(failed("dump", code, &err).into()),
                (_, Err(why)) => Err(why.into()),
                (Err(e), _) => Err(e.into()),
                (Ok(_), Ok(at)) => Ok(at),
            }
        })
    }

    /// The environment's `path` copied out to the host's `local` (`dump
    /// <path>`, then `unpack`): a file as the file `local`, a directory's
    /// contents into the directory `local`, made if missing.
    pub fn download(&self, path: &str, local: &Path) -> Result<(), Box<dyn Error>> {
        let (tar, mut out) = io::pipe()?;
        let mut err = Vec::new();
        let argv = tool(&["dump", path]);
        std::thread::scope(|s| {
            let unpacking = s.spawn(|| unpack(tar, local).map_err(|e| e.to_string()));
            let ran = self.exec("/", "0", &argv, &[], 0, None, None, &mut out, &mut err);
            drop(out); // the tar's end, for `unpack`
            let unpacked = unpacking.join().unwrap();
            // A dump that failed cut its tar short; an unpack that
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
        let name = path.rsplit('/').next().unwrap();
        if name.is_empty() {
            return Err(format!("{path}: names no file").into());
        }
        let mtime = UNIX_EPOCH.elapsed().map_or(0, |since| since.as_secs());
        let head = Head { kind: FILE, mode: 0o644, mtime, ..Head::default() };
        let mut tar = Vec::new();
        append(&mut tar, head, name.as_bytes(), data);
        tar.extend([0; 2 * BLOCK]);
        self.load(path, Box::new(io::Cursor::new(tar)))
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
        let mut tar = &out[..];
        let Entry { head, .. } = next(&mut tar)?.ok_or("an empty dump")?;
        if head.kind != FILE {
            return Err(format!("{path}: not a file").into());
        }
        let mut data = Vec::new();
        tar.take(head.size).read_to_end(&mut data)?;
        Ok(data)
    }

    /// Init's `load` of the tar `input` at `path`: a directory's entries
    /// into the directory `path`, a file's one entry as `path` or, for a
    /// `path` that is a directory or ends in `/`, inside it. As root (as
    /// docker cp's), by its uid: an image may have no /etc/passwd. The
    /// journal's index after it.
    fn load(&self, path: &str, input: Box<dyn Read + Send>) -> Result<u64, Box<dyn Error>> {
        let argv = tool(&["load", path]);
        let mut err = Vec::new();
        let sink = &mut io::sink();
        match self.exec("/", "0", &argv, &[], 0, None, Some(input), sink, &mut err)? {
            (0, at, _) => Ok(at),
            (code, ..) => Err(failed("load", code, &err).into()),
        }
    }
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

/// An entry to `tar`: `head`, named `name`, and `data`, a symlink's or
/// hard link's target as its link.
fn append(tar: &mut Vec<u8>, head: Head, name: &[u8], data: &[u8]) {
    let (link, data) =
        if matches!(head.kind, SYMLINK | LINK) { (data, &[][..]) } else { (&[][..], data) };
    let head = Head { size: data.len() as u64, ..head };
    tar::put(&head, name, link, &mut |b| tar.extend(b));
    tar.extend(data);
    tar.resize(tar.len() + padding(head.size), 0);
}

/// The longest a tar's name or link may be, its NUL too (Linux's).
const PATH_MAX: u64 = 4096;

/// An entry read: its header, name and link; its data next in the tar.
struct Entry {
    head: Head,
    name: Vec<u8>,
    link: Vec<u8>,
}

/// The next entry in `tar` (a long name or link from its entry before);
/// none at the tar's end.
fn next(tar: &mut impl Read) -> io::Result<Option<Entry>> {
    let (mut name, mut link) = (None, None);
    loop {
        let mut block = [0; BLOCK];
        tar.read_exact(&mut block)?;
        if block == [0; BLOCK] {
            return Ok(None);
        }
        let head = Head::of(&block);
        let long = match head.kind {
            tar::LONG_NAME => &mut name,
            tar::LONG_LINK => &mut link,
            _ => {
                let name = name.unwrap_or_else(|| tar::name(&block).to_vec());
                let link = link.unwrap_or_else(|| tar::link(&block).to_vec());
                return Ok(Some(Entry { head, name, link }));
            }
        };
        if head.size > PATH_MAX {
            return Err(io::Error::other("a name past 4,096 bytes"));
        }
        let mut data = vec![0; head.size as usize + padding(head.size)];
        tar.read_exact(&mut data)?;
        *long = Some(tar::until_nul(&data).to_vec());
    }
}

/// A host's file or directory as the tar `upload` sends.
pub struct Packed {
    /// Each entry: its header, name, and data (a symlink's target).
    entries: Vec<(Head, Vec<u8>, Vec<u8>)>,
    /// What `pack` left out.
    skipped: Vec<String>,
}

impl Packed {
    /// `local` (followed, if a symlink): a directory as `.` and its entries
    /// by their names under it, a file by `local`'s own name.
    pub fn of(local: &Path) -> io::Result<Packed> {
        let own = local.file_name().unwrap_or_default().as_bytes().to_vec();
        let local = fs::canonicalize(local)?;
        let name = if local.is_dir() { b".".to_vec() } else { own };
        let mut packed = Packed { entries: Vec::new(), skipped: Vec::new() };
        packed.pack(&local, name)?;
        Ok(packed)
    }

    /// Its tar, each mtime 0 but `with_mtimes`: the same for the same
    /// files however checked out (a COPY's cache key); an error if it
    /// skipped any.
    pub fn key(&self) -> Result<Vec<u8>, Box<dyn Error>> {
        none_skipped(&self.skipped)?;
        Ok(self.tar(false))
    }

    fn tar(&self, with_mtimes: bool) -> Vec<u8> {
        let mut tar = Vec::new();
        for (head, name, data) in &self.entries {
            let mtime = if with_mtimes { head.mtime } else { 0 };
            append(&mut tar, Head { mtime, ..*head }, name, data);
        }
        tar.extend([0; 2 * BLOCK]);
        tar
    }

    /// The host's `local` as `name`: a directory as each of its entries
    /// by name, between two entries of its own (the last for its mtime,
    /// which what goes in changes); a symlink as a link; a hard link as a
    /// copy; a device, fifo or socket left out, its path in `skipped`.
    fn pack(&mut self, local: &Path, name: Vec<u8>) -> io::Result<()> {
        let meta = fs::symlink_metadata(local)?;
        let (mode, mtime) = (meta.mode() & 0o7777, meta.mtime().max(0) as u64);
        let head = |kind| Head { kind, mode, mtime, ..Head::default() };
        let kind = meta.file_type();
        if kind.is_dir() {
            self.entries.push((head(DIR), name.clone(), Vec::new()));
            let mut children = fs::read_dir(local)?.collect::<io::Result<Vec<_>>>()?;
            children.sort_by_key(|child| child.file_name());
            for child in children {
                let child_name = [&name[..], b"/", child.file_name().as_bytes()].concat();
                self.pack(&child.path(), child_name)?;
            }
            self.entries.push((head(DIR), name, Vec::new()));
        } else if kind.is_symlink() {
            let target = fs::read_link(local)?.into_os_string().into_vec();
            self.entries.push((head(SYMLINK), name, target));
        } else if kind.is_file() {
            self.entries.push((head(FILE), name, fs::read(local)?));
        } else {
            self.skipped.push(local.display().to_string());
        }
        Ok(())
    }
}

/// An error naming what a copy `skipped`, if anything.
fn none_skipped(skipped: &[String]) -> Result<(), Box<dyn Error>> {
    if skipped.is_empty() {
        return Ok(());
    }
    Err(format!("skipped, not a file, directory or symlink: {}", skipped.join(", ")).into())
}

/// Unpack `tar`, what `dump <path>` writes, as `dest`: a file as the file
/// `dest`, a directory's contents into the directory `dest` (made if
/// missing), each entry of its mode and mtime, owned by this process's
/// user. A directory's mode is set once all in it is written, so one
/// without write permission is filled first. A device or fifo is skipped,
/// an error naming it once the rest is written. Nothing goes outside
/// `dest`: a name with `..`, or through a symlink, fails.
pub(crate) fn unpack(tar: impl Read, dest: &Path) -> Result<(), Box<dyn Error>> {
    let mut tar = BufReader::new(tar);
    let (mut dirs, mut skipped) = (Vec::new(), Vec::new());
    // Whether it is a directory's tar, from its first entry.
    let mut dir_tar = None;
    while let Some(Entry { head, name, link }) = next(&mut tar)? {
        let path = Path::new(OsStr::from_bytes(&name));
        let mode = fs::Permissions::from_mode(head.mode & 0o7777);
        let mtime = UNIX_EPOCH.checked_add(Duration::from_secs(head.mtime));
        let mtime = mtime.ok_or("an mtime out of range")?;
        let is_dir_tar = *dir_tar.get_or_insert(head.kind == DIR && name == b".");
        // In a file's tar, each entry is `dest`.
        let target = place(dest, if is_dir_tar { path } else { Path::new("") })?;
        let link = Path::new(OsStr::from_bytes(&link));
        let mut data = (&mut tar).take(head.size);
        match head.kind {
            DIR => {
                match fs::create_dir(&target) {
                    Ok(()) => {}
                    Err(e)
                        if e.kind() == io::ErrorKind::AlreadyExists && is_dir_itself(&target) => {}
                    Err(e) => return Err(e.into()),
                }
                dirs.push((target, mode, mtime));
            }
            FILE => {
                let mut file = File::create(&target)?;
                io::copy(&mut data, &mut file)?;
                file.set_permissions(mode)?;
                file.set_modified(mtime)?;
            }
            SYMLINK => std::os::unix::fs::symlink(link, &target)?,
            LINK => fs::hard_link(place(dest, link)?, &target)?,
            _ => skipped.push(path.display().to_string()),
        }
        // What of its data is left (any but a file's, which a guest's tar
        // may still have), and its padding; a file cut short ends here.
        io::copy(&mut data, &mut io::sink())?;
        tar.read_exact(&mut [0; BLOCK][..padding(head.size)])?;
    }
    for (dir, mode, mtime) in dirs.into_iter().rev() {
        File::open(&dir)?.set_modified(mtime)?;
        fs::set_permissions(dir, mode)?;
    }
    none_skipped(&skipped)
}

/// Whether `path` is a directory itself, not a symlink to one.
fn is_dir_itself(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Where a directory's tar's entry `name` goes, `base` standing for the
/// directory: an error if it has `..` or a root, or passes through a
/// symlink (one an earlier entry made).
fn place(base: &Path, name: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let outside = || format!("{}: not under {}", name.display(), base.display());
    let mut target = base.to_owned();
    for part in name.components() {
        // `base` too: an entry for the directory itself may be a symlink.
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

/// `unpack` of fixtures, tars as `dump <path>` writes them.
#[cfg(test)]
mod tests {
    use super::*;
    use picobox_abi::tar::{CHAR as Char, DIR as Directory, FIFO as Fifo};
    use picobox_abi::tar::{FILE as Regular, LINK as Link, SYMLINK as Symlink};

    /// A tar of `entries`: a name (as given, `..` too), its kind, and its
    /// data (a file's bytes, a link's target); a directory 0555, all else
    /// 0644, each of mtime 1000.
    fn tar(entries: &[(&str, u8, &str)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for &(name, kind, data) in entries {
            let mode = if kind == Directory { 0o555 } else { 0o644 };
            let head = Head { kind, mode, mtime: 1000, ..Head::default() };
            append(&mut tar, head, name.as_bytes(), data.as_bytes());
        }
        tar.extend([0; 2 * BLOCK]);
        tar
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
        let hosts = tar(&[("hosts", Regular, "127.0.0.1\n")]);
        unpack(&hosts[..], &dir.join("copy")).unwrap();
        fs::write(dir.join("there"), "longer than the file").unwrap();
        unpack(&hosts[..], &dir.join("there")).unwrap();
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
        let tree = tar(&[
            (".", Directory, ""),
            ("f", Regular, "f"),
            ("s", Directory, ""),
            ("s/g", Regular, "g"),
            ("s", Directory, ""),
            ("l", Symlink, "s/g"),
            ("h", Link, "f"),
            (".", Directory, ""),
        ]);
        fs::create_dir(dir.join("there")).unwrap();
        fs::write(dir.join("there/kept"), "kept").unwrap();
        unpack(&tree[..], &dir.join("new")).unwrap();
        unpack(&tree[..], &dir.join("there")).unwrap();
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

    /// A device or fifo is skipped (its data too, which no dump writes but a
    /// guest's tar may have), the error naming it, the rest written.
    #[test]
    fn devices_and_fifos_skipped() {
        let dir = scratch("skipped");
        let tree = tar(&[
            (".", Directory, ""),
            ("p", Fifo, "data"),
            ("f", Regular, "f"),
            ("null", Char, ""),
        ]);
        let why = unpack(&tree[..], &dir.join("d")).unwrap_err().to_string();
        assert!(why.ends_with(": p, null"), "{why}");
        assert_eq!(read(dir.join("d/f")), "f");
        assert!(!dir.join("d/p").exists() && !dir.join("d/null").exists());
        remove(&dir);
    }

    /// Nothing goes outside the destination: not through a symlink the
    /// tar made, nor by `..` or a root, nor by a file's second entry.
    #[test]
    fn nothing_outside_the_destination() {
        let dir = scratch("outside");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        let out = outside.to_str().unwrap();
        let through = tar(&[(".", Directory, ""), ("l", Symlink, out), ("l/x", Regular, "x")]);
        assert!(unpack(&through[..], &dir.join("a")).is_err());
        let itself = tar(&[("d", Symlink, out), ("x", Regular, "x")]);
        assert!(unpack(&itself[..], &dir.join("e")).is_err());
        let over = tar(&[(".", Directory, ""), ("l", Symlink, out), ("l", Directory, "")]);
        assert!(unpack(&over[..], &dir.join("f")).is_err());
        let mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o7777;
        assert_ne!(mode, 0o555, "a directory entry over a symlink chmods its target");
        let linked = tar(&[(".", Directory, ""), ("h", Link, "../outside/x")]);
        assert!(unpack(&linked[..], &dir.join("g")).is_err());
        let up = tar(&[(".", Directory, ""), ("../outside/x", Regular, "")]);
        assert!(unpack(&up[..], &dir.join("b")).is_err());
        let rooted = tar(&[(".", Directory, ""), (&format!("{out}/x"), Regular, "x")]);
        assert!(unpack(&rooted[..], &dir.join("c")).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        remove(&dir);
    }
}
