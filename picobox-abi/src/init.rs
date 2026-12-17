//! The exec protocol between the host and our init (picobox-init's
//! main.rs and serve.rs): messages, each its type (a byte), its payload's
//! length (a u32), and the payload; numbers little-endian. CONTROL
//! (channel 0, init's fd 0) brings the host's (EXEC, STDIN, SIGNAL) and
//! takes init's (STDIN, EXITED).

/// A message's head: its type and its payload's length.
pub const HEAD: usize = 5;

/// A command: its flags (a byte), then its payload (`command`). The first
/// is the entrypoint, whose variables and user every later command's
/// default to; a later one's stdin comes in STDIN.
pub const EXEC: u8 = b'x';
/// The entrypoint's flag: init's child, its stdio /dev/null, while init
/// serves the EXECs after it; without it, exec'd in init's place.
pub const BACKGROUND: u8 = 1;
/// A later command's flag: on a pseudo-terminal, its stdio and controlling
/// terminal.
pub const TERMINAL: u8 = 2;
/// Bytes of stdin for the command running; empty, the end of its input.
/// Init's, always empty: the host's last STDIN taken (written whole to the
/// pipe, or dropped), so its next may come.
pub const STDIN: u8 = b'i';
/// The most bytes a STDIN message carries: init reads each whole before
/// writing it to the pipe, and the host's server ends the command of a
/// client that sends one longer.
pub const MOST_STDIN: usize = 64 << 10;
/// A signal's number (a u32), for the command running: its process group.
pub const SIGNAL: u8 = b'k';
/// Init's: the command ended, its code (an i32: its own, or 128 + the
/// signal that killed it).
pub const EXITED: u8 = b'e';

pub fn head(kind: u8, len: usize) -> [u8; HEAD] {
    let len = (len as u32).to_le_bytes();
    [kind, len[0], len[1], len[2], len[3]]
}

/// The payload's length `head` gives.
pub fn payload_len(head: &[u8; HEAD]) -> usize {
    u32::from_le_bytes(head[1..].try_into().unwrap()) as usize
}

/// An EXEC's payload before its command's: its flags.
pub const FLAGS: usize = 1;
/// A command's payload's counts, before its strings: argv's and the
/// environment's, each a u32.
pub const COUNTS: usize = 8;

/// A command's payload: its argv's and environment's counts, and its
/// strings (the directory, the user spec, the arguments, the variables,
/// each NUL-ended), the rest of the payload.
pub fn command(payload: &[u8]) -> (usize, usize, &[u8]) {
    let count = |i: usize| u32::from_le_bytes(payload[4 * i..][..4].try_into().unwrap()) as usize;
    (count(0), count(1), &payload[COUNTS..])
}

/// Our init's name (picobox-init's binary), a file in the root of our
/// layer over every image.
pub const INIT_NAME: &str = "pbox-init";

/// The PATH init sets when the entrypoint's variables leave it out,
/// Docker's.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The stream of files `/pbox-init dump` writes and `load` reads: an entry
/// is its head (`ENTRY` bytes), its path (no leading `/`), then its data:
/// a file's bytes, a symlink's target, a hard link's first name (an
/// earlier entry's path), or none.
/// A head of kind `END` ends the stream.
pub struct Head {
    pub kind: u8,
    /// Its permission bits (`& 0o7777`).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// In seconds; one before 1970 as 1970.
    pub mtime: u64,
    pub path_len: u32,
    pub len: u64,
}

/// A head's bytes: its kind, then each field in its order, little-endian.
pub const ENTRY: usize = 33;
/// The stream's end, a head of zeros.
pub const END: u8 = 0;
pub const FILE: u8 = b'f';
pub const DIR: u8 = b'd';
pub const SYMLINK: u8 = b'l';
pub const LINK: u8 = b'h';
/// A device or a fifo: its path alone, which no reader copies (an image's
/// /dev is ours).
pub const OTHER: u8 = b'o';
/// A name gone: its path alone, a whiteout in a layer; and /proc/diff's
/// record of one.
pub const DELETED: u8 = b'D';

// /proc/diff: what a run changed in its image, records each a kind, an
// absolute path and a NUL (a name may hold a newline, never a NUL), in no
// order. The kinds are `docker diff`'s letters, but for one difference:
// an `ADDED` record stands for all under it, which has no records of its
// own. A name gone is `DELETED`.
/// A name added (made, linked or renamed in): it and all under it.
pub const ADDED: u8 = b'A';
/// An image entry changed in place (its data, mode, owner or time, or a
/// directory's names): it alone.
pub const CHANGED: u8 = b'C';

impl Head {
    pub fn bytes(&self) -> [u8; ENTRY] {
        let mut bytes = [0; ENTRY];
        bytes[0] = self.kind;
        let (mode, uid, gid) =
            (self.mode.to_le_bytes(), self.uid.to_le_bytes(), self.gid.to_le_bytes());
        let (mtime, path_len, len) =
            (self.mtime.to_le_bytes(), self.path_len.to_le_bytes(), self.len.to_le_bytes());
        let mut at = 1;
        for field in [&mode[..], &uid, &gid, &mtime, &path_len, &len] {
            bytes[at..at + field.len()].copy_from_slice(field);
            at += field.len();
        }
        bytes
    }

    pub fn of(bytes: &[u8; ENTRY]) -> Head {
        let mut at = 1;
        let mut field = |n: usize| {
            let mut v = [0; 8];
            v[..n].copy_from_slice(&bytes[at..at + n]);
            at += n;
            u64::from_le_bytes(v)
        };
        // A struct's fields are evaluated in the order written: the stream's.
        Head {
            kind: bytes[0],
            mode: field(4) as u32,
            uid: field(4) as u32,
            gid: field(4) as u32,
            mtime: field(8),
            path_len: field(4) as u32,
            len: field(8),
        }
    }
}
