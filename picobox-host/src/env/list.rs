//! The records of the environments and snapshots, `run/<name>.json` beside
//! their API sockets, and what lists them (`pbox ps`) and finds a dead
//! server's (`pbox gc`).

use super::{doing_of, name_of};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::mem;
use std::net::Ipv4Addr;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

/// An API socket listening at `path`, a new name: bound (and listening)
/// under a name of its own first, then linked there, so it is never at
/// `path` between its bind and its listen, when a connect is refused as at
/// a dead server's (`client.rs`'s `connect`); a name taken fails the link.
fn listen(path: &Path) -> io::Result<UnixListener> {
    let bound = path.with_extension(format!("{}.new", process::id()));
    let listener = UnixListener::bind(&bound)?;
    let linked = fs::hard_link(&bound, path);
    fs::remove_file(&bound)?;
    linked?;
    Ok(listener)
}

/// An environment's or a snapshot's record, `<name>.json` beside its API
/// socket (`write_record`), with its server's memory as it is listed (`list`).
pub struct Listing {
    pub name: String,
    /// Its image's reference (`pbox run`'s), or `sha256:<digest>` for a
    /// replay or a restore (all a journal or checkpoint names); a copy's
    /// is its source's.
    pub image: String,
    /// Its server's process, and when that process started, in clock
    /// ticks since boot (`pid_start`): one given the pid since has another.
    pub pid: u32,
    pub pid_start: u64,
    /// When its server started, in seconds since 1970.
    pub started: u64,
    /// A copy's (a branch's or a snapshot's) source and the index it
    /// was copied at; none for one started, replayed, or restored.
    pub parent: Option<(String, u64)>,
    /// Where its servers are on the host (`start.rs`'s `hold_address`), if
    /// anywhere.
    pub addr: Option<Ipv4Addr>,
    /// A copy's listeners that aren't the host's (`server.rs`'s
    /// `listen_again`), why each isn't: the guest's alone.
    pub unreachable: Vec<String>,
    /// Its server's resident memory (VmRSS) as it is listed, in bytes (0 in
    /// the record's file): the guest RAM it has touched, what it shares with
    /// its copies counted in each.
    pub memory: u64,
    /// What it has run, its `<name>.doing` (`doing_of`), as it
    /// is listed (null in the record's file, and a snapshot's).
    pub doing: Value,
}

impl Listing {
    /// Its record, as its file holds it (`write_record`, its `memory` 0 there:
    /// `listed` reads it from /proc) and `pbox ps --json` gives it.
    pub fn json(&self) -> Value {
        let parent = self.parent.as_ref();
        let parent = parent.map(|(name, index)| json!({"name": name, "index": index}));
        json!({
            "name": self.name, "image": self.image, "pid": self.pid, "pid_start": self.pid_start,
            "started": self.started, "parent": parent, "addr": self.addr.map(|a| a.to_string()),
            "unreachable": self.unreachable, "memory": self.memory, "doing": self.doing,
        })
    }
}

/// This process's record as the server of the API socket `socket`,
/// `<name>.json` beside it, before the socket is bound (so a socket always
/// has one; one without a socket yet is starting): written aside, then
/// linked into place whole, so no reader sees part of one; a name taken
/// fails the link, as `listen`'s.
fn write_record(
    socket: &Path,
    image: &str,
    parent: Option<(String, u64)>,
    addr: Option<Ipv4Addr>,
    unreachable: &[String],
) -> io::Result<()> {
    let pid = process::id();
    let status = Listing {
        name: name_of(socket).to_owned(),
        image: image.to_owned(),
        pid,
        pid_start: pid_start(pid).ok_or_else(|| io::Error::other("no /proc/self/stat"))?,
        started: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
        parent,
        addr,
        unreachable: unreachable.to_vec(),
        memory: 0, // read from /proc as it is listed
        doing: Value::Null,
    };
    let aside = socket.with_extension(format!("{pid}.json.new"));
    fs::write(&aside, status.json().to_string())?;
    let linked = fs::hard_link(&aside, socket.with_extension("json"));
    fs::remove_file(&aside)?;
    linked
}

