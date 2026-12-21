//! What init's tool modes give the host (picobox-init/src/dump.rs and
//! load.rs), each a tar: `dump <path>` writes the path's files, for copies
//! out (`Env::download`, `Env::read`), and `changes` what the run
//! changed as a layer, for a RUN's (`Env::changed`); `load <path>` reads
//! one on stdin, for copies in (`Env::upload`, `Env::write`), and
//! `Env::copy_to` is one into the other. A tar of a directory names it
//! `.`, what is in it by its names under it, and its entry again after
//! them; one of a file names it by its own name. Each is init's own
//! binary, so an image without a shell or tar takes them; what goes in is
//! a command's stdin, so the journal keeps it.

use super::{Env, ExecOptions, Exited};
use crate::Exec;
use picobox_abi::control::MOST_STDIN;
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tar::{Archive, Builder, EntryType, Header};

impl Env {
    /// What this environment's run changed (init's `changes`): a
    /// layer's tar of each entry it changed and a whiteout for each name
    /// gone, to `out`.
    pub fn changed(&self, out: &mut File) -> Result<(), Box<dyn Error>> {
        self.tool("", &["changes"], None, out).map(drop)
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
        let Packed { entries, skipped } = packed;
        let (tar, out) = io::pipe()?;
        // Made as it is sent, so no second copy of the files is held. A
        // `load` that fails stops reading, which ends this thread.
        let made = std::thread::Builder::new().spawn(move || write_tar(&entries, true, out))?;
        let at = self.load(path, Box::new(tar))?;
        // `load` may exit before it has read the tar's last block. Any
        // other error left the tar short, though the crate still ends it.
        match made.join().unwrap() {
            Err(e) if e.kind() != io::ErrorKind::BrokenPipe => return Err(e.into()),
            _ => {}
        }
        none_skipped(&skipped)?;
        Ok(at)
    }

    /// `path` here (followed, if a symlink) into `other` at `dest`, as
    /// `upload` puts a host's there, a file by `path`'s last name; owners,
    /// modes, times and hard links as they are here, devices and fifos left
    /// out (init's `dump` here into its `load` there). `other`'s journal
    /// index after it.
    pub fn copy_to(&self, path: &str, other: &Env, dest: &str) -> Result<u64, Box<dyn Error>> {
        self.dumped(path, |tar| other.load(dest, Box::new(tar)))
    }

    /// The environment's `path` copied out to the host's `local` (`dump
    /// <path>`, then `unpack`): a file as the file `local`, a directory's
    /// contents into the directory `local`, made if missing.
    pub fn download(&self, path: &str, local: &Path) -> Result<(), Box<dyn Error>> {
        self.dumped(path, |tar| unpack(tar, local))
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
        let head = header(EntryType::Regular, 0o644, mtime);
        let mut tar = Builder::new(Vec::new());
        append(&mut tar, head, name.as_bytes(), data)?;
        self.load(path, Box::new(io::Cursor::new(tar.into_inner()?)))
    }

    /// The bytes of the environment's file `path`, a symlink followed:
    /// `download` to memory (`dump <path>`), as many bytes as its size
    /// says: none of /proc's or /sys's, which are refused.
    pub fn read(&self, path: &str) -> Result<Vec<u8>, Box<dyn Error>> {
        // The kernel's files say no size: refused, not read as empty.
        if ["/proc/", "/sys/"].iter().any(|kernel| path.starts_with(kernel)) {
            return Err(format!("{path}: the kernel's, read it with the image's cat").into());
        }
        let mut out = Vec::new();
        self.tool("0", &["dump", path], None, &mut out)?;
        let mut tar = Archive::new(&out[..]);
        let mut file = tar.entries()?.next().ok_or("an empty dump")??;
        if !file.header().entry_type().is_file() {
            return Err(format!("{path}: not a file").into());
        }
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(data)
    }

    /// Init's `load` of the tar `input` at `path`: a directory's entries
    /// into the directory `path`, a file's one entry as `path` or, for a
    /// `path` that is a directory or ends in `/`, inside it. As root (as
    /// docker cp's), by its uid: an image may have no /etc/passwd. The
    /// journal's index after it.
    fn load(&self, path: &str, input: Box<dyn Read + Send>) -> Result<u64, Box<dyn Error>> {
        self.tool("0", &["load", path], Some(input), &mut io::sink())
    }

