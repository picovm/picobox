//! Host interfaces shared by the client, launcher and runtime. The launcher
//! reads one JSON request. API socket frames and requests to
//! init share a type byte and a u32 payload length (picobox-abi's `control`).

use picobox_abi::control::{self, HEAD, head, payload_len};
use serde::{Deserialize, Serialize};
use std::io::{self, IoSlice, Read, Write};
use std::path::PathBuf;

/// Settings for an environment. Only init runs until the first exec.
#[derive(Default, Deserialize, Serialize)]
pub struct EnvConfig {
    pub image: String,
    /// Guest RAM in bytes, rounded up to whole huge pages at boot.
    pub memory: Option<u64>,
    /// Keep guest servers off the host network.
    pub no_publish: bool,
    pub journal: Option<String>,
    /// None: a random one.
    pub name: Option<String>,
    pub workdir: Option<String>,
    /// The kernel's console, in `run/<name>.console` (a foreground run's:
    /// on stderr).
    pub console: bool,
}

/// A checkpoint file or a journal prefix ending at an event index.
#[derive(Deserialize, Serialize)]
pub struct Saved {
    pub path: PathBuf,
    pub at: Option<u64>,
}

/// Internal startup request for a child server. Live servers use the socket API.
#[doc(hidden)]
#[derive(Deserialize, Serialize)]
pub enum LaunchRequest {
    Create(EnvConfig),
    Branch(Saved),
    Load(Saved),
}

/// A command as our init's EXEC carries it (picobox-abi's `control`), an
/// image's or one in an environment (`Env::exec`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exec {
    /// Its directory (empty: the environment's).
    pub cwd: String,
    /// Who it runs as, as docker's `--user` names one (empty: an image's
    /// root, an environment's entrypoint's user).
    pub user: String,
    pub argv: Vec<String>,
    /// Its variables, `K=V`s (in an environment, added to the environment's).
    pub env: Vec<String>,
}

impl Exec {
    /// Its EXEC: flags (a terminal or counts), then the
    /// command. The server forwards this request from the API socket to
    /// init with `COUNTED` removed. Raw stdin follows on the socket unless
    /// `EMPTY_STDIN` is set. A write half-close ends the stream.
    pub fn message(&self, flags: u8) -> io::Result<Vec<u8>> {
        let Exec { cwd, user, argv, env } = self;
        control::Command::message(&[], flags, cwd, user, argv, env)
            .ok_or(io::ErrorKind::InvalidInput.into())
    }
}

/// An EXEC's flag for the server alone (`pbox exec --stat`): the
/// command's guest instructions and branches, counted until it exits,
/// follow its `EXITED`.
pub const COUNTED: u8 = 1 << 7;

/// Whether the EXEC whose payload is `payload` is counted, `COUNTED`
/// then taken off, so a counted command's journal is an uncounted one's.
pub fn take_counted_flag(payload: &mut [u8]) -> bool {
    let Some(flags) = payload.first_mut() else { return false };
    let counted = *flags & COUNTED != 0;
    *flags &= !COUNTED;
    counted
}

/// A field's value, or why a guest counter's has none (text's word for
/// JSON's null): this host lacks the counter, or it shared the PMU.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Count {
    Counted(u64),
    Unavailable,
    Multiplexed,
}

impl Count {
    /// Its value, if it has one.
    pub fn value(self) -> Option<u64> {
        match self {
            Count::Counted(value) => Some(value),
            _ => None,
        }
    }
}

/// A counted run's or command's guest counts.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub instructions: Count,
    pub branches: Count,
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

/// Write a frame without copying its parts into a contiguous allocation.
pub fn write_parts<const N: usize>(out: &mut impl Write, buffers: [&[u8]; N]) -> io::Result<()> {
    let mut slices = buffers.map(IoSlice::new);
    let mut parts = &mut slices[..];
    while !parts.is_empty() {
        let written = match out.write_vectored(parts) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            written => written?,
        };
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        IoSlice::advance_slices(&mut parts, written);
    }
    Ok(())
}

/// Write the complete EXITED frame with init's exit code, the journal
/// index and, for a counted command, the counts as JSON.
pub fn write_exited(
    out: &mut impl Write,
    code: &[u8],
    index: u64,
    counts: Option<Counts>,
) -> io::Result<()> {
    let counts = counts.map_or_default(|c| serde_json::to_vec(&c).unwrap());
    let index = index.to_le_bytes();
    let header = head(reply::EXITED, code.len() + index.len() + counts.len());
    write_parts(out, [&header, code, &index, &counts])
}

/// An `EXITED`'s payload (`write_exited`) read back; None if it is cut short.
pub fn read_exited(payload: &[u8]) -> Option<Exited> {
    let (code, rest) = payload.split_first_chunk()?;
    let (index, rest) = rest.split_first_chunk()?;
    let counts = match rest {
        [] => None,
        json => Some(serde_json::from_slice(json).ok()?),
    };
    let (code, index) = (i32::from_le_bytes(*code), u64::from_le_bytes(*index));
    Some(Exited { code, index, counts })
}