/// The API socket at `path` (`listen`), its record written first
/// (`write_record`), so a socket always has one: removed if the bind fails.
pub(super) fn listen_with_record(
    path: &Path,
    image: &str,
    parent: Option<(String, u64)>,
    addr: Option<Ipv4Addr>,
    unreachable: &[String],
) -> io::Result<UnixListener> {
    write_record(path, image, parent, addr, unreachable)?;
    listen(path).inspect_err(|_| _ = fs::remove_file(path.with_extension("json")))
}

/// Remove the API socket `socket` and, first, its record (`write_record`),
/// and what it has run (`doing_of`) unless it was recorded: a
/// recording's stays.
pub(super) fn remove_with_record(socket: &Path) -> io::Result<()> {
    let _ = fs::remove_file(socket.with_extension("json"));
    let data = socket.parent().and_then(Path::parent).unwrap();
    let doing = doing_of(data, name_of(socket));
    if !recorded(&doing) {
        let _ = fs::remove_file(doing);
    }
    fs::remove_file(socket)
}

/// The environments and snapshots in the data directory `data`, by their
/// records (`run/<name>.json`), those whose servers are there (`listed`): a
/// record whose server has gone is removed with its socket, as `ask`
/// removes a refused socket.
pub fn list(data: &Path) -> io::Result<Vec<Listing>> {
    let run = data.join("run");
    let mut all = Vec::new();
    if !run.exists() {
        return Ok(all);
    }
    for entry in fs::read_dir(run)? {
        let path = entry?.path();
        if path.extension() != Some("json".as_ref()) {
            continue;
        }
        match listed(&path) {
            Some(status) => all.push(status),
            None => _ = remove_with_record(&socket_of(&path)),
        }
    }
    Ok(all)
}

/// The records in the data directory `data` whose servers have gone
/// (`listed`), and the API sockets beside such a record or none: what `pbox
/// gc` removes, as a server killed (`--end-with`'s) can't remove its own.
/// By the records alone, as `listed` says why.
pub(crate) fn gone(data: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(entries) = crate::store::if_there(fs::read_dir(data.join("run")))? else {
        return Ok(Vec::new());
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let kind = path.extension().and_then(|kind| kind.to_str());
        let dead = match kind {
            Some("sock" | "snap") => listed(&path.with_extension("json")).is_none(),
            Some("json") => listed(&path).is_none(),
            _ => false,
        };
        if dead {
            files.push(path);
        }
    }
    Ok(files)
}

/// The record at `path`, if its server is there: its pid is a process's
/// that started when the record's did (not another's since), and not a
/// zombie's (which holds no memory). Read from /proc alone: a connect to
/// the socket would wake the guest, a few responses in its journal. One
/// whose socket isn't bound yet, its server starting, is there. None for
/// one removed since too.
pub(crate) fn listed(path: &Path) -> Option<Listing> {
    let json: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let pid = u32::try_from(json["pid"].as_u64()?).ok()?;
    let started_at = json["pid_start"].as_u64()?;
    if pid_start(pid) != Some(started_at) {
        return None;
    }
    let memory = resident(pid)?;
    let parent = match &json["parent"] {
        Value::Null => None,
        parent => Some((parent["name"].as_str()?.to_owned(), parent["index"].as_u64()?)),
    };
    let text = |key: &str| Some(json[key].as_str()?.to_owned());
    Some(Listing {
        name: text("name")?,
        image: text("image")?,
        pid,
        pid_start: started_at,
        started: json["started"].as_u64()?,
        parent,
        addr: json["addr"].as_str().and_then(|addr| addr.parse().ok()),
        unreachable: serde_json::from_value(json["unreachable"].clone()).ok()?,
        memory,
        doing: read_doing(&doing_of(path.parent()?.parent()?, &text("name")?)),
    })
}

/// Whether the environment whose `doing_of` file is `doing` was
/// recorded: its first line names a journal.
fn recorded(doing: &Path) -> bool {
    let Ok(file) = fs::File::open(doing) else { return false };
    let mut first = String::new();
    let _ = io::BufRead::read_line(&mut io::BufReader::new(file), &mut first);
    let first: Value = serde_json::from_str(&first).unwrap_or_default();
    first["journal"].is_string()
}

