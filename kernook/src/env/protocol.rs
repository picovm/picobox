//! The VM API's wire format, the control socket's: messages as our init's
//! are (kernook-init: a type byte, a u32 length, then the payload,
//! little-endian), an ask's type an `Ask`, a reply's a `Reply`.

use kernook_init::{EXEC, HEAD, TERMINAL, head};
use std::io::{self, Read};

/// A command's ask: init's EXEC message (the directory, empty for the
/// environment's; the arguments; the variables to add), which the server
/// puts through to init as it is, as it does the STDIN messages after it
/// on the connection (its stdin, at most `MOST_STDIN` bytes each, an empty
/// one last); on a terminal of `terminal`'s rows and columns if given. A
/// NUL in a string is EINVAL, as execve has no way to pass one.
pub(super) fn exec(
    cwd: &str,
    argv: &[String],
    env: &[String],
    terminal: Option<[u16; 2]>,
) -> io::Result<Vec<u8>> {
    let mut strings = [cwd].into_iter().chain(argv.iter().chain(env).map(String::as_str));
    if strings.any(|s| s.contains('\0')) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let options = match terminal {
        Some([rows, columns]) => {
            [&[TERMINAL][..], &rows.to_le_bytes(), &columns.to_le_bytes()].concat()
        }
        None => vec![0],
    };
    Ok(crate::exec_message(&options, cwd, argv, env))
}

/// The most bytes a client's STDIN message carries: the server reads each
/// whole before putting it through, and ends the command of a client that
/// sends one longer.
pub(super) const MOST_STDIN: usize = 64 << 10;

/// A message of `kind` and `payload`.
pub(super) fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
    [&head(kind, payload.len())[..], payload].concat()
}

/// The most a message's payload holds on the control socket: an EXEC's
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
