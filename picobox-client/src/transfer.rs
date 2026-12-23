//! Init's put and get share one stream (FileHeader, then a file or
//! a directory tar). copy_to pipes them together. The guest needs no
//! image tools. All input travels through exec so replay sees it too.
//! A GET without a path emits an OCI layer tar.

use super::{Env, Exited};
use crate::{Exec, exec::Replies};
use picobox_abi::control::{EMPTY_STDIN, FileHeader, Format, GET, MOST_STDIN, PUT};
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tar::{Archive, Builder, EntryType, Header};

impl Env {
    /// What this environment's run changed: a
    /// layer's tar of each entry it changed and a whiteout for each name
    /// gone, to `out`.
    pub fn export_layer(&self, out: &mut File) -> Result<(), Box<dyn Error>> {
        self.get(&[], Format::Copy, |input| {
            io::copy(input, out)?;
            Ok(())
        })
    }

    /// Copy to exactly `path`, following guest symlinks and merging
    /// directories. Only Dockerfile COPY can supply a fallback basename.
    /// Modes and mtimes are the host's; a hard link arrives as a copy; a
    /// device, fifo or socket is skipped, an error naming it once the rest
    /// is in. The journal's index after it.
    pub fn upload(&self, upload: Upload, path: &str) -> Result<u64, Box<dyn Error>> {
        let Upload { entries, skipped } = upload;
        if entries.is_empty() {
            none_skipped(&skipped)?;
        }
        if let [Entry { name, mode, mtime, content }] = entries.as_slice() {
            let head = |size| file_header(*mode, *mtime, size);
            // Even an empty directory has two entries.
            let source = match content {
                Content::BuildFile(bytes) => {
                    let header = head(bytes.len() as u64);
                    let name = name.to_str().ok_or("invalid COPY basename")?;
                    return self.put(&[path, name], Format::Copy, |out| {
                        out.write_all(&header)?;
                        out.write_all(bytes)
                    });
                }
                Content::File(source) => source,
                _ => return Err("source changed during upload".into()),
            };
            file_dest(path)?;
            let (file, size) = open_source(source)?;
            return self.put(&[path], Format::Copy, |out| {
                out.write_all(&head(size))?;
                io::copy(&mut file.take(size), out)?;
                Ok(())
            });
        }
        let at = self.put(&[path], Format::Copy, |out| {
            let tree = FileHeader { mode: libc::S_IFDIR, ..FileHeader::default() };
            out.write_all(&tree.encode())?;
            write_tar(&entries, true, out)
        })?;
        none_skipped(&skipped)?;
        Ok(at)
    }

    /// Dockerfile COPY --from preserves owners, modes, times and hard
    /// links, using the source basename if the target is a directory.
    pub fn copy_to(&self, path: &str, other: &Env, dest: &str) -> Result<u64, Box<dyn Error>> {
        let name = path.trim_end_matches('/').rsplit('/').next().unwrap();
        self.get(&[path], Format::Copy, |input| {
            other.put(&[dest, name], Format::Copy, |out| io::copy(input, out).map(|_| ()))
        })
    }

    /// The environment's `path` copied out to the host's `local` (`get
    /// <path>`, then `receive`): a file as the file `local`, a directory's
    /// contents into the directory `local`, made if missing.
    pub fn download(&self, path: &str, local: &Path) -> Result<(), Box<dyn Error>> {
        self.get(&[path], Format::Copy, |input| receive(input, local))
    }

    /// Create or truncate `path` as the environment's user, following
    /// symlinks. Its parent must exist. Return the journal index.
    pub fn write(&self, path: &str, data: &[u8]) -> Result<u64, Box<dyn Error>> {
        let size = (data.len() as u64).to_le_bytes();
        self.put(&[path], Format::Content, |out| {
            out.write_all(&size)?;
            out.write_all(data)
        })
    }

