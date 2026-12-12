//! The control protocol between the host and our init (src/main.rs):
//! frames, each its type (a byte), its payload's length (a u32), and the
//! payload; numbers little-endian. CONTROL (channel 0) brings the host's,
//! EVENTS (channel 4) takes init's.

#![no_std]

/// A frame's head: its type and its payload's length.
pub const HEAD: usize = 5;

/// The first frame, a command's payload (`strings`): become its program,
/// in its directory (`nook run`).
pub const RUN: u8 = b'r';
/// The first frame, a command's payload: start its program in the
/// background, its stdio /dev/null, then serve EXECs (`nook run -d`).
pub const SERVE: u8 = b's';
/// A command's payload, then its stdin: run it, its directory empty for
/// the environment's, its variables added to the environment's.
pub const EXEC: u8 = b'x';
/// No payload: kill the command running, its process group.
pub const CANCEL: u8 = b'c';
/// On EVENTS: the command ended, its code (an i32: its own, or 128 + the
/// signal that killed it).
pub const EXITED: u8 = b'e';

/// A frame's head, its type and its payload's length.
pub fn head(kind: u8, len: usize) -> [u8; HEAD] {
    let len = (len as u32).to_le_bytes();
    [kind, len[0], len[1], len[2], len[3]]
}

/// A command's payload's counts, before its strings: argv's, the
/// environment's, and the strings' length, each a u32.
pub const COUNTS: usize = 12;

/// A command's payload: its argv's and environment's counts, its strings
/// (the directory, the arguments, the variables, each NUL-ended), and the
/// rest (an EXEC's stdin).
pub fn command(payload: &[u8]) -> (usize, usize, &[u8], &[u8]) {
    let count = |i: usize| u32::from_le_bytes(payload[4 * i..][..4].try_into().unwrap()) as usize;
    let (argc, envc, len) = (count(0), count(1), count(2));
    let (strings, rest) = payload[COUNTS..].split_at(len);
    (argc, envc, strings, rest)
}