/// What an environment has run, its `doing_of` file's lines folded:
/// `{"journal", "parent", "running", "done"}`, a copy's source and
/// index (else null), the command running (or null) and
/// those that ended, oldest first, each its start's and end's fields; null
/// for none (a snapshot's, or one gone and not recorded).
pub fn read_doing(file: &Path) -> Value {
    let Ok(text) = fs::read_to_string(file) else { return Value::Null };
    let (mut first, mut running, mut done) = (Value::Null, Value::Null, Vec::new());
    // The last line, if cut short (being written), fails to parse: left out.
    for line in text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
        if line.get("journal").is_some() {
            first = line;
        } else if line.get("argv").is_some() {
            running = line;
        } else if let (Value::Object(ran), Value::Object(end)) = (&mut running, line) {
            ran.extend(end);
            done.push(mem::take(&mut running));
        }
    }
    json!({"journal": first["journal"], "parent": first["parent"], "running": running, "done": done})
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

/// The API socket beside the record `path`: `<name>.snap` if it is
/// there (a snapshot's), else `<name>.sock`.
fn socket_of(path: &Path) -> PathBuf {
    let snap = path.with_extension("snap");
    if snap.exists() { snap } else { path.with_extension("sock") }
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
        write_record(&socket, "busybox", Some(("parent".into(), 7)), addr, &unreachable).unwrap();
        let record = socket.with_extension("json");
        let ours = listed(&record).expect("its own record");
        assert_eq!(
            (ours.name.as_str(), ours.image.as_str(), ours.pid),
            ("env", "busybox", process::id())
        );
        assert_eq!((ours.parent, ours.addr), (Some(("parent".into(), 7)), addr));
        assert_eq!(ours.unreachable, unreachable);
        assert!(ours.memory > 0);
        let mut json: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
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

    /// `gone` (`pbox gc`) finds a live server's socket by its record
    /// alone, never connecting (which would wake its guest, responses in
    /// its journal), and a socket whose record's server has gone as gone.
    #[test]
    fn gc_never_connects_to_a_live_socket() {
        let data = std::env::temp_dir().join(format!("pbox-gone-{}", process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.join("run")).unwrap();
        let live = data.join("run/live.sock");
        let listener = listen_with_record(&live, "busybox", None, None, &[]).unwrap();
        listener.set_nonblocking(true).unwrap();
        let dead = data.join("run/dead.sock");
        drop(listen(&dead).unwrap()); // a socket with no record: its server killed
        assert_eq!(gone(&data).unwrap(), [dead]);
        let accepted = listener.accept().map(|_| ()).map_err(|e| e.kind());
        assert_eq!(accepted, Err(io::ErrorKind::WouldBlock), "gc connected to a live server");
        fs::remove_dir_all(&data).unwrap();
    }

    /// What an environment ran, its lines folded: its journal, each
    /// command's start and end as one, the one running; a last line cut
    /// short (being written) left out.
    #[test]
    fn what_ran_folds_its_lines() {
        let file = std::env::temp_dir().join(format!("pbox-doing-{}", process::id()));
        let lines = [
            r#"{"journal":"/j"}"#,
            r#"{"argv":["true"],"started":1.0,"at":1}"#,
            r#"{"code":0,"ended":2.0,"after":1}"#,
            r#"{"argv":["sleep","9"],"started":3.0,"at":5}"#,
            r#"{"code":1,"ended""#,
        ];
        fs::write(&file, lines.join("\n")).unwrap();
        let doing = read_doing(&file);
        assert!(recorded(&file));
        fs::remove_file(&file).unwrap();
        assert_eq!(doing["journal"], "/j");
        let ran =
            json!({"argv": ["true"], "started": 1.0, "at": 1, "code": 0, "ended": 2.0, "after": 1});
        assert_eq!(doing["done"], json!([ran]));
        assert_eq!(doing["running"]["argv"], json!(["sleep", "9"]));
    }
}