    /// Read a regular file by its reported size, following symlinks.
    pub fn read(&self, path: &str) -> Result<Vec<u8>, Box<dyn Error>> {
        self.read_with(path, |size, reader| {
            let mut bytes = Vec::new();
            let _ = bytes.try_reserve_exact(size.min(crate::MAX_PREALLOC));
            reader.read_to_end(&mut bytes)?;
            Ok(bytes)
        })?
    }

    /// Let a binding fill its own output buffer. The size is reported by
    /// the guest, so avoid unbounded allocation before receiving the bytes.
    pub fn read_with<T>(
        &self,
        path: &str,
        read: impl FnOnce(usize, &mut (dyn Read + Send)) -> T,
    ) -> Result<T, Box<dyn Error>> {
        // The kernel's files say no size: refused, not read as empty.
        if ["/proc/", "/sys/"].iter().any(|kernel| path.starts_with(kernel)) {
            return Err(format!("{path}: the kernel's, read it with the image's cat").into());
        }
        self.get(&[path], Format::Content, |input| {
            let mut size = [0; 8];
            input.read_exact(&mut size)?;
            let size = u64::from_le_bytes(size);
            let mut file = input.take(size);
            let result = read(size as usize, &mut file);
            if file.limit() != 0 || input.read(&mut [0])? != 0 {
                return Err("read size mismatch".into());
            }
            Ok(result)
        })
    }

    fn put(
        &self,
        args: &[&str],
        format: Format,
        send: impl FnOnce(&mut BufWriter<&UnixStream>) -> io::Result<()>,
    ) -> Result<u64, Box<dyn Error>> {
        let (mut input, request) = self.file_request(args, PUT | format as u8)?;
        // A PUT produces no output until completion or failure.
        let sent = {
            let mut out = BufWriter::with_capacity(MOST_STDIN, &input.replies.s);
            out.write_all(&request)?;
            send(&mut out).and_then(|()| out.flush())
        };
        let _ = input.replies.s.shutdown(std::net::Shutdown::Write);
        io::copy(&mut input, &mut io::sink())?;
        if let Err(e) = sent
            && !matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)
        {
            return Err(e.into());
        }
        let ran = input.replies.exit.take().unwrap();
        match ran {
            Exited { code: 0, index, .. } => Ok(index),
            Exited { code, .. } => Err(failed("put", code, &input.err)),
        }
    }

    fn get<T>(
        &self,
        args: &[&str],
        format: Format,
        read: impl FnOnce(&mut FileReply) -> Result<T, Box<dyn Error>>,
    ) -> Result<T, Box<dyn Error>> {
        let (mut input, request) = self.file_request(args, GET | EMPTY_STDIN | format as u8)?;
        input.replies.s.write_all(&request)?;
        let result = read(&mut input);
        // A tar reader can stop before the last padding. Still wait for exit.
        if result.is_ok() {
            io::copy(&mut input, &mut io::sink())?;
        }
        if let Some(Exited { code, .. }) = input.replies.exit
            && code != 0
        {
            return Err(failed("get", code, &input.err));
        }
        result
    }

    fn file_request(&self, args: &[&str], flags: u8) -> io::Result<(FileReply, Vec<u8>)> {
        let argv = args.iter().map(|s| s.to_string()).collect();
        let command = Exec { argv, ..Exec::default() };
        let (replies, request) = self.request(&command, flags)?;
        Ok((FileReply { replies, remaining: 0, err: Vec::new() }, request))
    }
}

struct FileReply {
    replies: Replies,
    remaining: usize,
    err: Vec<u8>,
}

impl Read for FileReply {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.remaining == 0 && self.replies.exit.is_none() {
            self.remaining = self.replies.read_reply(&mut self.err)?.unwrap_or_default();
        }
        let n = self.remaining.min(buf.len());
        self.replies.s.read_exact(&mut buf[..n])?;
        self.remaining -= n;
        Ok(n)
    }
}

/// A guest filesystem error and the path that failed.
#[derive(Debug)]
pub struct TransferError {
    tool: &'static str,
    pub errno: i32,
    pub path: PathBuf,
}

