//! The VM API's wire format, the control socket's: messages as our init's
//! are (kernook-init: a type byte, a u32 length, then the payload,
//! little-endian), an ask's type an `Ask`, a reply's a `Reply`.

use kernook_init::{EXEC, HEAD, head};
use std::io::{self, Read};

/// A command's ask: init's EXEC message (the directory, empty for the
/// environment's; the arguments; no variables), which the server puts
/// through to init as it is, as it does the STDIN messages after it on the
/// connection (its stdin, at most `MOST_STDIN` bytes each, an empty one
/// last). A NUL in an argument or the directory is EINVAL, as execve has
/// no way to pass one.
pub(super) fn exec(cwd: &str, argv: &[String]) -> io::Result<Vec<u8>> {
    if [cwd].into_iter().chain(argv.iter().map(String::as_str)).any(|s| s.contains('\0')) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(crate::message(EXEC, &[], cwd, argv, &[]))
}

/// The most bytes a client's STDIN message carries: the server reads each
/// whole before putting it through, and ends the command of a client that
/// sends one longer.
pub(super) const MOST_STDIN: usize = 64 << 10;

/// A message of `kind` and `payload`.
pub(super) fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
    [&head(kind, payload.len())[..], payload].concat()
}

/// The next message from `from`, its type and payload.
pub(super) fn read_message(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; HEAD];
    from.read_exact(&mut head)?;
    let mut payload = vec![0; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
    from.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

/// What a client asks of the control socket, its first message's type
/// (the variant's value: `ask as u8`), its payload empty but an exec's.
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum Ask {
    /// Run a command (`exec`).
    Exec = EXEC,
    Branch = b'b',
    Snapshot = b'k',
    /// Write a checkpoint (a recorded environment's).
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
/// or `Stderr`, the bytes, then `Exited`, an i32 code and a u64 position;
/// a stop's, `Taken` once the server has taken it, `Stopped` once it has
/// ended, its journal whole, both empty. (A branch's or a snapshot's reply
/// is the copy's id, and a checkpoint's its stream, as they are.)
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum Reply {
    Stdout = b'o',
    Stderr = b'e',
    Exited = b'x',
    Taken = b't',
    Stopped = b's',
}

impl Reply {
    const ALL: [Reply; 5] =
        [Reply::Stdout, Reply::Stderr, Reply::Exited, Reply::Taken, Reply::Stopped];

    pub(super) fn from(byte: u8) -> Option<Reply> {
        Self::ALL.into_iter().find(|&reply| reply as u8 == byte)
    }
}
