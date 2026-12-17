//! What our init's tools move between the host and the guest
//! (picobox-init's dump.rs and load.rs): the stream of files `/pbox-init
//! dump` writes and `load` reads, an entry after another, and the records
//! of the kernel's /proc/diff, which `dump --changed` reads.

/// An entry of the stream: its head (`LEN` bytes, these fields), its path
/// (no leading `/`), then its data: a file's bytes, a symlink's target, a
/// hard link's first name (an earlier entry's path), or none. A head of
/// kind `END` ends the stream.
pub struct Entry {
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

impl Entry {
    /// Its head's bytes: its kind, then each field in its order,
    /// little-endian.
    pub const LEN: usize = 33;

    pub fn bytes(&self) -> [u8; Entry::LEN] {
        let mut bytes = [0; Entry::LEN];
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

    pub fn of(bytes: &[u8; Entry::LEN]) -> Entry {
        let mut at = 1;
        let mut field = |n: usize| {
            let mut v = [0; 8];
            v[..n].copy_from_slice(&bytes[at..at + n]);
            at += n;
            u64::from_le_bytes(v)
        };
        // A struct's fields are evaluated in the order written: the stream's.
        Entry {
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