impl std::fmt::Display for TransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed: {}: errno {}", self.tool, self.path.display(), self.errno)
    }
}

impl Error for TransferError {}

fn failed(tool: &'static str, code: i32, stderr: &[u8]) -> Box<dyn Error> {
    // A killed child can exit without reporting a filesystem error.
    let Some((errno, path)) = stderr.split_first_chunk() else {
        return format!("{tool} failed ({code})").into();
    };
    let path = PathBuf::from(OsStr::from_bytes(path));
    TransferError { tool, errno: i32::from_le_bytes(*errno), path }.into()
}

fn file_dest(path: &str) -> Result<(), Box<dyn Error>> {
    if path.is_empty() || path.ends_with('/') {
        return Err(format!("{path}: names no file").into());
    }
    Ok(())
}

fn file_header(mode: u32, mtime: u64, size: u64) -> [u8; FileHeader::LEN] {
    let mode = mode | libc::S_IFREG;
    FileHeader { mode, mtime, size, ..FileHeader::default() }.encode()
}

/// A header of `kind`, `mode` and `mtime`, owned by root.
fn header(kind: EntryType, mode: u32, mtime: u64, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(size);
    header.set_mode(mode);
    header.set_mtime(mtime);
    header
}

struct Entry {
    name: PathBuf,
    mode: u32,
    mtime: u64,
    content: Content,
}

enum Content {
    File(PathBuf),
    BuildFile(Vec<u8>),
    Symlink(PathBuf),
    Directory,
}

// The file can change between listing the tree and sending it. Don't
// follow a replacement symlink or wait for a writer on a new FIFO.
fn open_source(path: &Path) -> io::Result<(File, u64)> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let file = File::options().read(true).custom_flags(flags).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other(format!("{}: no longer a file", path.display())));
    }
    Ok((file, meta.len()))
}

