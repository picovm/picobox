//! The records of the environments and snapshots, `run/<name>.json` beside
//! their API sockets: made, listed (`pbox ps`), and removed, a dead
//! server's too (`sweep`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

/// Where images live: one place whatever directory `pbox` runs in, as docker's;
/// `$XDG_DATA_HOME/picobox`, else `~/.local/share/picobox`.
pub fn data_dir() -> PathBuf {
    let share = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/share"),
    };
    share.join("picobox")
}

/// The name of the environment or snapshot whose API socket is `socket`.
pub fn name_of(socket: &Path) -> &str {
    socket.file_stem().unwrap().to_str().unwrap()
}

/// `result`, with None for a file that isn't there.
pub fn if_there<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// An API socket listening at `path`, a new name: bound (and listening)
/// under a name of its own first, then linked there, so it is never at
/// `path` between its bind and its listen, when a connect is refused as at
/// a dead server's (`Socket::connect`); a name taken fails the link.
fn listen(path: &Path) -> io::Result<UnixListener> {
    let bound = path.with_extension(format!("{}.new", process::id()));
    let listener = UnixListener::bind(&bound)?;
    link_aside(&bound, path)?;
    Ok(listener)
}

/// Link the file `aside` at `path`, then remove it: a name taken fails the
/// link.
fn link_aside(aside: &Path, path: &Path) -> io::Result<()> {
    let linked = fs::hard_link(aside, path);
    fs::remove_file(aside)?;
    linked
}

/// A copy's (a branch's or a snapshot's) source and the index it was
/// copied at.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Parent {
    pub name: String,
    pub index: u64,
}

/// An environment's or a snapshot's record, `<name>.json` beside its API
/// socket (`write_record`), with its server's memory as it is listed
/// (`list`): as its file holds it.
#[derive(Serialize, Deserialize)]
pub struct Listing {
    pub name: String,
    /// Its image's reference (`pbox run`'s), or `sha256:<digest>` for a
    /// replay or a restore (all a journal or checkpoint names); a copy's
    /// is its source's.
    pub image: String,
    /// The manifest the VM actually booted, even if the name has moved.
    pub digest: Option<String>,
    /// Its server's process, and when that process started, in clock
    /// ticks since boot (`pid_start`): one given the pid since has another.
    pub pid: u32,
    pub pid_start: u64,
    /// When its server started, in seconds since 1970.
    pub started: u64,
    /// A copy's source; none for one started, replayed, or restored.
    pub parent: Option<Parent>,
    /// Where its servers are on the host (`address.rs`'s `reserve_address`), if
    /// anywhere.
    pub addr: Option<Ipv4Addr>,
    /// A copy's listeners that aren't the host's (`branch.rs`'s
    /// `listen_again`), why each isn't: the guest's alone.
    pub unreachable: Vec<String>,
    /// Its server's resident memory (VmRSS) as it is listed, in bytes (0 in
    /// the record's file): the guest RAM it has touched, what it shares with
    /// its copies counted in each.
    pub memory: u64,
}

/// This process's record as the server of the API socket `socket`,
/// `<name>.json` beside it, written before the socket is bound, so a
/// socket always has one: aside, then linked into place whole; a name
/// taken fails the link.
fn write_record(
    socket: &Path,
    image: &str,
    hex: &str,
    parent: Option<Parent>,
    addr: Option<Ipv4Addr>,
    unreachable: &[String],
) -> io::Result<()> {
    let pid = process::id();
    let status = Listing {
        name: name_of(socket).to_owned(),
        image: image.to_owned(),
        digest: Some(format!("sha256:{hex}")),
        pid,
        pid_start: pid_start(pid).ok_or_else(|| io::Error::other("no /proc/self/stat"))?,
        started: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
        parent,
        addr,
        unreachable: unreachable.to_vec(),
        memory: 0, // read from /proc as it is listed
    };
    let aside = socket.with_extension(format!("{pid}.json.new"));
    fs::write(&aside, serde_json::to_vec(&status)?)?;
    link_aside(&aside, &socket.with_extension("json"))
}

/// The API socket at `path` (`listen`), its record written first
/// (`write_record`), so a socket always has one: removed if the bind fails.
pub fn listen_with_record(
    path: &Path,
    image: &str,
    hex: &str,
    parent: Option<Parent>,
    addr: Option<Ipv4Addr>,
    unreachable: &[String],
) -> io::Result<UnixListener> {
    let _lock = lock(path.parent().unwrap())?;
    write_record(path, image, hex, parent, addr, unreachable)?;
    listen(path).inspect_err(|_| _ = fs::remove_file(path.with_extension("json")))
}

