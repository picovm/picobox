//! The VM API's wire format, the API socket's: messages as our init's
//! are (picobox-abi's `init`: a type byte, a u32 length, then the payload,
//! little-endian), a request's type one of `request`'s, a reply's one of `reply`'s.

use crate::Exec;
use crate::counts::Counts;
use picobox_abi::control::{HEAD, head, payload_len};
use std::io::{self, Read};

/// A command's ask: init's EXEC message (the directory and the user spec,
/// each empty for the environment's; the arguments; the variables to add),
/// which the server puts through to init as it is, as it does the STDIN
/// messages after it (at most `MOST_STDIN` bytes each, an empty one last);
/// `flags`, `TERMINAL` and `COUNTED`, or 0. A NUL in a string is EINVAL,
/// as execve has no way to pass one.
pub(super) fn exec(exec: &Exec, flags: u8) -> io::Result<Vec<u8>> {
    let Exec { cwd, user, argv, env } = exec;
    let mut strings = [cwd, user].into_iter().chain(argv).chain(env);
    if strings.any(|s| s.contains('\0')) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(exec.message(flags))
}

/// An EXEC's flag for the server alone (`pbox exec --stat`): the
/// command's guest instructions and branches, counted until it exits,
/// follow its `EXITED`.
pub const COUNTED: u8 = 1 << 7;

/// Whether the EXEC whose payload is `payload` is counted, `COUNTED`
/// then taken off, so a counted command's journal is an uncounted one's.
pub(super) fn uncounted(payload: &mut [u8]) -> bool {
    let Some(flags) = payload.first_mut() else { return false };
    let counted = *flags & COUNTED != 0;
    *flags &= !COUNTED;
    counted
}

/// What an `EXITED` says of a command.
#[derive(Debug, PartialEq)]
pub struct Exited {
    /// Its exit code.
    pub code: i32,
    /// The journal index after it.
    pub index: u64,
    /// Its guest counts, if it was counted.
    pub counts: Option<Counts>,
}

/// `EXITED`'s payload: `code`, init's (an i32, the guest's bytes), the
/// index, then the counts as JSON if the command was counted (nothing if
/// not).
pub(super) fn exited(code: &[u8], index: u64, counts: Option<Counts>) -> Vec<u8> {
    let counts = counts.map_or_default(|c| serde_json::to_vec(&c).unwrap());
    [code, &index.to_le_bytes(), &counts].concat()
}

/// An `EXITED`'s payload (`exited`) read back; None if it is cut short.
pub(super) fn read_exited(payload: &[u8]) -> Option<Exited> {
    let (code, rest) = payload.split_first_chunk()?;
    let (index, rest) = rest.split_first_chunk()?;
    let counts = match rest {
        [] => None,
        json => Some(serde_json::from_slice(json).ok()?),
    };
    let (code, index) = (i32::from_le_bytes(*code), u64::from_le_bytes(*index));
    Some(Exited { code, index, counts })
}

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
/// A letter means one thing across the API and init's messages
/// (picobox-abi's `control`): an exec's is init's EXEC, and no other is
/// one of init's.
pub(super) mod request {
    pub(in crate::env) use picobox_abi::control::EXEC;
    pub(in crate::env) const BRANCH: u8 = b'b';
    pub(in crate::env) const SNAPSHOT: u8 = b'n';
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
/// or `STDERR`, then `EXITED` (`exited`); a stop's, `TAKEN` once the
/// server has taken it, `STOPPED` once it has ended, its journal whole; a
/// branch's, a snapshot's, or a checkpoint's, from each child that makes
/// one, `MADE` and its name (a checkpoint's path) once it is there, whole,
/// or else why not (`STDERR`). As a request's, a letter means one thing
/// across the API and init's messages: `EXITED` is init's, its payload
/// init's code and more.
pub(super) mod reply {
    pub(in crate::env) use picobox_abi::control::EXITED;
    pub(in crate::env) const STDOUT: u8 = b'o';
    pub(in crate::env) const STDERR: u8 = b'r';
    pub(in crate::env) const TAKEN: u8 = b't';
    pub(in crate::env) const STOPPED: u8 = b's';
    pub(in crate::env) const MADE: u8 = b'm';
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counts::Count;

    /// An `EXITED` reads back as written, each count or none; one cut
    /// short, or with bytes after its counts, is none.
    #[test]
    fn exited_reads_back() {
        let code = 3i32.to_le_bytes();
        let counts = |instructions, branches| Some(Counts { instructions, branches });
        let all = [
            None,
            counts(Count::Counted(1 << 40), Count::Counted(5)),
            counts(Count::Counted(9), Count::Unavailable),
            counts(Count::Unavailable, Count::Unavailable),
            counts(Count::Multiplexed, Count::Multiplexed),
        ];
        for counts in all {
            let payload = exited(&code, 7, counts);
            assert_eq!(read_exited(&payload), Some(Exited { code: 3, index: 7, counts }));
        }
        let counted = exited(&code, 7, counts(Count::Counted(5), Count::Counted(2)));
        assert_eq!(read_exited(&counted[..counted.len() - 1]), None);
        assert_eq!(read_exited(&counted[..11]), None);
        let unknown = [&exited(&code, 7, None)[..], &[3]].concat();
        assert_eq!(read_exited(&unknown), None);
    }

    /// A counted EXEC, its flag taken off, is an uncounted one's bytes.
    #[test]
    fn a_counted_exec_reaches_init_as_an_uncounted_one() {
        let command = Exec { cwd: "/".into(), argv: vec!["true".into()], ..Exec::default() };
        let mut counted = exec(&command, COUNTED).unwrap();
        let plain = exec(&command, 0).unwrap();
        assert!(uncounted(&mut counted[HEAD..]));
        assert_eq!(counted, plain);
        assert!(!uncounted(&mut counted[HEAD..]));
    }
}