fn write_tar(entries: &[Entry], with_mtimes: bool, out: impl Write) -> io::Result<()> {
    let mut tar = Builder::new(out);
    for Entry { name, mode, mtime, content } in entries {
        let head = |kind, size| header(kind, *mode, if with_mtimes { *mtime } else { 0 }, size);
        match content {
            Content::Directory => {
                tar.append_data(&mut head(EntryType::Directory, 0), name, io::empty())?;
            }
            Content::Symlink(target) => {
                tar.append_link(&mut head(EntryType::Symlink, 0), name, target)?;
            }
            Content::BuildFile(bytes) => {
                let mut file = head(EntryType::Regular, bytes.len() as u64);
                tar.append_data(&mut file, name, &bytes[..])?;
            }
            Content::File(path) => {
                let (file, len) = open_source(path)?;
                // Never let a growing file run into the next header.
                let mut data = file.take(len);
                tar.append_data(&mut head(EntryType::Regular, len), name, &mut data)?;
                if data.limit() != 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
        }
    }
    tar.into_inner()?.flush()
}

/// An upload's names and metadata. Files are opened one at a time as the
/// guest receives them. A read error can leave a partial upload.
pub struct Upload {
    entries: Vec<Entry>,
    skipped: Vec<String>,
}

impl Upload {
    /// Follow the top symlink, preserving the caller's basename for a file.
    pub fn from_path(local: &Path) -> io::Result<Upload> {
        let own = local.file_name().unwrap_or_default();
        let local = fs::canonicalize(local)?;
        let name = if local.is_dir() { PathBuf::from(".") } else { PathBuf::from(own) };
        let mut upload = Upload { entries: Vec::new(), skipped: Vec::new() };
        upload.pack(&local, name)?;
        Ok(upload)
    }

    /// COPY must upload exactly what it hashed, even if the checkout
    /// changes while the build looks up its cache key. Key mtimes are zero.
    pub fn for_build(local: &Path, key: impl Write) -> Result<Upload, Box<dyn Error>> {
        let mut upload = Self::from_path(local)?;
        none_skipped(&upload.skipped)?;
        for entry in &mut upload.entries {
            if let Content::File(path) = &entry.content {
                let (mut file, _) = open_source(path)?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                entry.content = Content::BuildFile(bytes);
            }
        }
        write_tar(&upload.entries, false, key)?;
        Ok(upload)
    }

    fn pack(&mut self, local: &Path, name: PathBuf) -> io::Result<()> {
        let meta = fs::symlink_metadata(local)?;
        let mode = meta.mode() & 0o7777;
        let mtime = meta.mtime().max(0) as u64;
        let kind = meta.file_type();
        let entry = |name, content| Entry { name, mode, mtime, content };
        let content = if kind.is_dir() {
            self.entries.push(entry(name.clone(), Content::Directory));
            let names = fs::read_dir(local)?.map(|entry| entry.map(|e| e.file_name()));
            let mut children = names.collect::<io::Result<Vec<_>>>()?;
            children.sort_unstable();
            for child in children {
                self.pack(&local.join(&child), name.join(child))?;
            }
            // Restore the directory mtime after creating its children.
            Content::Directory
        } else if kind.is_symlink() {
            Content::Symlink(fs::read_link(local)?)
        } else if kind.is_file() {
            Content::File(local.to_owned())
        } else {
            self.skipped.push(local.display().to_string());
            return Ok(());
        };
        self.entries.push(entry(name, content));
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

fn read_header(input: &mut impl Read) -> io::Result<FileHeader> {
    let mut bytes = [0; FileHeader::LEN];
    input.read_exact(&mut bytes)?;
    Ok(FileHeader::decode(bytes))
}

fn receive(mut input: impl Read, dest: &Path) -> Result<(), Box<dyn Error>> {
    let head = read_header(&mut input)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if head.mode & libc::S_IFMT != libc::S_IFREG {
        return unpack(input, dest);
    }
    let target = place(dest, Path::new(""))?;
    save(&target, input, head.mode, head.mtime, head.size)
}

fn save(
    target: &Path,
    mut data: impl Read,
    mode: u32,
    mtime: u64,
    size: u64,
) -> Result<(), Box<dyn Error>> {
    let mut file = File::create(target)?;
    if io::copy(&mut data, &mut file)? != size {
        return Err("download size mismatch".into());
    }
    restore_metadata(file, mode, mtime)
}

fn restore_metadata(file: File, mode: u32, mtime: u64) -> Result<(), Box<dyn Error>> {
    let mtime =
        UNIX_EPOCH.checked_add(Duration::from_secs(mtime)).ok_or("an mtime out of range")?;
    file.set_modified(mtime)?;
    Ok(file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?)
}

/// Unpack a directory's contents into the directory `dest` (made if
/// missing), each entry of its mode and mtime, owned by this process's
/// user. A directory's mode is set once all in it is written, so one
/// without write permission is filled first. A device or fifo is skipped,
/// an error naming it once the rest is written. Nothing goes outside
/// `dest`: a name with `..`, or through a symlink, fails.
fn unpack(tar: impl Read, dest: &Path) -> Result<(), Box<dyn Error>> {
    let mut tar = Archive::new(BufReader::new(tar));
    let (mut dirs, mut skipped) = (Vec::new(), Vec::new());
    for entry in tar.entries()? {
        let entry = entry?;
        let header = entry.header();
        let name = entry.path_bytes();
        let kind = header.entry_type();
        let path = Path::new(OsStr::from_bytes(&name));
        let target = place(dest, path)?;
        let mode = header.mode()?;
        let mtime = header.mtime()?;
        let size = entry.size();
        let link = entry.link_name_bytes().unwrap_or_default();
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
            EntryType::Regular => save(&target, entry, mode, mtime, size)?,
            EntryType::Symlink => std::os::unix::fs::symlink(link, &target)?,
            EntryType::Link => fs::hard_link(place(dest, link)?, &target)?,
            _ => skipped.push(path.display().to_string()),
        }
    }
    for (dir, mode, mtime) in dirs.into_iter().rev() {
        restore_metadata(File::open(dir)?, mode, mtime)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tar::EntryType::{Char, Directory, Fifo, Link, Regular, Symlink};

    #[test]
    fn partial_file_frame_is_not_eof() {
        use crate::protocol::{message, reply};
        let (s, mut server) = UnixStream::pair().unwrap();
        let mut input = FileReply { replies: Replies::new(s), remaining: 0, err: Vec::new() };
        for data in [b"ab".as_slice(), b"", b"c"] {
            server.write_all(&message(reply::STDOUT, data)).unwrap();
        }
        let short = message(reply::STDOUT, b"de");
        server.write_all(&short[..short.len() - 1]).unwrap();
        drop(server);
        for byte in b"abcd" {
            let mut buf = [0];
            input.read_exact(&mut buf).unwrap();
            assert_eq!(buf[0], *byte);
        }
        assert_eq!(input.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    /// A tar of `entries`: a name (as given, `..` and a root too, which
    /// `append` refuses), its kind, and its data (a file's bytes, a link's
    /// target); a directory 0555, all else 0644, each of mtime 1000.
    fn tar(entries: &[(&str, EntryType, &str)]) -> Vec<u8> {
        let mut tar = Builder::new(Vec::new());
        for &(name, kind, data) in entries {
            let mode = if kind == Directory { 0o555 } else { 0o644 };
            let is_link = matches!(kind, Symlink | Link);
            let (link, data) = if is_link { (data, "") } else { ("", data) };
            let mut header = header(kind, mode, 1000, data.len() as u64);
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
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

    #[test]
    fn only_a_build_freezes_the_uploaded_bytes() {
        let dir = scratch("freeze");
        let path = dir.join("file");
        fs::write(&path, b"before").unwrap();
        let upload = Upload::from_path(&path).unwrap();
        let build = Upload::for_build(&path, io::sink()).unwrap();
        fs::write(&path, b"after").unwrap();
        for (upload, expected) in [(upload, "after"), (build, "before")] {
            let mut bytes = Vec::new();
            write_tar(&upload.entries, true, &mut bytes).unwrap();
            let mut tar = Archive::new(&bytes[..]);
            let mut data = String::new();
            let mut entries = tar.entries().unwrap();
            let mut entry = entries.next().unwrap().unwrap();
            entry.read_to_string(&mut data).unwrap();
            assert_eq!(data, expected);
        }
        let changed = Upload::from_path(&path).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("other", &path).unwrap();
        fs::write(dir.join("other"), "outside").unwrap();
        assert!(write_tar(&changed.entries, true, io::sink()).is_err());
        remove(&dir);
    }

    /// One file goes to a file: a new one, or one there, replaced; of its
    /// entry's mode and mtime.
    #[test]
    fn a_file_as_a_file() {
        let dir = scratch("file");
        let data = b"127.0.0.1\n";
        let head = FileHeader {
            mode: libc::S_IFREG | 0o644,
            mtime: 1000,
            size: data.len() as u64,
            ..FileHeader::default()
        };
        let hosts = [&head.encode()[..], data].concat();
        receive(&hosts[..], &dir.join("copy")).unwrap();
        fs::write(dir.join("there"), "longer than the file").unwrap();
        receive(&hosts[..], &dir.join("there")).unwrap();
        for name in ["copy", "there"] {
            assert_eq!(read(dir.join(name)), "127.0.0.1\n");
            let meta = fs::metadata(dir.join(name)).unwrap();
            assert_eq!((meta.mode() & 0o7777, meta.mtime()), (0o644, 1000));
        }
        std::os::unix::fs::symlink("there", dir.join("link")).unwrap();
        assert!(receive(&hosts[..], &dir.join("link")).is_err());
        assert!(receive(&hosts[..hosts.len() - 1], &dir.join("short")).is_err());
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