/// Whether `fd` is readable within `ms` milliseconds (-1: waiting as long
/// as it takes; false if a signal cut the wait short).
pub fn is_readable(fd: i32, ms: i32) -> bool {
    poll(fd, libc::POLLIN, ms) != 0
}

pub(crate) fn poll(fd: i32, events: i16, ms: i32) -> i16 {
    let mut ready = libc::pollfd { fd, events, revents: 0 };
    // SAFETY: one pollfd, `ready`.
    let n = unsafe { libc::poll(&mut ready, 1, ms) };
    if n > 0 { ready.revents } else { 0 }
}

/// A message of `kind` and `payload`.
pub fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
    [&head(kind, payload.len())[..], payload].concat()
}

/// The most a message's payload holds on the API socket: an EXEC's
/// strings fill init's 2 MiB room at most; one longer is refused before
/// anything is taken for it.
const MOST_PAYLOAD: usize = 4 << 20;

pub(crate) fn read_head(from: &mut impl Read) -> io::Result<[u8; HEAD]> {
    let mut head = [0u8; HEAD];
    from.read_exact(&mut head)?;
    let len = payload_len(&head);
    if len > MOST_PAYLOAD {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(head)
}

/// Keep the header with the payload when forwarding a request to init.
pub fn read_frame(from: &mut impl Read, frame: &mut Vec<u8>) -> io::Result<()> {
    let head = read_head(from)?;
    frame.resize(HEAD + payload_len(&head), 0);
    frame[..HEAD].copy_from_slice(&head);
    from.read_exact(&mut frame[HEAD..])
}

pub fn read_message(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let head = read_head(from)?;
    let mut payload = vec![0; payload_len(&head)];
    from.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

/// What a client asks of the API socket: its first message's type, its
/// payload empty but an exec's, a branch's, and a checkpoint's (`ClientRequest`).
/// A letter means one thing across the API and init's messages
/// (picobox-abi's `control`): an exec's is init's EXEC, and no other is
/// one of init's.
pub mod request {
    pub use picobox_abi::control::EXEC;
    pub const BRANCH: u8 = b'b';
    pub const SNAPSHOT: u8 = b'n';
    pub const CHECKPOINT: u8 = b'c';
    pub const STOP: u8 = b's';
}

/// The server's replies' types: a command's output as it comes, `STDOUT`
/// or `STDERR`, then `EXITED` (`write_exited`); a stop's, `TAKEN` once the
/// server has taken it, `STOPPED` once it has ended, its journal whole; a
/// branch's, a snapshot's, or a checkpoint's, from each child that makes
/// one, `MADE` and its name (a checkpoint's path) once it is there, whole,
/// or else why not (`STDERR`). As a request's, a letter means one thing
/// across the API and init's messages: `EXITED` is init's, its payload
/// init's code and more.
pub mod reply {
    pub use picobox_abi::control::{EXITED, STDERR, STDOUT};
    pub const TAKEN: u8 = b't';
    pub const STOPPED: u8 = b's';
    pub const FROZEN: u8 = b'f';
    pub const MADE: u8 = b'm';
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `EXITED` reads back as written, each count or none; one cut
    /// short, or with bytes after its counts, is none.
    #[test]
    fn exited_reads_back() {
        let exited = |counts| {
            let mut bytes = Vec::new();
            write_exited(&mut bytes, &3i32.to_le_bytes(), 7, counts).unwrap();
            let (kind, payload) = read_message(&mut bytes.as_slice()).unwrap();
            assert_eq!(kind, reply::EXITED);
            payload
        };
        let counts = |instructions, branches| Some(Counts { instructions, branches });
        let all = [
            None,
            counts(Count::Counted(1 << 40), Count::Counted(5)),
            counts(Count::Counted(9), Count::Unavailable),
            counts(Count::Unavailable, Count::Unavailable),
            counts(Count::Multiplexed, Count::Multiplexed),
        ];
        for counts in all {
            let payload = exited(counts);
            assert_eq!(read_exited(&payload), Some(Exited { code: 3, index: 7, counts }));
        }
        let counted = exited(counts(Count::Counted(5), Count::Counted(2)));
        assert_eq!(read_exited(&counted[..counted.len() - 1]), None);
        assert_eq!(read_exited(&counted[..11]), None);
        let unknown = [&exited(None)[..], &[3]].concat();
        assert_eq!(read_exited(&unknown), None);
    }

    /// A counted EXEC, its flag taken off, is an uncounted one's bytes.
    #[test]
    fn a_counted_exec_reaches_init_as_an_uncounted_one() {
        let command = Exec { cwd: "/".into(), argv: vec!["true".into()], ..Exec::default() };
        let mut counted = command.message(COUNTED).unwrap();
        let plain = command.message(0).unwrap();
        assert!(take_counted_flag(&mut counted[HEAD..]));
        assert_eq!(counted, plain);
        assert!(!take_counted_flag(&mut counted[HEAD..]));
    }
}
