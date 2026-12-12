//! The exec protocol between the host and our init (src/main.rs):
//! messages, each its type (a byte), its payload's length (a u32), and the
//! payload; numbers little-endian. CONTROL (channel 0, init's fd 0) brings
//! the host's and takes init's.

#![no_std]

/// A message's head: its type and its payload's length.
pub const HEAD: usize = 5;

/// The first message, in the boot block: its flags (a byte: ATTACH), then
/// a command's payload (`command`), the entrypoint, which init starts as
/// its child, in its directory, and the VM ends when it does.
pub const START: u8 = b's';
/// START's flag: the entrypoint attached (`nook run`), its fds 1 and 2
/// init's, its stdin STDIN's; without it (`nook run -d`), its stdio
/// /dev/null.
pub const ATTACH: u8 = 1;
/// A command's payload: run it, its directory empty for the environment's,
/// its variables added to the environment's; its stdin comes in STDIN.
pub const EXEC: u8 = b'x';
/// Bytes of stdin for the command running, or else the attached
/// entrypoint; empty, the end of its input.
pub const STDIN: u8 = b'i';
/// A signal's number (a u32), for the command running: its process group.
pub const SIGNAL: u8 = b'k';
/// Init's: the command ended, its code (an i32: its own, or 128 + the
/// signal that killed it).
pub const EXITED: u8 = b'e';

/// A message's head, its type and its payload's length.
pub fn head(kind: u8, len: usize) -> [u8; HEAD] {
    let len = (len as u32).to_le_bytes();
    [kind, len[0], len[1], len[2], len[3]]
}

/// A command's payload's counts, before its strings: argv's and the
/// environment's, each a u32.
pub const COUNTS: usize = 8;

/// A command's payload: its argv's and environment's counts, and its
/// strings (the directory, the arguments, the variables, each NUL-ended),
/// the rest of the payload.
pub fn command(payload: &[u8]) -> (usize, usize, &[u8]) {
    let count = |i: usize| u32::from_le_bytes(payload[4 * i..][..4].try_into().unwrap()) as usize;
    (count(0), count(1), &payload[COUNTS..])
}