    /// `dump <path>`, its tar read by `read` as it comes.
    fn dumped<T: Send>(
        &self,
        path: &str,
        read: impl FnOnce(io::PipeReader) -> Result<T, Box<dyn Error>> + Send,
    ) -> Result<T, Box<dyn Error>> {
        let (tar, mut out) = io::pipe()?;
        std::thread::scope(|s| {
            let reading = s.spawn(|| read(tar).map_err(|e| e.to_string()));
            let ran = self.tool("0", &["dump", path], None, &mut out);
            drop(out); // the tar's end
            match (ran, reading.join().unwrap()) {
                // A reader that failed stopped reading the tar, so the
                // dump's output found no reader; a dump that failed cut
                // it short.
                (Err(e), Err(why)) if !e.is::<Failed>() => Err(why.into()),
                (ran, read) => {
                    ran?;
                    Ok(read?)
                }
            }
        })
    }

    /// Init's tool `args` as `user`, `stdin` its input,
    /// to `out`: the journal's index after it.
    fn tool(
        &self,
        user: &str,
        args: &[&str],
        stdin: Option<Box<dyn Read + Send>>,
        out: &mut dyn Write,
    ) -> Result<u64, Box<dyn Error>> {
        let init = format!("/{}", picobox_abi::INIT_NAME);
        let argv: Vec<String> =
            [init].into_iter().chain(args.iter().map(|s| s.to_string())).collect();
        let command = Exec { cwd: "/".into(), user: user.into(), argv, env: Vec::new() };
        let mut err = Vec::new();
        let options =
            ExecOptions { stdin: stdin.map(super::Stdin::Stream), ..ExecOptions::default() };
        match self.exec(&command, options, out, &mut err)? {
            Exited { code: 0, index, .. } => Ok(index),
            Exited { code, .. } => Err(failed(args[0], code, &err).into()),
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

/// A header of `kind`, `mode` and `mtime`, owned by root.
fn header(kind: EntryType, mode: u32, mtime: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_mtime(mtime);
    header
}

/// An entry to `tar`: `header`, named `name`, and `data`, a symlink's or
/// hard link's target as its link.
fn append(
    tar: &mut Builder<impl Write>,
    mut header: Header,
    name: &[u8],
    data: &[u8],
) -> io::Result<()> {
    let name = OsStr::from_bytes(name);
    if matches!(header.entry_type(), EntryType::Symlink | EntryType::Link) {
        tar.append_link(&mut header, name, OsStr::from_bytes(data))
    } else {
        header.set_size(data.len() as u64);
        tar.append_data(&mut header, name, data)
    }
}

/// A tar's entry: its header, name, and data (a symlink's target).
type Entry = (Header, Vec<u8>, Vec<u8>);

/// The tar of `entries` to `out`, each mtime 0 but `with_mtimes`.
fn write_tar(entries: &[Entry], with_mtimes: bool, out: impl Write) -> io::Result<()> {
    let mut tar = Builder::new(BufWriter::with_capacity(MOST_STDIN, out));
    for (header, name, data) in entries {
        let mut header = header.clone();
        if !with_mtimes {
            header.set_mtime(0);
        }
        append(&mut tar, header, name, data)?;
    }
    tar.into_inner()?.flush()
}

/// A host's file or directory, read whole before any of it is sent, so one
/// that can't be read leaves nothing half copied.
pub struct Packed {
    entries: Vec<Entry>,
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

    /// Its tar to `out`, each mtime 0: the same for the same files however
    /// checked out (a COPY's cache key); an error if it skipped any.
    pub fn key(&self, out: impl Write) -> Result<(), Box<dyn Error>> {
        none_skipped(&self.skipped)?;
        Ok(write_tar(&self.entries, false, out)?)
    }

    /// The host's `local` as `name`: a directory as each of its entries
    /// by name, between two entries of its own (the last for its mtime,
    /// which what goes in changes); a symlink as a link; a hard link as a
    /// copy; a device, fifo or socket left out, its path in `skipped`.
    fn pack(&mut self, local: &Path, name: Vec<u8>) -> io::Result<()> {
        let meta = fs::symlink_metadata(local)?;
        let (mode, mtime) = (meta.mode() & 0o7777, meta.mtime().max(0) as u64);
        let head = |kind| header(kind, mode, mtime);
        let kind = meta.file_type();
        if kind.is_dir() {
            self.entries.push((head(EntryType::Directory), name.clone(), Vec::new()));
            let mut children = fs::read_dir(local)?.collect::<io::Result<Vec<_>>>()?;
            children.sort_by_key(|child| child.file_name());
            for child in children {
                let child_name = [&name[..], b"/", child.file_name().as_bytes()].concat();
                self.pack(&child.path(), child_name)?;
            }
            self.entries.push((head(EntryType::Directory), name, Vec::new()));
        } else if kind.is_symlink() {
            let target = fs::read_link(local)?.into_os_string().into_vec();
            self.entries.push((head(EntryType::Symlink), name, target));
        } else if kind.is_file() {
            self.entries.push((head(EntryType::Regular), name, fs::read(local)?));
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
fn unpack(tar: impl Read, dest: &Path) -> Result<(), Box<dyn Error>> {
    let mut tar = Archive::new(BufReader::new(tar));
    let (mut dirs, mut skipped) = (Vec::new(), Vec::new());
    // Whether it is a directory's tar, from its first entry.
    let mut dir_tar = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let (header, name) = (entry.header(), entry.path_bytes().into_owned());
        let kind = header.entry_type();
        let path = Path::new(OsStr::from_bytes(&name));
        let mode = fs::Permissions::from_mode(header.mode()? & 0o7777);
        let mtime = UNIX_EPOCH.checked_add(Duration::from_secs(header.mtime()?));
        let mtime = mtime.ok_or("an mtime out of range")?;
        let is_dir_tar = *dir_tar.get_or_insert(kind.is_dir() && name == b".");
        // In a file's tar, each entry is `dest`.
        let target = place(dest, if is_dir_tar { path } else { Path::new("") })?;
        let link = entry.link_name_bytes().unwrap_or_default().into_owned();
        let link = Path::new(OsStr::from_bytes(&link));
        match kind {
            EntryType::Directory => {
                match fs::create_dir(&target) {
                    Ok(()) => {}
                    Err(e)
                        if e.kind() == io::ErrorKind::AlreadyExists && is_dir_itself(&target) => {}
                    Err(e) => return Err(e.into()),
                }
                dirs.push((target, mode, mtime));
            }
            EntryType::Regular => {
                let mut file = File::create(&target)?;
                io::copy(&mut entry, &mut file)?;
                file.set_permissions(mode)?;
                file.set_modified(mtime)?;
            }
            EntryType::Symlink => std::os::unix::fs::symlink(link, &target)?,
            EntryType::Link => fs::hard_link(place(dest, link)?, &target)?,
            _ => skipped.push(path.display().to_string()),
        }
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
    let mut parts = name.components();
    loop {
        // `base` too, as an entry for the directory itself may be a symlink;
        // and the entry's own, as a file written there would follow it.
        if target.is_symlink() {
            return Err(outside().into());
        }
        match parts.next() {
            Some(Component::Normal(name)) => target.push(name),
            Some(Component::CurDir) => {}
            Some(_) => return Err(outside().into()),
            None => return Ok(target),
        }
    }
}

/// `unpack` of fixtures, tars as `dump <path>` writes them.
#[cfg(test)]
mod tests {
    use super::*;
    use tar::EntryType::{Char, Directory, Fifo, Link, Regular, Symlink};

    /// A tar of `entries`: a name (as given, `..` and a root too, which
    /// `append` refuses), its kind, and its data (a file's bytes, a link's
    /// target); a directory 0555, all else 0644, each of mtime 1000.
    fn tar(entries: &[(&str, EntryType, &str)]) -> Vec<u8> {
        let mut tar = Builder::new(Vec::new());
        for &(name, kind, data) in entries {
            let mode = if kind == Directory { 0o555 } else { 0o644 };
            let mut header = header(kind, mode, 1000);
            let is_link = matches!(kind, Symlink | Link);
            let (link, data) = if is_link { (data, "") } else { ("", data) };
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
            header.set_size(data.len() as u64);
            header.set_cksum();
            tar.append(&header, data.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap()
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
