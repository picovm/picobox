//! What init's tool mode, `/pbox-init dump [--changed] <path>` (a tar
//! of the path on stdout), gives the host: an image of an
//! environment's changes (`Env::image`, `pbox image`; a RUN's layer, `pbox
//! build`'s, by `Env::changes_then_stop`), and a copy of its files
//! (`Env::cp`, `pbox cp`).

use super::Env;
use super::list::listed;
use crate::oci::{self, blob};
use crate::store;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// Init's tool, as a command: `dump`'s argv with `args`.
fn dump(args: &[&str]) -> Vec<String> {
    ["/pbox-init", "dump"].iter().chain(args).map(|s| s.to_string()).collect()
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
        // A replay's or a restore's is its digest (`Status::image`).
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
    /// (`oci::changes`), then the environment stopped.
    pub(crate) fn changes_then_stop(&self, base: &str) -> Result<(String, u64), Box<dyn Error>> {
        let data = self.data();
        let made = self.changed(|dump, listing| oci::changes(data, base, dump, listing));
        let stopped = self.stop();
        let made = made?;
        stopped?;
        Ok(made)
    }

    /// What this environment's run changed, `dump --changed /` run here, given
    /// to `then` (its tar, and its listing on stderr) once the dump has ended
    /// well.
    pub(crate) fn changed<T>(
        &self,
        then: impl FnOnce(File, &[u8]) -> Result<T, Box<dyn Error>>,
    ) -> Result<T, Box<dyn Error>> {
        let aside = store::aside(&blob(self.data(), "dump"));
        let mut listing = Vec::new();
        let argv = dump(&["--changed", "/"]);
        let ran = File::create(&aside).and_then(|mut out| {
            self.exec("/", "", &argv, &[], false, Box::new(io::empty()), &mut out, &mut listing)
        });
        let made = match ran {
            Ok((0, _)) => File::open(&aside).map_err(Box::from).and_then(|f| then(f, &listing)),
            Ok((code, _)) => Err(failed(code, &listing).into()),
            Err(e) => Err(e.into()),
        };
        let _ = fs::remove_file(&aside);
        made
    }

    /// `pbox cp <name>:<path> <dest>`: the environment's `path` (`dump
    /// <path>`), unpacked at `dest` as `docker cp` does (`unpack`).
    pub fn cp(&self, path: &str, dest: &Path) -> Result<(), Box<dyn Error>> {
        let (tar, mut out) = io::pipe()?;
        let mut err = Vec::new();
        let argv = dump(&[path]);
        std::thread::scope(|s| {
            let unpacking = s.spawn(|| unpack(tar, path, dest).map_err(|e| e.to_string()));
            let ran =
                self.exec("/", "", &argv, &[], false, Box::new(io::empty()), &mut out, &mut err);
            drop(out); // the tar's end, for `unpack`
            let unpacked = unpacking.join().unwrap();
            // A dump that failed cut its tar short; an unpack that failed
            // stopped reading it, so the exec's output found no reader.
            match (ran, unpacked) {
                (Ok((0, _)), unpacked) => Ok(unpacked?),
                (Ok((code, _)), _) => Err(failed(code, &err).into()),
                (Err(_), Err(why)) => Err(why.into()),
                (Err(e), Ok(())) => Err(e.into()),
            }
        })
    }
}

/// `dump`'s failure: its exit code and what it said.
fn failed(code: i32, stderr: &[u8]) -> String {
    format!("dump failed ({code}): {}", String::from_utf8_lossy(stderr).trim_end())
}

/// Unpack `tar`, what `dump <path>` writes (its entries named from `/`), at
/// `dest` as `docker cp` does: into `dest` under the path's name if it is a
/// directory, else as `dest` (a file, or a new directory of the tree). A
/// directory's mode is set once all in it is written, so one without
/// write permission is filled first. Nothing goes outside `dest`: a path
/// not under `path`, with `..`, or through a symlink the tar made fails.
pub(crate) fn unpack(tar: impl Read, path: &str, dest: &Path) -> Result<(), Box<dyn Error>> {
    let source = Path::new(path.trim_start_matches('/'));
    let name = source.file_name().unwrap_or_default();
    let base = if dest.is_dir() { dest.join(name) } else { dest.to_owned() };
    let mut dirs = Vec::new();
    let mut archive = tar::Archive::new(tar);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let target = place(&base, source, &entry.path()?)?;
        if kind.is_dir() {
            match fs::create_dir(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_dir(&target) => {}
                Err(e) => return Err(e.into()),
            }
            dirs.push((target, entry.header().mode()?));
        } else if kind.is_hard_link() {
            let to = entry.link_name()?.ok_or("a hard link to nothing")?;
            fs::hard_link(place(&base, source, &to)?, &target)?;
        } else if kind == tar::EntryType::Fifo {
            let fifo = std::ffi::CString::new(target.into_os_string().into_encoded_bytes())?;
            // SAFETY: `fifo` is a NUL-terminated path, read only.
            if unsafe { libc::mkfifo(fifo.as_ptr(), entry.header().mode()?) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
        } else {
            entry.unpack(&target)?;
        }
    }
    for (dir, mode) in dirs.into_iter().rev() {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o7777))?;
    }
    // What follows the tar's end (a record's padding), read so the dump's
    // last writes find a reader.
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    Ok(())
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
    Ok(target)
}

