//! Init's put and get share one stream, records to an END: a file alone
//! one, named by nothing. copy_to pipes them together. The guest needs no
//! image tools. All input travels through exec so replay sees it too.
//! A GET without a path emits layer records.

use crate::{Env, Exited, Source, exec::Replies};
use picobox_abi::control::{Command, FileHeader, GET, MOST_STDIN, PUT};
use picobox_abi::control::{Record, record::*};
use std::collections::HashSet;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

impl Env {
    /// Visit the run's changes as layer records (`read_records`). Publish
    /// what they make only once this returns success, as GET can fail
    /// after the last record.
    pub fn export_layer(
        &self,
        visit: impl FnMut(&Path, Record, &mut dyn Read) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        self.get(&[], |input| read_records(input, visit)).map(drop)
    }

    /// Copy to exactly `path`, following guest symlinks and merging
    /// directories. Only Dockerfile COPY can supply a fallback basename.
    /// Modes and mtimes are the host's; a hard link arrives as a copy; a
    /// device, fifo or socket is skipped, an error naming it once the rest
    /// is in. The journal's index after it.
    pub fn upload(&self, upload: Upload, path: &str) -> Result<u64, Box<dyn Error>> {
        let Upload { entries, skipped, basename } = upload;
        if entries.is_empty() {
            none_skipped(&skipped)?;
        }
        let basename = match &basename {
            Some(name) => Some(name.to_str().ok_or("invalid COPY basename")?),
            None => None,
        };
        let args: Vec<&str> = [path].into_iter().chain(basename).collect();
        let at = self.put(&args, |out| write_records(&entries, true, out))?;
        none_skipped(&skipped)?;
        Ok(at)
    }

    /// Dockerfile COPY --from preserves owners, modes, times and hard
    /// links, using the source basename if the target is a directory.
    pub fn copy_to(&self, path: &str, other: &Env, dest: &str) -> Result<u64, Box<dyn Error>> {
        let name = path.trim_end_matches('/').rsplit('/').next().unwrap();
        self.get(&[path], |input| other.put(&[dest, name], |out| io::copy(input, out).map(|_| ())))
            .map(|(destination, _)| destination)
    }

    /// The environment's `path` copied out to the host's `local` (`get
    /// <path>`, then `receive`): a file as the file `local`, a directory's
    /// contents into the directory `local`, made if missing. Return the journal index.
    pub fn download(&self, path: &str, local: &Path) -> Result<u64, Box<dyn Error>> {
        self.get(&[path], |input| receive(input, local)).map(|((), index)| index)
    }

    /// `data` as the file `path`, as an upload of a file is: root's, of
    /// mode 0644 and mtime now. Return the journal index.
    pub fn write(&self, path: &str, data: &[u8]) -> Result<u64, Box<dyn Error>> {
        let mtime = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let content = Content::Bytes(data.to_vec());
        let file = Entry { name: PathBuf::new(), mode: 0o644, mtime, content };
        self.upload(Upload { entries: vec![file], skipped: Vec::new(), basename: None }, path)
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
        self.get(&[path], |input| {
            let mut bytes = [0; Record::LEN];
            input.read_exact(&mut bytes)?;
            let Record { kind, file, .. } = Record::decode(bytes);
            let errno = match kind {
                FILE => return Ok(read(file.size as usize, &mut input.take(file.size))),
                DIR => libc::EISDIR,
                _ => libc::EINVAL,
            };
            Err(TransferError { tool: "get", errno, path: path.into() }.into())
        })
        .map(|(value, _)| value)
    }

    fn put(
        &self,
        args: &[&str],
        send: impl FnOnce(&mut BufWriter<&UnixStream>) -> io::Result<()>,
    ) -> Result<u64, Box<dyn Error>> {
        let (mut input, request) = self.file_request(args, PUT)?;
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
        match input.replies.exit.take().unwrap() {
            Exited { code: 0, index, .. } => Ok(index),
            Exited { code, .. } => Err(failed("put", code, &input.err)),
        }
    }

