//! The VM API's wire format, the API socket's: messages as our init's
//! are (picobox-init: a type byte, a u32 length, then the payload,
//! little-endian), an ask's type an `Ask`, a reply's a `Reply`.

use crate::stat::Count;
use picobox_init::{COUNTS, EXEC, FLAGS, HEAD, head};
use std::io::{self, Read};

/// A command's ask: init's EXEC message (the directory and its user, each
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

/// The arguments of the EXEC whose payload is `payload` (`exec`'s),
/// for people to read (`Doing`).
pub fn argv(payload: &[u8]) -> Vec<String> {
    let Some(argc) = payload.get(FLAGS..FLAGS + 4) else { return Vec::new() };
    let argc = u32::from_le_bytes(argc.try_into().unwrap()) as usize;
    let strings = payload.get(FLAGS + COUNTS..).unwrap_or_default().split(|&b| b == 0);
    // After the directory and the user.
    strings.skip(2).take(argc).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

/// An EXEC's flag for the server alone (`pbox exec --stat`): the
/// command's guest instructions, counted until it exits, follow its
/// `Exited`.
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

/// What an `Exited` says: the command's exit code, the journal index
/// after it, and its count, if it was counted.
pub type Exited = (i32, u64, Option<Count>);

/// An `Exited`'s count's tags, after its index (none: not counted).
const COUNTED_TAG: u8 = 0;
const UNAVAILABLE_TAG: u8 = 1;
const MULTIPLEXED_TAG: u8 = 2;

/// `Exited`'s payload: `code`, init's (an i32, the guest's bytes), the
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

/// An `Exited`'s code, index, and count (`exited`); None if it is cut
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
    let len = u32::from_le_bytes(head[1..].try_into().unwrap()) as usize;
    if len > MOST_PAYLOAD {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0; len];
    from.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

/// The copies a branch's payload asks for, a u32; none if it is no
/// u32.
pub(super) fn copies(payload: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(payload.try_into().ok()?))
}

/// What a client asks of the API socket, its first message's type
/// (the variant's value: `ask as u8`), its payload empty but an exec's,
/// a branch's, and a checkpoint's.
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum Ask {
    /// Run a command (`exec`).
    Exec = EXEC,
    /// Copies of the environment or snapshot, how many its payload's
    /// u32 says (`copies`).
    Branch = b'b',
    Snapshot = b'k',
    /// Write a checkpoint (a recorded environment's) to a new file beside
    /// its journal, named by the payload (`Snapshot::checkpoint`).
    Checkpoint = b'c',
    Stop = b's',
}

impl Ask {
    /// Every variant: one left out reads as no ask, its request dropped.
    const ALL: [Ask; 5] = [Ask::Exec, Ask::Branch, Ask::Snapshot, Ask::Checkpoint, Ask::Stop];

    pub(super) fn from(byte: u8) -> Option<Ask> {
        Self::ALL.into_iter().find(|&ask| ask as u8 == byte)
    }
}

/// The server's replies' types: a command's output as it comes, `Stdout`
/// or `Stderr`, the bytes, then `Exited`, an i32 code and a u64 index
/// (and a counted command's count: `exited`);
/// a stop's, `Taken` once the server has taken it, `Stopped` once it has
/// ended, its journal whole; a checkpoint's, `Written` once its file is
/// whole; all three empty. (A branch's or a snapshot's reply is each
/// copy's name, a line each, as it is.)
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum Reply {
    Stdout = b'o',
    Stderr = b'e',
    Exited = b'x',
    Taken = b't',
    Stopped = b's',
    Written = b'w',
}

impl Reply {
    const ALL: [Reply; 6] =
        [Reply::Stdout, Reply::Stderr, Reply::Exited, Reply::Taken, Reply::Stopped, Reply::Written];

    pub(super) fn from(byte: u8) -> Option<Reply> {
        Self::ALL.into_iter().find(|&reply| reply as u8 == byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `Exited` reads back as written, each count or none; one cut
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
        assert_eq!(super::argv(&message[HEAD..]), argv);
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
