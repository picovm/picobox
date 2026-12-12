//! The VM API's wire format, the API socket's: messages as our init's
//! are (picobox-init: a type byte, a u32 length, then the payload,
//! little-endian), a request's type one of `request`'s, a reply's one of `reply`'s.

use crate::counts::Count;
use picobox_init::{HEAD, head, payload_len};
use std::io::{self, Read};

/// A command's ask: init's EXEC message (the directory and the user spec, each
/// empty for the environment's; the arguments; the variables to add), which the server
/// puts through to init as it is, as it does the STDIN messages after it
/// on the connection (its stdin, at most `MOST_STDIN` bytes each, an empty
/// one last); `flags` its flags, `TERMINAL` (on a terminal) and `COUNTED`
/// (its guest instructions counted), or 0. A NUL in a string is EINVAL,
/// as execve has no way to pass one.
pub(super) fn exec(
    cwd: &str,
    user: &str,
    argv: &[String],
    env: &[String],
    flags: u8,
) -> io::Result<Vec<u8>> {
    let mut strings = [cwd, user].into_iter().chain(argv.iter().chain(env).map(String::as_str));
    if strings.any(|s| s.contains('\0')) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(crate::exec_message(flags, cwd, user, argv, env))
}

/// An EXEC's flag for the server alone (`pbox exec --stat`): the
/// command's guest instructions, counted until it exits, follow its
/// `EXITED`.
pub const COUNTED: u8 = 1 << 7;

/// Whether the EXEC whose payload is `payload` is counted, `COUNTED`
/// then taken off: init ignores the bit, but without it a counted
/// command's EXEC, and so its journal, is byte for byte an uncounted
/// one's.
pub(super) fn uncounted(payload: &mut [u8]) -> bool {
    let Some(flags) = payload.first_mut() else { return false };
    let counted = *flags & COUNTED != 0;
    *flags &= !COUNTED;
    counted
}

/// What an `EXITED` says: the command's exit code, the journal index
/// after it, and its count, if it was counted.
pub type Exited = (i32, u64, Option<Count>);

/// An `EXITED`'s count's tags, after its index (none: not counted).
const COUNTED_TAG: u8 = 0;
const UNAVAILABLE_TAG: u8 = 1;
const MULTIPLEXED_TAG: u8 = 2;

/// `EXITED`'s payload: `code`, init's (an i32, the guest's bytes), the
/// index, and the count, if the command was counted: its tag, then a
/// count's u64.
pub(super) fn exited(code: &[u8], index: u64, count: Option<Count>) -> Vec<u8> {
    let count = match count {
        None => vec![],
        Some(Count::Counted(n)) => [&[COUNTED_TAG][..], &n.to_le_bytes()].concat(),
        Some(Count::Unavailable) => vec![UNAVAILABLE_TAG],
        Some(Count::Multiplexed) => vec![MULTIPLEXED_TAG],
    };
    [code, &index.to_le_bytes(), &count].concat()
}

/// An `EXITED`'s code, index, and count (`exited`); None if it is cut
/// short.
pub(super) fn read_exited(payload: &[u8]) -> Option<Exited> {
    let (code, rest) = payload.split_first_chunk()?;
    let (index, rest) = rest.split_first_chunk()?;
    let count = match rest.split_first() {
        None => None,
        Some((&COUNTED_TAG, n)) => Some(Count::Counted(u64::from_le_bytes(n.try_into().ok()?))),
        Some((&UNAVAILABLE_TAG, _)) => Some(Count::Unavailable),
        Some((&MULTIPLEXED_TAG, _)) => Some(Count::Multiplexed),
        Some(_) => return None,
    };
    Some((i32::from_le_bytes(*code), u64::from_le_bytes(*index), count))
}

/// The most bytes a client's STDIN message carries: the server reads each
/// whole before putting it through, and ends the command of a client that
/// sends one longer.
pub(super) const MOST_STDIN: usize = 64 << 10;

/// A message of `kind` and `payload`.
pub(super) fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
    [&head(kind, payload.len())[..], payload].concat()
}

/// The most a message's payload holds on the API socket: an EXEC's
/// strings fill init's 2 MiB room at most; one longer is refused before
/// anything is taken for it.
const MOST_PAYLOAD: usize = 4 << 20;

/// The next message from `from`, its type and payload; one past
/// `MOST_PAYLOAD` is an error.
pub(super) fn read_message(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; HEAD];
    from.read_exact(&mut head)?;
    let len = payload_len(&head);
    if len > MOST_PAYLOAD {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0; len];
    from.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