    fn get<T>(
        &self,
        args: &[&str],
        read: impl FnOnce(&mut FileReply) -> Result<T, Box<dyn Error>>,
    ) -> Result<(T, u64), Box<dyn Error>> {
        let (mut input, request) = self.file_request(args, GET)?;
        input.replies.s.write_all(&request)?;
        let result = read(&mut input);
        // A reader can stop at the last record. Still wait for exit.
        if result.is_ok() {
            io::copy(&mut input, &mut io::sink())?;
        }
        match input.replies.exit {
            Some(Exited { code, .. }) if code != 0 => Err(failed("get", code, &input.err)),
            _ => result.map(|value| (value, input.replies.exit.as_ref().unwrap().index)),
        }
    }

    fn file_request(&self, args: &[&str], flags: u8) -> io::Result<(FileReply, Vec<u8>)> {
        let request =
            Command::message(&[], flags, "", "", args, &[]).ok_or(io::ErrorKind::InvalidInput)?;
        let replies = Replies::new(self.socket().connect()?);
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
    // Init refuses a request too long for its room (126) before any transfer:
    // no diagnostic then.
    let Some((errno, path)) = stderr.split_first_chunk() else {
        return format!("{tool} failed ({code})").into();
    };
    let path = PathBuf::from(OsStr::from_bytes(path));
    TransferError { tool, errno: i32::from_le_bytes(*errno), path }.into()
}

struct Entry {
    name: PathBuf,
    mode: u32,
    mtime: u64,
    content: Content,
}

enum Content {
    File(PathBuf),
    Bytes(Vec<u8>),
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

// A concrete socket writer lets io::copy flush it before every file
// to try a descriptor-to-descriptor copy. Keep small files buffered together.
fn write_records(entries: &[Entry], with_mtimes: bool, out: &mut dyn Write) -> io::Result<()> {
    for Entry { name, mode, mtime, content } in entries {
        let name = name.as_os_str().as_bytes();
        let path_len = name.len();
        let mtime = if with_mtimes { *mtime } else { 0 };
        let mut head = |kind, size| {
            let file = FileHeader { size, mode: *mode, mtime, ..Default::default() };
            out.write_all(&Record { kind, path_len, file }.encode())?;
            out.write_all(name)
        };
        match content {
            Content::Directory => head(DIR, 0)?,
            Content::Symlink(target) => {
                let target = target.as_os_str().as_bytes();
                head(SYMLINK, target.len() as u64)?;
                out.write_all(target)?;
            }
            Content::Bytes(bytes) => {
                head(FILE, bytes.len() as u64)?;
                out.write_all(bytes)?;
            }
            Content::File(path) => {
                let (file, len) = open_source(path)?;
                head(FILE, len)?;
                if io::copy(&mut file.take(len), out)? != len {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
        }
    }
    out.write_all(&Record::default().encode())
}

/// An upload's names and metadata. Files are opened one at a time as the
/// guest receives them. A read error can leave a partial upload.
pub struct Upload {
    entries: Vec<Entry>,
    skipped: Vec<String>,
    /// The name a COPY's one file takes in a directory at the destination.
    basename: Option<OsString>,
}

impl Upload {
    /// Follow the top symlink, preserving the caller's basename for a file.
    pub fn from_path(local: &Path) -> io::Result<Upload> {
        let own = local.file_name().unwrap_or_default();
        let local = fs::canonicalize(local)?;
        let name = if local.is_dir() { PathBuf::from(".") } else { PathBuf::from(own) };
        let mut upload = Upload { entries: Vec::new(), skipped: Vec::new(), basename: None };
        upload.pack(&local, name)?;
        Ok(upload)
    }

    /// COPY must upload exactly what it hashed, even if the checkout
    /// changes while the build looks up its cache key. Key mtimes are zero.
    pub fn for_build(local: &Path, mut key: impl Write) -> Result<Upload, Box<dyn Error>> {
        let mut upload = Self::from_path(local)?;
        none_skipped(&upload.skipped)?;
        for entry in &mut upload.entries {
            if let Content::File(path) = &entry.content {
                let (mut file, _) = open_source(path)?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                entry.content = Content::Bytes(bytes);
            }
        }
        write_records(&upload.entries, false, &mut key)?;
        // Only a COPY's one file may go into a directory there, by its name.
        if let [Entry { name, content: Content::Bytes(_), .. }] = upload.entries.as_slice() {
            upload.basename = Some(name.clone().into_os_string());
        }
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

fn receive(input: impl Read, dest: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    unpack(input, dest)
}

fn save(target: &Path, mut data: impl Read, mode: u32, mtime: u64) -> Result<(), Box<dyn Error>> {
    let mut file = File::create(target)?;
    io::copy(&mut data, &mut file)?;
    restore_metadata(file, mode, mtime)
}

fn restore_metadata(file: File, mode: u32, mtime: u64) -> Result<(), Box<dyn Error>> {
    let mtime =
        UNIX_EPOCH.checked_add(Duration::from_secs(mtime)).ok_or("an mtime out of range")?;
    file.set_modified(mtime)?;
    Ok(file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?)
}

/// Unpack a file alone as the file `dest`, or a directory's contents into
/// the directory `dest` (made if missing), each entry of its mode and
/// mtime, owned by this process's user. A directory's mode is set once all in it is written, so one
/// without write permission is filled first. A device or fifo is skipped,
/// an error naming it once the rest is written. Nothing goes outside
/// `dest`: a name with `..`, or through a symlink, fails.
fn unpack(input: impl Read, dest: &Path) -> Result<(), Box<dyn Error>> {
    let (mut dirs, mut skipped) = (Vec::new(), Vec::new());
    let mut made = HashSet::new();
    read_records(input, |path, record, data| {
        let target = place(dest, path, &made)?;
        let FileHeader { mode, mtime, size, .. } = record.file;
        match record.kind {
            DIR => {
                if !fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
                    fs::create_dir(&target)?;
                }
                made.insert(target.clone());
                dirs.push((target, mode, mtime));
            }
            FILE => save(&target, data, mode, mtime)?,
            SYMLINK | LINK => {
                let mut names = [0; libc::PATH_MAX as usize];
                let link = read_path(data, &mut names, size as usize)?;
                if record.kind == LINK {
                    fs::hard_link(place(dest, link, &made)?, &target)?;
                } else {
                    std::os::unix::fs::symlink(link, &target)?;
                }
            }
            _ => skipped.push(path.display().to_string()),
        }
        Ok(())
    })?;
    for (dir, mode, mtime) in dirs.into_iter().rev() {
        restore_metadata(File::open(dir)?, mode, mtime)?;
    }
    none_skipped(&skipped)
}

/// Visit a directory or layer in order, skipping unread bytes of each entry.
pub fn read_records(
    input: impl Read,
    mut visit: impl FnMut(&Path, Record, &mut dyn Read) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let mut input = BufReader::new(input);
    let mut names = [0; libc::PATH_MAX as usize];
    loop {
        let mut bytes = [0; Record::LEN];
        input.read_exact(&mut bytes)?;
        let record = Record::decode(bytes);
        if record.kind == END {
            return Ok(());
        }
        let path = read_path(&mut input, &mut names, record.path_len)?;
        let mut data = input.by_ref().take(record.file.size);
        visit(path, record, &mut data)?;
        io::copy(&mut data, &mut io::sink())?;
    }
}

fn read_path<'a>(input: &mut dyn Read, buf: &'a mut [u8], size: usize) -> io::Result<&'a Path> {
    let name = buf.get_mut(..size).ok_or(io::ErrorKind::InvalidData)?;
    input.read_exact(name)?;
    Ok(Path::new(OsStr::from_bytes(name)))
}

/// Where a directory entry `name` goes, `base` standing for the
/// directory: an error if it has `..` or a root, or passes through a
/// symlink (one an earlier entry made); directories `made` (or found
/// there) by this unpack need no check.
fn place(base: &Path, name: &Path, made: &HashSet<PathBuf>) -> Result<PathBuf, Box<dyn Error>> {
    let outside = || format!("{}: not under {}", name.display(), base.display());
    let mut target = base.to_owned();
    let mut parts = name.components();
    loop {
        // `base` too, as an entry for the directory itself may be a symlink;
        // and the entry's own, as a file written there would follow it.
        if !made.contains(&target) && target.is_symlink() {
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

    fn records(entries: &[(&str, u8, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, kind, data) in entries {
            let mode = if kind == DIR { 0o555 } else { 0o644 };
            let file =
                FileHeader { mode, mtime: 1000, size: data.len() as u64, ..Default::default() };
            let record = Record { kind, path_len: name.len(), file };
            out.extend(record.encode());
            out.extend(name.as_bytes());
            out.extend(data.as_bytes());
        }
        out.extend(Record::default().encode());
        out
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
            write_records(&upload.entries, true, &mut bytes).unwrap();
            let copy = dir.join("copy");
            fs::create_dir_all(&copy).unwrap();
            unpack(&bytes[..], &copy).unwrap();
            assert_eq!(read(copy.join("file")), expected);
        }
        let changed = Upload::from_path(&path).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("other", &path).unwrap();
        fs::write(dir.join("other"), "outside").unwrap();
        assert!(write_records(&changed.entries, true, &mut io::sink()).is_err());
        remove(&dir);
    }

    /// One file goes to a file: a new one, or one there, replaced; of its
    /// entry's mode and mtime.
    #[test]
    fn a_file_as_a_file() {
        let dir = scratch("file");
        let hosts = records(&[("", FILE, "127.0.0.1\n")]);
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
        remove(&dir);
    }

    /// A directory is its contents: in a new directory, or into one there
    /// (what it had kept); with its symlinks, its hard links (to the
    /// tree's own), and its modes and mtimes, one without write
    /// permission filled first.
    #[test]
    fn a_directory_as_its_contents() {
        let dir = scratch("tree");
        let tree = records(&[
            (".", DIR, ""),
            ("f", FILE, "f"),
            ("s", DIR, ""),
            ("s/g", FILE, "g"),
            ("s", DIR, ""),
            ("l", SYMLINK, "s/g"),
            ("h", LINK, "f"),
            (".", DIR, ""),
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
    /// guest's stream may have), the error naming it, the rest written.
    #[test]
    fn devices_and_fifos_skipped() {
        let dir = scratch("skipped");
        let tree =
            records(&[(".", DIR, ""), ("p", FIFO, "data"), ("f", FILE, "f"), ("null", CHAR, "")]);
        let why = unpack(&tree[..], &dir.join("d")).unwrap_err().to_string();
        assert!(why.ends_with(": p, null"), "{why}");
        assert_eq!(read(dir.join("d/f")), "f");
        assert!(!dir.join("d/p").exists() && !dir.join("d/null").exists());
        remove(&dir);
    }

    /// Nothing goes outside the destination: not through a symlink the
    /// stream made, nor by `..` or a root, nor by a file's second entry.
    #[test]
    fn nothing_outside_the_destination() {
        let dir = scratch("outside");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        let out = outside.to_str().unwrap();
        let through = records(&[(".", DIR, ""), ("l", SYMLINK, out), ("l/x", FILE, "x")]);
        assert!(unpack(&through[..], &dir.join("a")).is_err());
        let itself = records(&[("d", SYMLINK, out), ("x", FILE, "x")]);
        assert!(unpack(&itself[..], &dir.join("e")).is_err());
        let over = records(&[(".", DIR, ""), ("l", SYMLINK, out), ("l", DIR, "")]);
        assert!(unpack(&over[..], &dir.join("f")).is_err());
        let mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o7777;
        assert_ne!(mode, 0o555, "a directory entry over a symlink chmods its target");
        let linked = records(&[(".", DIR, ""), ("h", LINK, "../outside/x")]);
        assert!(unpack(&linked[..], &dir.join("g")).is_err());
        let up = records(&[(".", DIR, ""), ("../outside/x", FILE, "")]);
        assert!(unpack(&up[..], &dir.join("b")).is_err());
        let rooted = records(&[(".", DIR, ""), (&format!("{out}/x"), FILE, "x")]);
        assert!(unpack(&rooted[..], &dir.join("c")).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        remove(&dir);
    }
}