/// Held, until dropped, to make or remove a server's record and socket in
/// `run`. Whether a server is gone is looked at under it, as its name may
/// be another start's since.
fn lock(run: &Path) -> io::Result<File> {
    let lock = File::create(run.join("lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Remove this server's own API socket `socket` and its record: left for a
/// `sweep` if the lock can't be opened (EMFILE).
pub fn remove_own(socket: &Path) {
    if let Ok(_lock) = lock(socket.parent().unwrap()) {
        remove_with_record(socket);
    }
}

/// Remove the API socket `socket` and its record (or the record alone, given
/// its path) if their server has gone (`listed`).
pub fn remove_gone(socket: &Path) -> io::Result<()> {
    let _lock = lock(socket.parent().unwrap())?;
    if listed(&socket.with_extension("json")).is_none() {
        remove_with_record(socket);
    }
    Ok(())
}

/// Remove the API socket `socket` and its record, if they are there, under
/// the `lock`.
fn remove_with_record(socket: &Path) {
    let _ = fs::remove_file(socket.with_extension("json"));
    let _ = fs::remove_file(socket);
}

/// List live environments and snapshots, removing stale files as we go.
pub fn list(data: &Path) -> io::Result<Vec<Listing>> {
    let mut all = Vec::new();
    sweep(data, |status| all.push(status))?;
    Ok(all)
}

/// Report each live server once and return the paths removed. A socket
/// and its record share a name, but either may be missing.
pub fn sweep(data: &Path, mut live: impl FnMut(Listing)) -> io::Result<Vec<PathBuf>> {
    let Some(entries) = if_there(fs::read_dir(data.join("run")))? else {
        return Ok(Vec::new());
    };
    let mut servers = HashMap::new();
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let kind = path.extension().and_then(|kind| kind.to_str());
        if !matches!(kind, Some("sock" | "json")) {
            continue;
        }
        let record = path.with_extension("json");
        let up = servers.entry(record).or_insert_with_key(|record| {
            let Some(status) = listed(record) else { return false };
            live(status);
            true
        });
        if !*up {
            files.push(path);
        }
    }
    // A name may have been reused since the scan. Recheck under the lock.
    for file in &files {
        remove_gone(file)?;
    }
    files.retain(|file| !file.exists());
    Ok(files)
}

/// The record at `path`, if its server is there: its pid is a process
/// that started when the record's did, and not a zombie. Read from /proc
/// alone: a connect to the socket would wake the guest, adding responses
/// to its journal. One whose server is still starting is there.
pub(crate) fn listed(path: &Path) -> Option<Listing> {
    let mut listing: Listing = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if pid_start(listing.pid) != Some(listing.pid_start) {
        return None;
    }
    listing.memory = resident(listing.pid)?;
    Some(listing)
}

/// When process `pid` started, in clock ticks since boot (its stat's 22nd
/// field); None if there is no such process.
fn pid_start(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The fields from the third on, after the name (which may hold
    // spaces) in parentheses.
    let (_, fields) = stat.rsplit_once(") ")?;
    fields.split(' ').nth(22 - 3)?.parse().ok()
}

/// Process `pid`'s resident memory (its VmRSS), in bytes; None if there
/// is no such process, or it is a zombie, which has none.
fn resident(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kib: u64 = rss.trim().strip_suffix(" kB")?.parse().ok()?;
    Some(kib << 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// A record is listed while its pid is the process that wrote it, and
    /// not once that pid is another's (its start differs) or no process's;
    /// `list` then removes it and its socket. One with no socket yet (its
    /// server starting) is listed.
    #[test]
    fn a_record_is_its_servers_alone() {
        let run = std::env::temp_dir().join(format!("pbox-records-{}", process::id()));
        let _ = fs::remove_dir_all(&run);
        fs::create_dir_all(run.join("run")).unwrap();
        let socket = run.join("run/env.sock");
        let addr = Some(Ipv4Addr::new(127, 0, 81, 9));
        let unreachable = ["port 80 isn't reachable in the copy: taken".to_owned()];
        let parent = Some(Parent { name: "parent".into(), index: 7 });
        write_record(&socket, "busybox", "abc", parent.clone(), addr, &unreachable).unwrap();
        let record = socket.with_extension("json");
        let ours = listed(&record).expect("its own record");
        assert_eq!(
            (ours.name.as_str(), ours.image.as_str(), ours.pid),
            ("env", "busybox", process::id())
        );
        assert_eq!((ours.parent, ours.addr), (parent, addr));
        assert_eq!(ours.unreachable, unreachable);
        assert!(ours.memory > 0);
        let mut json: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("digest");
        fs::write(&record, json.to_string()).unwrap();
        assert!(listed(&record).is_some(), "an unknown digest cannot make a live server stale");
        json["pid_start"] = (ours.pid_start + 1).into();
        fs::write(&record, json.to_string()).unwrap();
        assert!(listed(&record).is_none(), "a pid reused since");
        json["pid_start"] = ours.pid_start.into();
        json["pid"] = u32::MAX.into(); // past any pid_max
        fs::write(&record, json.to_string()).unwrap();
        assert!(listed(&record).is_none(), "no such process");
        fs::write(&socket, "").unwrap();
        assert!(list(&run).unwrap().is_empty());
        assert!(!record.exists() && !socket.exists(), "a gone record or its socket left");
        fs::remove_dir_all(&run).unwrap();
    }

    /// `sweep` (`pbox gc`) finds a live server's socket by its record
    /// alone, never connecting (which would wake its guest, responses in
    /// its journal), and a socket whose record's server has gone as gone.
    #[test]
    fn gc_never_connects_to_a_live_socket() {
        let data = std::env::temp_dir().join(format!("pbox-gone-{}", process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.join("run")).unwrap();
        let live = data.join("run/live.sock");
        let listener = listen_with_record(&live, "busybox", "abc", None, None, &[]).unwrap();
        listener.set_nonblocking(true).unwrap();
        let dead = data.join("run/dead.sock");
        drop(listen(&dead).unwrap()); // a socket with no record: its server killed
        let mut names = Vec::new();
        assert_eq!(sweep(&data, |s| names.push(s.name)).unwrap(), [dead]);
        assert_eq!(names, ["live"]);
        remove_gone(&live).unwrap();
        assert!(live.exists() && live.with_extension("json").exists(), "a live server's removed");
        let accepted = listener.accept().map(|_| ()).map_err(|e| e.kind());
        assert_eq!(accepted, Err(io::ErrorKind::WouldBlock), "gc connected to a live server");
        fs::remove_dir_all(&data).unwrap();
    }

    /// A name stopped and at once started again, beside sweeps, keeps the
    /// started one's record and socket: neither a sweep nor the stopping
    /// server removes them, which would leave it running with no way to it.
    #[test]
    fn a_name_started_again_keeps_its_files() {
        let data = std::env::temp_dir().join(format!("pbox-again-{}", process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.join("run")).unwrap();
        // Others to look at: a sweep's time between its look and its removal.
        for other in 0..50 {
            let other = data.join(format!("run/other{other}.sock"));
            write_record(&other, "busybox", "abc", None, None, &[]).unwrap();
        }
        let again = data.join("run/again.sock");
        let start = || listen_with_record(&again, "busybox", "abc", None, None, &[]);
        let lost = std::thread::scope(|scope| {
            let restarts = scope.spawn(|| {
                let mut _listener = start().unwrap();
                (0..500).find(|_| {
                    let stopping = scope.spawn(|| remove_own(&again));
                    // Refused until the stopping one's files have gone.
                    _listener = std::iter::repeat_with(start).find_map(Result::ok).unwrap();
                    stopping.join().unwrap();
                    std::thread::sleep(std::time::Duration::from_micros(200));
                    !(again.exists() && again.with_extension("json").exists())
                })
            });
            while !restarts.is_finished() {
                list(&data).unwrap();
            }
            restarts.join().unwrap()
        });
        assert_eq!(lost, None, "the start whose record or socket was removed");
        fs::remove_dir_all(&data).unwrap();
    }

    /// A stopping server that can't take the lock leaves both its files, for
    /// a sweep: removed without it, they could be another start's.
    #[test]
    fn a_server_without_the_lock_leaves_its_files() {
        let data = std::env::temp_dir().join(format!("pbox-unlocked-{}", process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.join("run/lock")).unwrap(); // a directory: no lock opens
        let socket = data.join("run/own.sock");
        write_record(&socket, "busybox", "abc", None, None, &[]).unwrap();
        let _listener = listen(&socket).unwrap();
        remove_own(&socket);
        assert!(socket.exists() && socket.with_extension("json").exists());
        fs::remove_dir_all(&data).unwrap();
    }

    /// A stopping server removes its files under the lock: between its two,
    /// a sweep could take the socket left, and a start the name, whose new
    /// socket it would then remove.
    #[test]
    fn a_server_removes_its_files_under_the_lock() {
        let data = std::env::temp_dir().join(format!("pbox-own-{}", process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.join("run")).unwrap();
        let socket = data.join("run/own.sock");
        let _listener = listen_with_record(&socket, "busybox", "abc", None, None, &[]).unwrap();
        let held = lock(&data.join("run")).unwrap();
        std::thread::scope(|scope| {
            let stopping = scope.spawn(|| remove_own(&socket));
            std::thread::sleep(std::time::Duration::from_millis(100));
            let is_whole = socket.exists() && socket.with_extension("json").exists();
            drop(held);
            stopping.join().unwrap();
            assert!(is_whole, "removed while another held the lock");
        });
        assert!(!socket.exists() && !socket.with_extension("json").exists());
        fs::remove_dir_all(&data).unwrap();
    }
}