/// `unpack` of fixtures, tars as `dump <path>` writes them.
#[cfg(test)]
mod tests {
    use super::*;
    use tar::EntryType;

    /// An empty entry's header, of type `ty`: a directory 0555, all else 0644.
    fn head(ty: EntryType) -> tar::Header {
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(ty);
        h.set_mode(if ty == EntryType::Directory { 0o555 } else { 0o644 });
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(1000);
        h.set_size(0);
        h
    }

    /// A tar of `entries`: a path (from `/`), its type, and its data (a
    /// link's target).
    fn tar(entries: &[(&str, EntryType, &str)]) -> Vec<u8> {
        let mut t = tar::Builder::new(Vec::new());
        for &(path, ty, data) in entries {
            let mut h = head(ty);
            match ty {
                EntryType::Symlink | EntryType::Link => t.append_link(&mut h, path, data).unwrap(),
                _ => {
                    h.set_size(data.len() as u64);
                    t.append_data(&mut h, path, data.as_bytes()).unwrap()
                }
            }
        }
        t.into_inner().unwrap()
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

    /// One file goes to a new name, or into a directory under its own.
    #[test]
    fn a_file_to_a_file_or_into_a_directory() {
        let dir = scratch("file");
        let hosts = tar(&[("etc/hosts", EntryType::Regular, "127.0.0.1\n")]);
        unpack(&hosts[..], "/etc/hosts", &dir.join("copy")).unwrap();
        assert_eq!(read(dir.join("copy")), "127.0.0.1\n");
        unpack(&hosts[..], "/etc/hosts", &dir).unwrap();
        assert_eq!(read(dir.join("hosts")), "127.0.0.1\n");
        remove(&dir);
    }

    /// A directory is a tree: at a new name, or into a directory under its
    /// own; with its symlinks, its hard links (to the tree's own), and its
    /// modes, one without write permission filled first.
    #[test]
    fn a_directory_as_a_tree() {
        let dir = scratch("tree");
        let tree = tar(&[
            ("d/", EntryType::Directory, ""),
            ("d/f", EntryType::Regular, "f"),
            ("d/s/", EntryType::Directory, ""),
            ("d/s/g", EntryType::Regular, "g"),
            ("d/l", EntryType::Symlink, "s/g"),
            ("d/h", EntryType::Link, "d/f"),
        ]);
        unpack(&tree[..], "/d", &dir.join("new")).unwrap();
        unpack(&tree[..], "/d/", &dir).unwrap();
        for at in [dir.join("new"), dir.join("d")] {
            assert_eq!(read(at.join("s/g")), "g");
            assert_eq!(read(at.join("l")), "g");
            assert_eq!(fs::read_link(at.join("l")).unwrap(), Path::new("s/g"));
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(at.join("h")).unwrap().ino(),
                fs::metadata(at.join("f")).unwrap().ino()
            );
            assert_eq!(fs::metadata(&at).unwrap().permissions().mode() & 0o7777, 0o555);
        }
        remove(&dir);
    }

    /// Nothing goes outside the destination: not through a symlink the tar
    /// made, nor by `..`, nor from outside the path dumped.
    #[test]
    fn nothing_outside_the_destination() {
        let dir = scratch("outside");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        let through = tar(&[
            ("d/", EntryType::Directory, ""),
            ("d/l", EntryType::Symlink, outside.to_str().unwrap()),
            ("d/l/x", EntryType::Regular, "x"),
        ]);
        assert!(unpack(&through[..], "/d", &dir.join("a")).is_err());
        let itself = tar(&[
            ("d", EntryType::Symlink, outside.to_str().unwrap()),
            ("d/x", EntryType::Regular, "x"),
        ]);
        assert!(unpack(&itself[..], "/d", &dir.join("e")).is_err());
        let over = tar(&[
            ("d/", EntryType::Directory, ""),
            ("d/l", EntryType::Symlink, outside.to_str().unwrap()),
            ("d/l/", EntryType::Directory, ""),
        ]);
        assert!(unpack(&over[..], "/d", &dir.join("f")).is_err());
        let mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o7777;
        assert_ne!(mode, 0o555, "a directory entry over a symlink chmods its target");
        // The tar crate writes no `..`: the name's bytes set by hand.
        let name = b"d/../outside/x";
        let mut h = head(EntryType::Regular);
        h.as_old_mut().name[..name.len()].copy_from_slice(name);
        h.set_cksum();
        let mut up = tar::Builder::new(Vec::new());
        up.append_data(&mut head(EntryType::Directory), "d/", io::empty()).unwrap();
        up.append(&h, io::empty()).unwrap();
        let up = up.into_inner().unwrap();
        assert!(unpack(&up[..], "/d", &dir.join("b")).is_err());
        let other = tar(&[("e/x", EntryType::Regular, "x")]);
        assert!(unpack(&other[..], "/d", &dir.join("c")).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        remove(&dir);
    }
}
