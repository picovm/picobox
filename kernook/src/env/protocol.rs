//! The control socket's wire format: a command's request, and the tags
//! of the asks and their answers.

use std::io;

/// A command's request: its length (a u64), then the kernel's request
/// (its serve.rs: a head of the stdin's length, a u64, and the strings'
/// length, a u32; the directory and the arguments, each NUL-ended; the
/// stdin). The length tells a request whole from one cut short (its
/// client killed while writing it), which the server drops. A NUL in an
/// argument or the directory is EINVAL, as execve has no way to pass one.
pub(super) fn request(cwd: &str, argv: &[String], stdin: &[u8]) -> io::Result<Vec<u8>> {
    let mut strings = Vec::new();
    for s in [cwd].into_iter().chain(argv.iter().map(String::as_str)) {
        if s.contains('\0') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        strings.extend(s.as_bytes());
        strings.push(0);
    }
    let head = [&(stdin.len() as u64).to_le_bytes()[..], &(strings.len() as u32).to_le_bytes()];
    let body = [&head.concat()[..], &strings, stdin].concat();
    let len = (body.len() as u64).to_le_bytes();
    Ok([&[Ask::Exec as u8][..], &len, &body].concat())
}

/// What a client asks of the control socket, its request's first byte
/// (the variant's value: `ask as u8`).
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum Ask {
    /// Run a command (`request`).
    Exec = b'x',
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

/// The tags of a command's answer: its chunks, `Stdout` or `Stderr`, a
/// u32 length, and the bytes, then `Exited`, an i32 code and a u64
/// position.
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum ExecReply {
    Stdout = b'o',
    Stderr = b'e',
    Exited = b'x',
}

impl ExecReply {
    const ALL: [ExecReply; 3] = [ExecReply::Stdout, ExecReply::Stderr, ExecReply::Exited];

    pub(super) fn from(byte: u8) -> Option<ExecReply> {
        Self::ALL.into_iter().find(|&reply| reply as u8 == byte)
    }
}

/// A stop's two answers (`stop`), an environment's or a snapshot's.
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub(super) enum StopReply {
    /// The server has taken the stop.
    Taken = b't',
    /// The server has ended, its journal whole.
    Stopped = b's',
}

impl StopReply {
    const ALL: [StopReply; 2] = [StopReply::Taken, StopReply::Stopped];

    pub(super) fn from(byte: u8) -> Option<StopReply> {
        Self::ALL.into_iter().find(|&reply| reply as u8 == byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each tag reads back as itself (two variants of one byte would not).
    #[test]
    fn tags_read_back() {
        assert!(Ask::ALL.into_iter().all(|ask| Ask::from(ask as u8) == Some(ask)));
        assert!(ExecReply::ALL.into_iter().all(|tag| ExecReply::from(tag as u8) == Some(tag)));
        assert!(StopReply::ALL.into_iter().all(|tag| StopReply::from(tag as u8) == Some(tag)));
    }
}