/// What a client asks of the API socket: its first message's type, its
/// payload empty but an exec's, a branch's, and a checkpoint's (`Ask`).
pub(super) mod request {
    pub(in crate::env) use picobox_init::EXEC;
    pub(in crate::env) const BRANCH: u8 = b'b';
    pub(in crate::env) const SNAPSHOT: u8 = b'k';
    pub(in crate::env) const CHECKPOINT: u8 = b'c';
    pub(in crate::env) const STOP: u8 = b's';
}

/// A client's ask, read whole.
pub(super) enum Ask {
    /// Run a command (`exec`): its EXEC's payload.
    Exec(Vec<u8>),
    /// Copies of the environment or snapshot, so many (the payload's u32).
    Branch(u32),
    Snapshot,
    /// Write a checkpoint (a recorded environment's) to a new file beside
    /// its journal, named by the payload (`Snapshot::checkpoint`).
    Checkpoint(Vec<u8>),
    /// A stop, the client told `TAKEN`.
    Stop,
}

impl Ask {
    /// The ask a message of `kind` and `payload` is, if any a server takes.
    pub(super) fn read(kind: u8, payload: Vec<u8>) -> Option<Ask> {
        Some(match kind {
            request::EXEC => Ask::Exec(payload),
            request::BRANCH => Ask::Branch(u32::from_le_bytes(payload.try_into().ok()?)),
            request::SNAPSHOT => Ask::Snapshot,
            request::CHECKPOINT => Ask::Checkpoint(payload),
            request::STOP => Ask::Stop,
            _ => return None,
        })
    }
}

/// The server's replies' types: a command's output as it comes, `STDOUT`
/// or `STDERR`, the bytes, then `EXITED`, an i32 code and a u64 index
/// (and a counted command's count: `exited`);
/// a stop's, `TAKEN` once the server has taken it, `STOPPED` once it has
/// ended, its journal whole; a checkpoint's, `TAKEN` and the file's path
/// once it is made, `WRITTEN` once it is whole; the rest empty. (A
/// branch's or a snapshot's reply is each copy's name, a line each, as it
/// is.)
pub(super) mod reply {
    pub(in crate::env) const STDOUT: u8 = b'o';
    pub(in crate::env) const STDERR: u8 = b'e';
    pub(in crate::env) const EXITED: u8 = b'x';
    pub(in crate::env) const TAKEN: u8 = b't';
    pub(in crate::env) const STOPPED: u8 = b's';
    pub(in crate::env) const WRITTEN: u8 = b'w';
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `EXITED` reads back as written, each count or none; one cut
    /// short, or with a tag no count has, is none.
    #[test]
    fn exited_reads_back() {
        let code = 3i32.to_le_bytes();
        let counts = [
            None,
            Some(Count::Counted(1 << 40)),
            Some(Count::Unavailable),
            Some(Count::Multiplexed),
        ];
        for count in counts {
            let payload = exited(&code, 7, count);
            assert_eq!(read_exited(&payload), Some((3, 7, count)));
        }
        let counted = exited(&code, 7, Some(Count::Counted(5)));
        assert_eq!(read_exited(&counted[..counted.len() - 1]), None);
        assert_eq!(read_exited(&counted[..11]), None);
        let unknown = [&exited(&code, 7, None)[..], &[3]].concat();
        assert_eq!(read_exited(&unknown), None);
    }

    /// An EXEC's arguments read back, not its directory, user, or
    /// variables.
    #[test]
    fn an_execs_arguments_read_back() {
        let argv = ["echo".to_string(), "two words".to_string()];
        let message = exec("/tmp", "nobody", &argv, &["A=1".to_string()], 0).unwrap();
        assert_eq!(crate::argv(&message[HEAD..]), argv);
    }

    /// A counted EXEC, its flag taken off, is an uncounted one's bytes.
    #[test]
    fn a_counted_exec_reaches_init_as_an_uncounted_one() {
        let argv = ["true".to_string()];
        let mut counted = exec("/", "", &argv, &[], COUNTED).unwrap();
        let plain = exec("/", "", &argv, &[], 0).unwrap();
        assert!(uncounted(&mut counted[HEAD..]));
        assert_eq!(counted, plain);
        assert!(!uncounted(&mut counted[HEAD..]));
    }
}
