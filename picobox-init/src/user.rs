//! A command's user, as docker's `--user` and an image's USER name it:
//! `name` or `uid`, then `:group` or `:gid` if given, found in the
//! image's /etc/passwd and /etc/group as runc finds them.

use crate::sys::*;
use linux_raw_sys::general::*;

/// A user's `HOME=` variable's name.
const HOME_NAME: &[u8] = b"HOME=";
/// A user's `HOME=` variable: the name, a path of PATH_MAX at most, its NUL.
const HOME_VAR: usize = HOME_NAME.len() + PATH_MAX as usize + 1;

/// A user found: its ids, and its home as a variable (`HOME=`, the path,
/// a NUL), an environment's pointer to it as it is.
pub struct User {
    pub uid: usize,
    pub gid: usize,
    pub home: [u8; HOME_VAR],
}

impl User {
    /// Its ids taken, the group's first, as runc's: what a command then
    /// runs as. Root may take any, and init's children are root until then.
    pub fn take(&self) {
        syscall(__NR_setgid, [self.gid, 0, 0, 0, 0, 0]);
        syscall(__NR_setuid, [self.uid, 0, 0, 0, 0, 0]);
    }
}

/// The user `spec` names (empty: root, as an image without USER runs),
/// `buf` the room each file is read into; or docker's error, on stderr.
/// A user missing from /etc/passwd but named by a number is that uid,
/// in group 0, its home `/`; an empty group is none named.
pub fn find(spec: &[u8], buf: &mut [u8]) -> Result<User, ()> {
    let (name, group) = match spec.iter().position(|&b| b == b':') {
        Some(i) => (&spec[..i], Some(&spec[i + 1..]).filter(|g| !g.is_empty())),
        None => (spec, None),
    };
    let name = if name.is_empty() { b"0" } else { name };
    let mut user = User { uid: 0, gid: 0, home: [0; HOME_VAR] };
    // name:password:uid:gid:gecos:home:shell
    let home = match entry(c"/etc/passwd", name, buf) {
        Some((uid, fields)) => {
            user.uid = uid;
            user.gid = number(fields[3]).unwrap_or(0);
            fields[5]
        }
        None => {
            user.uid = number(name).ok_or_else(|| unknown(b"user ", name, b"passwd"))?;
            b"/"
        }
    };
    let home = if home.len() < PATH_MAX as usize { home } else { b"/" };
    user.home[..HOME_NAME.len()].copy_from_slice(HOME_NAME);
    user.home[HOME_NAME.len()..][..home.len()].copy_from_slice(home);
    // name:password:gid:members
    if let Some(group) = group {
        user.gid = match entry(c"/etc/group", group, buf) {
            Some((gid, _)) => gid,
            None => number(group).ok_or_else(|| unknown(b"group ", group, b"group"))?,
        };
    }
    Ok(user)
}

/// "unable to find <what><name>: no matching entries in <file> file", on
/// stderr: docker's words.
fn unknown(what: &[u8], name: &[u8], file: &[u8]) {
    let parts =
        [&b"unable to find "[..], what, name, b": no matching entries in ", file, b" file\n"];
    for part in parts {
        write_all(2, part);
    }
}

/// The fields of the first line of `path` (a passwd or group file, read
/// into `buf`: what one read gives, to its last whole line) whose name
/// or id (its third field, a number) is `key`, with that id.
fn entry<'a>(
    path: &core::ffi::CStr,
    key: &[u8],
    buf: &'a mut [u8],
) -> Option<(usize, [&'a [u8]; 7])> {
    let flags = (O_RDONLY | O_CLOEXEC) as usize;
    let fd = syscall(__NR_open, [path.as_ptr() as usize, flags, 0, 0, 0, 0]);
    if fd < 0 {
        return None;
    }
    // One read: a file's gives all it can hold of the head at once.
    let n = syscall(__NR_read, [fd as usize, buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0]);
    close(fd as usize);
    let mut got = n.max(0) as usize;
    // A line the read cut is no line: its fields may be cut too.
    if got == buf.len() {
        got = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    }
    for line in buf[..got].split(|&b| b == b'\n') {
        let mut fields = [&b""[..]; 7];
        for (field, part) in fields.iter_mut().zip(line.split(|&b| b == b':')) {
            *field = part;
        }
        let named = fields[0] == key || fields[2] == key;
        if named && let Some(id) = number(fields[2]) {
            return Some((id, fields));
        }
    }
    None
}

/// A decimal id, digits alone, at most runc's 2^31 - 1 (setuid would
/// take 2^32 - 1 as -1, no change: root).
fn number(digits: &[u8]) -> Option<usize> {
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let text = core::str::from_utf8(digits).ok()?;
    text.parse::<i32>().ok().map(|n| n as usize)
}
